//! Tiny .exe users download. On each start it:
//!   1. asks GitHub for the latest release of your repo,
//!   2. downloads the launcher zip if the installed version is older,
//!   3. verifies its SHA-256 (published next to the zip) before touching anything,
//!   4. extracts it to %LOCALAPPDATA%\Zeph\app and starts launcher.exe.
//! If GitHub is unreachable it just starts the already-installed version.

use anyhow::{bail, Context, Result};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{fs, io::Cursor, path::Path, process::Command};

// ====== EDIT THESE ======
const REPO: &str = "Zenreck/zephlauncher";
const APP_DIR: &str = "Zeph";
// ========================
const ZIP_ASSET: &str = "launcher-windows-x64.zip";
const SHA_ASSET: &str = "launcher-windows-x64.zip.sha256";
const EXE_NAME: &str = "launcher.exe";

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    assets: Vec<Asset>,
}
#[derive(Deserialize)]
struct Asset {
    name: String,
    browser_download_url: String,
}

fn main() {
    if let Err(e) = run() {
        eprintln!("\nError: {e:#}");
        eprintln!("Press Enter to exit...");
        let _ = std::io::stdin().read_line(&mut String::new());
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let base = dirs::data_local_dir().context("no local data dir")?.join(APP_DIR);
    let app_dir = base.join("app");
    let ver_file = base.join("version.txt");
    let exe = app_dir.join(EXE_NAME);
    fs::create_dir_all(&base)?;

    let client = reqwest::blocking::Client::builder()
        .user_agent("Zeph-Bootstrapper")
        .build()?;

    let installed = fs::read_to_string(&ver_file).ok().map(|s| s.trim().to_string());

    match fetch_latest(&client) {
        Ok(rel) => {
            if installed.as_deref() != Some(rel.tag_name.as_str()) || !exe.exists() {
                println!("Updating launcher to {}...", rel.tag_name);
                update(&client, &rel, &base, &app_dir)?;
                fs::write(&ver_file, &rel.tag_name)?;
            }
        }
        Err(e) => {
            if !exe.exists() {
                return Err(e.context("Could not reach GitHub and no local install exists"));
            }
            eprintln!("Update check failed ({e:#}); starting installed version.");
        }
    }

    Command::new(&exe)
        .current_dir(&app_dir)
        .spawn()
        .context("failed to start launcher")?;
    Ok(())
}

fn fetch_latest(client: &reqwest::blocking::Client) -> Result<Release> {
    let url = format!("https://api.github.com/repos/{REPO}/releases/latest");
    Ok(client
        .get(url)
        .timeout(std::time::Duration::from_secs(4))
        .send()?
        .error_for_status()?
        .json::<Release>()?)
}

fn update(client: &reqwest::blocking::Client, rel: &Release, base: &Path, app_dir: &Path) -> Result<()> {
    let find = |n: &str| {
        rel.assets
            .iter()
            .find(|a| a.name == n)
            .map(|a| a.browser_download_url.clone())
            .with_context(|| format!("release {} is missing asset {n}", rel.tag_name))
    };
    let zip_url = find(ZIP_ASSET)?;
    let sha_url = find(SHA_ASSET)?;

    let expected = client.get(sha_url).send()?.error_for_status()?.text()?;
    let expected = expected.split_whitespace().next().unwrap_or("").to_lowercase();

    println!("Downloading {ZIP_ASSET}...");
    let bytes = client.get(zip_url).send()?.error_for_status()?.bytes()?;

    let actual = format!("{:x}", Sha256::digest(&bytes));
    if actual != expected {
        bail!("checksum mismatch (expected {expected}, got {actual}); refusing to install");
    }

    // Extract to a temp dir first, then swap, so a failed update never breaks the old install.
    let staging = base.join("app_new");
    if staging.exists() {
        fs::remove_dir_all(&staging)?;
    }
    fs::create_dir_all(&staging)?;

    let mut archive = zip::ZipArchive::new(Cursor::new(bytes))?;
    for i in 0..archive.len() {
        let mut f = archive.by_index(i)?;
        let Some(rel_path) = f.enclosed_name() else { continue }; // blocks zip-slip paths
        let out = staging.join(rel_path);
        if f.is_dir() {
            fs::create_dir_all(&out)?;
        } else {
            if let Some(p) = out.parent() {
                fs::create_dir_all(p)?;
            }
            std::io::copy(&mut f, &mut fs::File::create(&out)?)?;
        }
    }

    if app_dir.exists() {
        fs::remove_dir_all(app_dir)?;
    }
    fs::rename(&staging, app_dir)?;
    Ok(())
}
