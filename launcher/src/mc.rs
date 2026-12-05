//! Minecraft (vanilla) install + launch logic: version manifest, libraries, assets, natives, JVM args.

use anyhow::{bail, Context, Result};
use futures::{stream, StreamExt};
use serde::{Deserialize, Serialize};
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
const RUNTIME_INDEX: &str =
    "https://launchermeta.mojang.com/v1/products/java-runtime/2ec0cc96c44e5a76b9c8b7c39df7210883d12871/all.json";

// ---------------------------------------------------------------- JSON models
#[derive(Deserialize)]
struct Manifest {
    versions: Vec<VersionEntry>,
}

#[derive(Deserialize, Serialize, Clone)]
pub struct VersionEntry {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub url: String,
    #[serde(rename = "releaseTime", default)]
    pub release_time: String,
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
    #[serde(rename = "javaVersion")]
    java_version: Option<JavaVersionRef>,
    logging: Option<Logging>,
}

#[derive(Deserialize)]
struct Logging {
    client: Option<LoggingClient>,
}

#[derive(Deserialize)]
struct LoggingClient {
    argument: String,
    file: FileInfo,
}

#[derive(Deserialize)]
struct JavaVersionRef {
    component: String,
}

#[derive(Deserialize)]
struct RuntimeManifest {
    files: HashMap<String, RuntimeFile>,
}

#[derive(Deserialize)]
struct RuntimeFile {
    #[serde(rename = "type")]
    kind: String,
    downloads: Option<RuntimeDownloads>,
}

#[derive(Deserialize)]
struct RuntimeDownloads {
    raw: FileInfo,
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
    id: Option<String>,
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
    #[serde(rename = "virtual", default)]
    is_virtual: bool,
    #[serde(default)]
    map_to_resources: bool,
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
    pub optimize: bool,
    pub perf_defaults: bool,
    pub account: Option<crate::auth::Account>,
    pub quick_play_server: String,
}

/// True once a version has been fully downloaded (so launching needs no network at all).
pub fn is_installed(root: &Path, id: &str) -> bool {
    root.join("versions").join(id).join(".installed").exists()
}

const OPT_FLAGS: &[&str] = &[
    "-XX:+UnlockExperimentalVMOptions",
    "-XX:+UseG1GC",
    "-XX:+ParallelRefProcEnabled",
    "-XX:MaxGCPauseMillis=200",
    "-XX:+DisableExplicitGC",
    "-XX:G1NewSizePercent=30",
    "-XX:G1MaxNewSizePercent=40",
    "-XX:G1HeapRegionSize=8M",
    "-XX:G1ReservePercent=20",
    "-XX:G1HeapWastePercent=5",
    "-XX:G1MixedGCCountTarget=4",
    "-XX:InitiatingHeapOccupancyPercent=15",
    "-XX:G1MixedGCLiveThresholdPercent=90",
    "-XX:G1RSetUpdatingPauseTimePercent=5",
    "-XX:SurvivorRatio=32",
    "-XX:+PerfDisableSharedMem",
    "-XX:MaxTenuringThreshold=1",
];

pub async fn install_and_launch(opts: LaunchOptions, progress: Arc<Progress>) -> Result<()> {
    let client = http();
    let root = &opts.root;
    let id = &opts.entry.id;

    let vdir = root.join("versions").join(id);
    let vjson_path = vdir.join(format!("{id}.json"));
    let marker = vdir.join(".installed");
    let installed = marker.exists() && vjson_path.exists();

    let vtext = if installed {
        tokio::fs::read_to_string(&vjson_path).await?
    } else {
        progress.set("Fetching version info...");
        let t = client.get(&opts.entry.url).send().await?.error_for_status()?.text().await?;
        tokio::fs::create_dir_all(&vdir).await?;
        tokio::fs::write(&vjson_path, &t).await?;
        t
    };
    let v: VersionJson = serde_json::from_str(&vtext).context("parsing version json")?;

    // ---- collect everything to download
    struct Job {
        url: String,
        dest: PathBuf,
        sha1: Option<String>,
        trust: bool, // content-addressed files (assets): skip re-hashing if present
    }
    let mut jobs: Vec<Job> = Vec::new();
    let mut classpath: Vec<PathBuf> = Vec::new();
    let mut natives: Vec<(PathBuf, Vec<String>)> = Vec::new();

    let client_jar = vdir.join(format!("{id}.jar"));
    jobs.push(Job {
        url: v.downloads.client.url.clone(),
        dest: client_jar.clone(),
        sha1: v.downloads.client.sha1.clone(),
        trust: false,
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
                jobs.push(Job { url: a.url.clone(), dest: dest.clone(), sha1: a.sha1.clone(), trust: false });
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
                        jobs.push(Job { url: fi.url.clone(), dest: dest.clone(), sha1: fi.sha1.clone(), trust: false });
                        let excl = lib.extract.as_ref().and_then(|e| e.exclude.clone()).unwrap_or_default();
                        natives.push((dest, excl));
                    }
                }
            }
        }
    }
    let mut log_arg: Option<String> = None;
    if let Some(l) = v.logging.as_ref().and_then(|l| l.client.as_ref()) {
        let name = l.file.id.clone().unwrap_or_else(|| "client-log4j.xml".to_string());
        let dest = root.join("assets").join("log_configs").join(name);
        jobs.push(Job { url: l.file.url.clone(), dest: dest.clone(), sha1: l.file.sha1.clone(), trust: false });
        log_arg = Some(l.argument.replace("${path}", &dest.to_string_lossy()));
    }
    classpath.push(client_jar);

    // ---- assets
    let idx_dir = root.join("assets").join("indexes");
    let idx_path = idx_dir.join(format!("{}.json", v.asset_index.id));
    let atext = if installed && idx_path.exists() {
        tokio::fs::read_to_string(&idx_path).await?
    } else {
        progress.set("Fetching asset index...");
        let t = client.get(&v.asset_index.url).send().await?.error_for_status()?.text().await?;
        tokio::fs::create_dir_all(&idx_dir).await?;
        tokio::fs::write(&idx_path, &t).await?;
        t
    };
    let aidx: AssetIndex = serde_json::from_str(&atext)?;
    for obj in aidx.objects.values().filter(|_| !installed) {
        let pre = &obj.hash[..2];
        jobs.push(Job {
            url: format!("{ASSET_BASE}/{pre}/{}", obj.hash),
            dest: root.join("assets").join("objects").join(pre).join(&obj.hash),
            sha1: Some(obj.hash.clone()),
            trust: true,
        });
    }

    if installed {
        jobs.clear(); // everything is already on disk: launch with zero network access
    }

    // ---- download in parallel
    progress.done.store(0, Ordering::Relaxed);
    progress.total.store(jobs.len(), Ordering::Relaxed);
    progress.set("Downloading game files...");
    let results: Vec<Result<()>> = stream::iter(jobs.into_iter().map(|j| {
        let client = client.clone();
        let progress = progress.clone();
        async move {
            let r = fetch_file(&client, &j.url, &j.dest, j.sha1.as_deref(), j.trust).await;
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

    // ---- legacy asset layouts (pre-1.7 style versions)
    if !installed && (aidx.is_virtual || aidx.map_to_resources) {
        for (name, obj) in &aidx.objects {
            let src = root.join("assets").join("objects").join(&obj.hash[..2]).join(&obj.hash);
            let dst = if aidx.map_to_resources {
                root.join("resources").join(name)
            } else {
                root.join("assets").join("virtual").join(&v.asset_index.id).join(name)
            };
            if !dst.exists() {
                if let Some(p) = dst.parent() {
                    std::fs::create_dir_all(p)?;
                }
                std::fs::copy(&src, &dst)?;
            }
        }
    }

    // ---- natives
    let natives_dir = vdir.join("natives");
    if installed && natives_dir.exists() {
        // already extracted
    } else if !natives.is_empty() {
        progress.set("Extracting natives...");
        let _ = std::fs::remove_dir_all(&natives_dir);
        std::fs::create_dir_all(&natives_dir)?;
        for (jar, excl) in &natives {
            extract_natives(jar, &natives_dir, excl)?;
        }
    } else {
        std::fs::create_dir_all(&natives_dir)?;
    }

    if !installed {
        tokio::fs::write(&marker, b"ok").await?;
    }

    // ---- build command line
    progress.set("Launching...");
    let sep = if cfg!(windows) { ";" } else { ":" };
    let cp = classpath.iter().map(|p| p.to_string_lossy().to_string()).collect::<Vec<_>>().join(sep);

    // Microsoft account if signed in (token refreshed when needed), otherwise offline player
    let (pname, puuid, ptoken, utype): (String, String, String, &str) = match &opts.account {
        Some(acc) => {
            let fresh = crate::auth::ensure_fresh(&client, acc).await?;
            crate::auth::save(root, &fresh);
            (fresh.name.clone(), fresh.uuid.clone(), fresh.access_token.clone(), "msa")
        }
        None => (opts.username.clone(), offline_uuid(&opts.username), "0".to_string(), "legacy"),
    };

    let mut vars: HashMap<&str, String> = HashMap::new();
    vars.insert("auth_player_name", pname.clone());
    vars.insert("version_name", v.id.clone());
    vars.insert("game_directory", root.to_string_lossy().to_string());
    vars.insert("assets_root", root.join("assets").to_string_lossy().to_string());
    vars.insert("assets_index_name", v.asset_index.id.clone());
    vars.insert("auth_uuid", puuid.clone());
    vars.insert("auth_session", format!("token:{ptoken}:{puuid}"));
    vars.insert("auth_access_token", ptoken.clone());
    vars.insert("clientid", "0".into());
    vars.insert("auth_xuid", "0".into());
    vars.insert("user_type", utype.to_string());
    vars.insert("version_type", v.kind.clone());
    vars.insert("natives_directory", natives_dir.to_string_lossy().to_string());
    vars.insert("launcher_name", "Zeph".into());
    vars.insert("launcher_version", "0.1".into());
    vars.insert("classpath", cp);
    vars.insert("classpath_separator", sep.into());
    vars.insert("library_directory", libs_dir.to_string_lossy().to_string());
    vars.insert("user_properties", "{}".into());
    vars.insert("game_assets", root.join("assets").join("virtual").join(&v.asset_index.id).to_string_lossy().to_string());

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

    let java_path: String = if opts.java.trim().is_empty() || opts.java.trim().eq_ignore_ascii_case("auto") {
        let component = v
            .java_version
            .as_ref()
            .map(|j| j.component.clone())
            .unwrap_or_else(|| "jre-legacy".to_string());
        progress.set("Preparing Java runtime...");
        ensure_runtime(&client, root, &component, &progress).await?.to_string_lossy().to_string()
    } else {
        opts.java.clone()
    };

    let mut cmd = Command::new(&java_path);
    cmd.arg(format!("-Xmx{}M", opts.ram_mb));
    if opts.optimize {
        cmd.arg(format!("-Xms{}M", opts.ram_mb.min(2048)));
        cmd.args(OPT_FLAGS);
    }
    if opts.perf_defaults && !root.join("options.txt").exists() {
        let _ = std::fs::write(
            root.join("options.txt"),
            "enableVsync:false\nmaxFps:260\nrenderDistance:10\nparticles:1\n",
        );
    }
    cmd.args(jvm_args.iter().map(sub));
    if let Some(a) = &log_arg {
        cmd.arg(a);
    }
    cmd.arg(&v.main_class);
    cmd.args(game_args.iter().map(sub));
    // Quick Join (1.20+): go straight into a server, skipping the title menu
    if !opts.quick_play_server.trim().is_empty() && vtext.contains("is_quick_play_multiplayer") {
        cmd.arg("--quickPlayMultiplayer");
        cmd.arg(opts.quick_play_server.trim());
    }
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

    let mut child = cmd
        .spawn()
        .with_context(|| format!("could not start Java ('{}'). Is Java installed?", java_path))?;
    progress.set("Starting game...");

    // Watch the first few seconds: if Java dies immediately, show why instead of "Game started!".
    for _ in 0..12 {
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        if let Some(status) = child.try_wait()? {
            let log_path = logs.join("launcher-latest.log");
            let text = std::fs::read_to_string(&log_path).unwrap_or_default();
            let mut lines: Vec<&str> = text.lines().rev().take(12).collect();
            lines.reverse();
            let tail = lines.join("\n");
            let hint = if text.contains("UnsupportedClassVersionError") || text.contains("class file version") {
                "\n\nYour Java is too old. Install Java 21 or newer (Temurin 21, 64-bit) and try again."
            } else {
                ""
            };
            bail!("Game exited immediately ({status}).\n{tail}{hint}\n\nFull log: {}", log_path.display());
        }
    }
    progress.set("Game started! The window can take 10-30 seconds to appear.");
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

async fn fetch_file(
    client: &reqwest::Client,
    url: &str,
    dest: &Path,
    sha1: Option<&str>,
    trust_existing: bool,
) -> Result<()> {
    if let Ok(meta) = tokio::fs::metadata(dest).await {
        if trust_existing && meta.len() > 0 {
            return Ok(());
        }
        if let Ok(existing) = tokio::fs::read(dest).await {
            match sha1 {
                Some(h) if sha1_hex(&existing) == h => return Ok(()),
                None => return Ok(()),
                _ => {}
            }
        }
    }
    if let Some(p) = dest.parent() {
        tokio::fs::create_dir_all(p).await?;
    }

    let mut tmp = dest.as_os_str().to_owned();
    tmp.push(".part");
    let tmp = PathBuf::from(tmp);

    let mut last: Option<anyhow::Error> = None;
    for attempt in 0..4u64 {
        if attempt > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(500 * attempt)).await;
        }
        let res: Result<()> = async {
            let bytes = client.get(url).send().await?.error_for_status()?.bytes().await?;
            if let Some(h) = sha1 {
                if sha1_hex(&bytes) != h {
                    bail!("hash mismatch for {url}");
                }
            }
            tokio::fs::write(&tmp, &bytes).await?;
            tokio::fs::rename(&tmp, dest).await?;
            Ok(())
        }
        .await;
        match res {
            Ok(()) => return Ok(()),
            Err(e) => last = Some(e),
        }
    }
    Err(last.unwrap_or_else(|| anyhow::anyhow!("download failed: {url}")))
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

/// Downloads Mojang's own Java runtime for this game version (cached under <root>/runtime/<component>).
async fn ensure_runtime(client: &reqwest::Client, root: &Path, component: &str, progress: &Arc<Progress>) -> Result<PathBuf> {
    let exe = if cfg!(windows) { "javaw.exe" } else { "java" };
    let base = root.join("runtime").join(component);
    let java_bin = base.join("bin").join(exe);
    let marker = base.join(".complete");
    if marker.exists() && java_bin.exists() {
        return Ok(java_bin);
    }

    let platform = if cfg!(windows) {
        "windows-x64"
    } else if cfg!(target_os = "macos") {
        "mac-os"
    } else {
        "linux"
    };

    let all: serde_json::Value = client.get(RUNTIME_INDEX).send().await?.error_for_status()?.json().await?;
    let manifest_url = all[platform][component][0]["manifest"]["url"]
        .as_str()
        .with_context(|| format!("Mojang has no Java runtime '{component}' for {platform}"))?
        .to_string();
    let manifest: RuntimeManifest = client.get(manifest_url).send().await?.error_for_status()?.json().await?;

    let jobs: Vec<(String, PathBuf, Option<String>)> = manifest
        .files
        .iter()
        .filter(|(_, f)| f.kind == "file")
        .filter_map(|(name, f)| {
            f.downloads
                .as_ref()
                .map(|d| (d.raw.url.clone(), base.join(name), d.raw.sha1.clone()))
        })
        .collect();

    progress.done.store(0, Ordering::Relaxed);
    progress.total.store(jobs.len(), Ordering::Relaxed);
    progress.set(format!("Downloading Java runtime ({component})..."));

    let results: Vec<Result<()>> = stream::iter(jobs.into_iter().map(|(url, dest, sha1)| {
        let client = client.clone();
        let progress = progress.clone();
        async move {
            let r = fetch_file(&client, &url, &dest, sha1.as_deref(), false).await;
            progress.done.fetch_add(1, Ordering::Relaxed);
            r
        }
    }))
    .buffer_unordered(16)
    .collect()
    .await;
    for r in results {
        r?;
    }

    tokio::fs::write(&marker, b"ok").await?;
    Ok(java_bin)
}
