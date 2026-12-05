//! Minecraft (vanilla) install + launch logic: version manifest, libraries, assets, natives, JVM args.

use anyhow::{bail, Context, Result};
use futures::{stream, StreamExt};
use serde::Deserialize;
use sha1::{Digest, Sha1};
use std::{
    collections::HashMap,
    fs::File,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
};

const MANIFEST_URL: &str = "https://piston-meta.mojang.com/mc/game/version_manifest_v2.json";
const ASSET_BASE: &str = "https://resources.download.minecraft.net";

// ---------------------------------------------------------------- JSON models
#[derive(Deserialize)]
struct Manifest {
    versions: Vec<VersionEntry>,
}

#[derive(Deserialize, Clone)]
pub struct VersionEntry {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub url: String,
}

#[derive(Deserialize)]
struct VersionJson {
    id: String,
    #[serde(rename = "mainClass")]
    main_class: String,
    #[serde(rename = "minecraftArguments")]
    minecraft_arguments: Option<String>,
    arguments: Option<Arguments>,
    #[serde(rename = "assetIndex")]
    asset_index: AssetIndexRef,
    downloads: Downloads,
    libraries: Vec<Library>,
    #[serde(rename = "type")]
    kind: String,
}

#[derive(Deserialize, Default)]
struct Arguments {
    #[serde(default)]
    game: Vec<Arg>,
    #[serde(default)]
    jvm: Vec<Arg>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Arg {
    Plain(String),
    Ruled { rules: Vec<Rule>, value: StringOrVec },
}

#[derive(Deserialize)]
#[serde(untagged)]
enum StringOrVec {
    One(String),
    Many(Vec<String>),
}

#[derive(Deserialize)]
struct Rule {
    action: String,
    os: Option<OsRule>,
    features: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct OsRule {
    name: Option<String>,
    arch: Option<String>,
}

#[derive(Deserialize)]
struct Library {
    downloads: Option<LibDownloads>,
    rules: Option<Vec<Rule>>,
    natives: Option<HashMap<String, String>>,
    extract: Option<Extract>,
}

#[derive(Deserialize)]
struct LibDownloads {
    artifact: Option<FileInfo>,
    classifiers: Option<HashMap<String, FileInfo>>,
}

#[derive(Deserialize, Clone)]
struct FileInfo {
    path: Option<String>,
    url: String,
    sha1: Option<String>,
}

#[derive(Deserialize)]
struct Extract {
    exclude: Option<Vec<String>>,
}

#[derive(Deserialize)]
struct Downloads {
    client: FileInfo,
}

#[derive(Deserialize)]
struct AssetIndexRef {
    id: String,
    url: String,
}

#[derive(Deserialize)]
struct AssetIndex {
    objects: HashMap<String, AssetObj>,
}

#[derive(Deserialize)]
struct AssetObj {
    hash: String,
}

// ---------------------------------------------------------------- progress
#[derive(Default)]
pub struct Progress {
    pub done: AtomicUsize,
    pub total: AtomicUsize,
    pub status: Mutex<String>,
}

impl Progress {
    fn set(&self, s: impl Into<String>) {
        *self.status.lock().unwrap() = s.into();
    }
}

// ---------------------------------------------------------------- public API
pub fn http() -> reqwest::Client {
    reqwest::Client::builder()
        .user_agent("Zeph/0.1")
        .build()
        .expect("http client")
}

pub async fn fetch_versions() -> Result<Vec<VersionEntry>> {
    let m: Manifest = http().get(MANIFEST_URL).send().await?.error_for_status()?.json().await?;
    Ok(m.versions)
}

/// Offline-mode UUID (same algorithm vanilla uses for offline players).
pub fn offline_uuid(name: &str) -> String {
    let mut b = md5::compute(format!("OfflinePlayer:{name}")).0;
    b[6] = (b[6] & 0x0f) | 0x30;
    b[8] = (b[8] & 0x3f) | 0x80;
    uuid::Uuid::from_bytes(b).to_string()
}

pub struct LaunchOptions {
    pub root: PathBuf,
    pub entry: VersionEntry,
    pub username: String,
    pub java: String,
    pub ram_mb: u32,
}

pub async fn install_and_launch(opts: LaunchOptions, progress: Arc<Progress>) -> Result<()> {
    let client = http();
    let root = &opts.root;
    let id = &opts.entry.id;

    progress.set("Fetching version info...");
    let vtext = client.get(&opts.entry.url).send().await?.error_for_status()?.text().await?;
    let v: VersionJson = serde_json::from_str(&vtext).context("parsing version json")?;
    let vdir = root.join("versions").join(id);
    tokio::fs::create_dir_all(&vdir).await?;
    tokio::fs::write(vdir.join(format!("{id}.json")), &vtext).await?;

    // ---- collect everything to download
    struct Job {
        url: String,
        dest: PathBuf,
        sha1: Option<String>,
    }
    let mut jobs: Vec<Job> = Vec::new();
    let mut classpath: Vec<PathBuf> = Vec::new();
    let mut natives: Vec<(PathBuf, Vec<String>)> = Vec::new();

    let client_jar = vdir.join(format!("{id}.jar"));
    jobs.push(Job {
        url: v.downloads.client.url.clone(),
        dest: client_jar.clone(),
        sha1: v.downloads.client.sha1.clone(),
    });

    let libs_dir = root.join("libraries");
    for lib in &v.libraries {
        if let Some(r) = &lib.rules {
            if !rules_allow(r) {
                continue;
            }
        }
        let Some(d) = &lib.downloads else { continue };

        if let Some(a) = &d.artifact {
            if let Some(p) = &a.path {
                let dest = libs_dir.join(p);
                jobs.push(Job { url: a.url.clone(), dest: dest.clone(), sha1: a.sha1.clone() });
                classpath.push(dest);
            }
        }
        // Legacy natives (pre-1.19): classifier jars that must be extracted
        if let (Some(map), Some(cls)) = (&lib.natives, &d.classifiers) {
            if let Some(key) = map.get(os_name()) {
                let key = key.replace("${arch}", "64");
                if let Some(fi) = cls.get(&key) {
                    if let Some(p) = &fi.path {
                        let dest = libs_dir.join(p);
                        jobs.push(Job { url: fi.url.clone(), dest: dest.clone(), sha1: fi.sha1.clone() });
                        let excl = lib.extract.as_ref().and_then(|e| e.exclude.clone()).unwrap_or_default();
                        natives.push((dest, excl));
                    }
                }
            }
        }
    }
    classpath.push(client_jar);

    // ---- assets
    progress.set("Fetching asset index...");
    let atext = client.get(&v.asset_index.url).send().await?.error_for_status()?.text().await?;
    let idx_dir = root.join("assets").join("indexes");
    tokio::fs::create_dir_all(&idx_dir).await?;
    tokio::fs::write(idx_dir.join(format!("{}.json", v.asset_index.id)), &atext).await?;
    let aidx: AssetIndex = serde_json::from_str(&atext)?;
    for obj in aidx.objects.values() {
        let pre = &obj.hash[..2];
        jobs.push(Job {
            url: format!("{ASSET_BASE}/{pre}/{}", obj.hash),
            dest: root.join("assets").join("objects").join(pre).join(&obj.hash),
            sha1: Some(obj.hash.clone()),
        });
    }

    // ---- download in parallel
    progress.done.store(0, Ordering::Relaxed);
    progress.total.store(jobs.len(), Ordering::Relaxed);
    progress.set("Downloading game files...");
    let results: Vec<Result<()>> = stream::iter(jobs.into_iter().map(|j| {
        let client = client.clone();
        let progress = progress.clone();
        async move {
            let r = fetch_file(&client, &j.url, &j.dest, j.sha1.as_deref()).await;
            progress.done.fetch_add(1, Ordering::Relaxed);
            r
        }
    }))
    .buffer_unordered(24)
    .collect()
    .await;
    for r in results {
        r?;
    }

    // ---- natives
    let natives_dir = vdir.join("natives");
    if !natives.is_empty() {
        progress.set("Extracting natives...");
        let _ = std::fs::remove_dir_all(&natives_dir);
        std::fs::create_dir_all(&natives_dir)?;
        for (jar, excl) in &natives {
            extract_natives(jar, &natives_dir, excl)?;
        }
    } else {
        std::fs::create_dir_all(&natives_dir)?;
    }

    // ---- build command line
    progress.set("Launching...");
    let sep = if cfg!(windows) { ";" } else { ":" };
    let cp = classpath.iter().map(|p| p.to_string_lossy().to_string()).collect::<Vec<_>>().join(sep);

    let mut vars: HashMap<&str, String> = HashMap::new();
    vars.insert("auth_player_name", opts.username.clone());
    vars.insert("version_name", v.id.clone());
    vars.insert("game_directory", root.to_string_lossy().to_string());
    vars.insert("assets_root", root.join("assets").to_string_lossy().to_string());
    vars.insert("assets_index_name", v.asset_index.id.clone());
    vars.insert("auth_uuid", offline_uuid(&opts.username));
    vars.insert("auth_access_token", "0".into());
    vars.insert("clientid", "0".into());
    vars.insert("auth_xuid", "0".into());
    vars.insert("user_type", "legacy".into());
    vars.insert("version_type", v.kind.clone());
    vars.insert("natives_directory", natives_dir.to_string_lossy().to_string());
    vars.insert("launcher_name", "Zeph".into());
    vars.insert("launcher_version", "0.1".into());
    vars.insert("classpath", cp);
    vars.insert("classpath_separator", sep.into());
    vars.insert("library_directory", libs_dir.to_string_lossy().to_string());
    vars.insert("user_properties", "{}".into());
    vars.insert("game_assets", root.join("assets").join("virtual").join("legacy").to_string_lossy().to_string());

    let (jvm_args, game_args): (Vec<String>, Vec<String>) = match &v.arguments {
        Some(a) => (resolve_args(&a.jvm), resolve_args(&a.game)),
        None => (
            vec!["-Djava.library.path=${natives_directory}".into(), "-cp".into(), "${classpath}".into()],
            v.minecraft_arguments.clone().unwrap_or_default().split_whitespace().map(String::from).collect(),
        ),
    };

    let sub = |s: &String| {
        let mut out = s.clone();
        for (k, val) in &vars {
            out = out.replace(&format!("${{{k}}}"), val);
        }
        out
    };

    let mut cmd = Command::new(&opts.java);
    cmd.arg(format!("-Xmx{}M", opts.ram_mb));
    cmd.args(jvm_args.iter().map(sub));
    cmd.arg(&v.main_class);
    cmd.args(game_args.iter().map(sub));
    cmd.current_dir(root);

    let logs = root.join("logs");
    std::fs::create_dir_all(&logs)?;
    let log = File::create(logs.join("launcher-latest.log"))?;
    cmd.stdout(Stdio::from(log.try_clone()?)).stderr(Stdio::from(log));

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
    }

    cmd.spawn().with_context(|| format!("could not start Java ('{}'). Is Java installed?", opts.java))?;
    progress.set("Game started!");
    Ok(())
}

// ---------------------------------------------------------------- helpers
fn os_name() -> &'static str {
    if cfg!(windows) {
        "windows"
    } else if cfg!(target_os = "macos") {
        "osx"
    } else {
        "linux"
    }
}

fn rules_allow(rules: &[Rule]) -> bool {
    let mut allowed = false;
    for r in rules {
        if r.features.is_some() {
            continue; // we don't enable any optional features (demo, custom resolution, ...)
        }
        let os_ok = match &r.os {
            None => true,
            Some(o) => {
                o.name.as_deref().map_or(true, |n| n == os_name())
                    && o.arch.as_deref().map_or(true, |a| a != "x86")
            }
        };
        if os_ok {
            allowed = r.action == "allow";
        }
    }
    allowed
}

fn resolve_args(args: &[Arg]) -> Vec<String> {
    let mut out = Vec::new();
    for a in args {
        match a {
            Arg::Plain(s) => out.push(s.clone()),
            Arg::Ruled { rules, value } => {
                if rules_allow(rules) {
                    match value {
                        StringOrVec::One(s) => out.push(s.clone()),
                        StringOrVec::Many(v) => out.extend(v.iter().cloned()),
                    }
                }
            }
        }
    }
    out
}

fn sha1_hex(data: &[u8]) -> String {
    format!("{:x}", Sha1::digest(data))
}

async fn fetch_file(client: &reqwest::Client, url: &str, dest: &Path, sha1: Option<&str>) -> Result<()> {
    if let Ok(existing) = tokio::fs::read(dest).await {
        match sha1 {
            Some(h) if sha1_hex(&existing) == h => return Ok(()),
            None => return Ok(()),
            _ => {}
        }
    }
    if let Some(p) = dest.parent() {
        tokio::fs::create_dir_all(p).await?;
    }
    let bytes = client.get(url).send().await?.error_for_status()?.bytes().await?;
    if let Some(h) = sha1 {
        if sha1_hex(&bytes) != h {
            bail!("hash mismatch for {url}");
        }
    }
    tokio::fs::write(dest, &bytes).await?;
    Ok(())
}

fn extract_natives(jar: &Path, out: &Path, exclude: &[String]) -> Result<()> {
    let mut zip = zip::ZipArchive::new(File::open(jar)?)?;
    for i in 0..zip.len() {
        let mut f = zip.by_index(i)?;
        let name = f.name().to_string();
        if f.is_dir() || exclude.iter().any(|e| name.starts_with(e)) {
            continue;
        }
        let Some(rel) = f.enclosed_name() else { continue };
        let dest = out.join(rel);
        if let Some(p) = dest.parent() {
            std::fs::create_dir_all(p)?;
        }
        std::io::copy(&mut f, &mut File::create(dest)?)?;
    }
    Ok(())
}
