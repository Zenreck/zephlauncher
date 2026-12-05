//! Microsoft -> Xbox Live -> XSTS -> Minecraft authentication (device-code flow).
//!
//! SETUP (once): register a free app at https://portal.azure.com -> App registrations -> New registration
//!   * Supported account types: "Personal Microsoft accounts only"
//!   * Authentication -> "Allow public client flows" = Yes
//!   * Copy the "Application (client) ID" into CLIENT_ID below.
//! Mojang normally requires new app IDs to be approved before they may call the Minecraft API
//! (request at https://aka.ms/AppRegInfo). Until approved, login fails at the last step.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

pub const CLIENT_ID: &str = "YOUR_AZURE_CLIENT_ID";

const DEVICE_URL: &str = "https://login.microsoftonline.com/consumers/oauth2/v2.0/devicecode";
const TOKEN_URL: &str = "https://login.microsoftonline.com/consumers/oauth2/v2.0/token";
const SCOPE: &str = "XboxLive.signin offline_access";

#[derive(Serialize, Deserialize, Clone)]
pub struct Account {
    pub name: String,
    pub uuid: String,
    pub access_token: String,
    pub refresh_token: String,
    pub expires_at: u64,
}

pub struct DeviceInfo {
    pub user_code: String,
    pub url: String,
}

#[derive(Deserialize)]
struct DeviceCode {
    device_code: String,
    user_code: String,
    verification_uri: String,
    expires_in: u64,
    interval: Option<u64>,
}

#[derive(Deserialize)]
struct TokenResp {
    access_token: Option<String>,
    refresh_token: Option<String>,
    error: Option<String>,
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

pub fn load(root: &Path) -> Option<Account> {
    serde_json::from_str(&std::fs::read_to_string(root.join("account.json")).ok()?).ok()
}

pub fn save(root: &Path, acc: &Account) {
    let _ = std::fs::create_dir_all(root);
    if let Ok(s) = serde_json::to_string(acc) {
        let _ = std::fs::write(root.join("account.json"), s);
    }
}

pub fn clear(root: &Path) {
    let _ = std::fs::remove_file(root.join("account.json"));
}

/// Full interactive sign-in. Publishes the code the user must enter into `info`.
pub async fn sign_in(client: &reqwest::Client, info: Arc<Mutex<Option<DeviceInfo>>>) -> Result<Account> {
    if CLIENT_ID.starts_with("YOUR_") {
        bail!("Microsoft login isn't set up yet: put your Azure client ID in launcher/src/auth.rs (see the comment at the top).");
    }

    let dc: DeviceCode = client
        .post(DEVICE_URL)
        .form(&[("client_id", CLIENT_ID), ("scope", SCOPE)])
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;

    *info.lock().unwrap() = Some(DeviceInfo { user_code: dc.user_code.clone(), url: dc.verification_uri.clone() });

    let deadline = Instant::now() + Duration::from_secs(dc.expires_in);
    let mut interval = dc.interval.unwrap_or(5).max(2);
    let (ms_access, ms_refresh): (String, String) = loop {
        if Instant::now() > deadline {
            bail!("Sign-in timed out. Try again.");
        }
        tokio::time::sleep(Duration::from_secs(interval)).await;
        let t: TokenResp = client
            .post(TOKEN_URL)
            .form(&[
                ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                ("client_id", CLIENT_ID),
                ("device_code", dc.device_code.as_str()),
            ])
            .send()
            .await?
            .json()
            .await?;
        if let Some(a) = t.access_token {
            break (a, t.refresh_token.unwrap_or_default());
        }
        match t.error.as_deref() {
            Some("authorization_pending") => {}
            Some("slow_down") => interval += 5,
            Some(e) => bail!("Microsoft sign-in failed: {e}"),
            None => bail!("Unexpected response from Microsoft"),
        }
    };

    minecraft_login(client, &ms_access, ms_refresh).await
}

/// Returns a valid account, refreshing the Minecraft token when it is (nearly) expired.
pub async fn ensure_fresh(client: &reqwest::Client, acc: &Account) -> Result<Account> {
    if now() + 300 < acc.expires_at {
        return Ok(acc.clone());
    }
    let t: TokenResp = client
        .post(TOKEN_URL)
        .form(&[
            ("grant_type", "refresh_token"),
            ("client_id", CLIENT_ID),
            ("refresh_token", acc.refresh_token.as_str()),
            ("scope", SCOPE),
        ])
        .send()
        .await?
        .json()
        .await?;
    let access = t.access_token.context("Your session expired. Please sign in again in Settings.")?;
    minecraft_login(client, &access, t.refresh_token.unwrap_or_else(|| acc.refresh_token.clone())).await
}

async fn minecraft_login(client: &reqwest::Client, ms_access: &str, refresh: String) -> Result<Account> {
    // 1. Xbox Live
    let xbl: Value = client
        .post("https://user.auth.xboxlive.com/user/authenticate")
        .header("Accept", "application/json")
        .json(&json!({
            "Properties": {
                "AuthMethod": "RPS",
                "SiteName": "user.auth.xboxlive.com",
                "RpsTicket": format!("d={ms_access}")
            },
            "RelyingParty": "http://auth.xboxlive.com",
            "TokenType": "JWT"
        }))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let xbl_token = xbl["Token"].as_str().context("no Xbox Live token")?.to_string();
    let uhs = xbl["DisplayClaims"]["xui"][0]["uhs"].as_str().context("no Xbox user hash")?.to_string();

    // 2. XSTS
    let xsts_resp = client
        .post("https://xsts.auth.xboxlive.com/xsts/authorize")
        .header("Accept", "application/json")
        .json(&json!({
            "Properties": { "SandboxId": "RETAIL", "UserTokens": [xbl_token] },
            "RelyingParty": "rp://api.minecraftservices.com/",
            "TokenType": "JWT"
        }))
        .send()
        .await?;
    if xsts_resp.status().as_u16() == 401 {
        let v: Value = xsts_resp.json().await.unwrap_or(Value::Null);
        bail!(
            "This Microsoft account can't use Xbox services (no Xbox profile, or a child account that needs a family adult). Code: {}",
            v["XErr"]
        );
    }
    let xsts: Value = xsts_resp.error_for_status()?.json().await?;
    let xsts_token = xsts["Token"].as_str().context("no XSTS token")?.to_string();

    // 3. Minecraft services
    let mc: Value = client
        .post("https://api.minecraftservices.com/authentication/login_with_xbox")
        .json(&json!({ "identityToken": format!("XBL3.0 x={uhs};{xsts_token}") }))
        .send()
        .await?
        .error_for_status()
        .context("Minecraft login was rejected. If this is a new Azure app, Mojang may need to approve it first (https://aka.ms/AppRegInfo).")?
        .json()
        .await?;
    let mc_token = mc["access_token"].as_str().context("no Minecraft token")?.to_string();
    let expires_in = mc["expires_in"].as_u64().unwrap_or(86_400);

    // 4. Profile (also proves the account owns the game)
    let resp = client.get("https://api.minecraftservices.com/minecraft/profile").bearer_auth(&mc_token).send().await?;
    if resp.status().as_u16() == 404 {
        bail!("This account doesn't own Minecraft: Java Edition.");
    }
    let profile: Value = resp.error_for_status()?.json().await?;

    Ok(Account {
        name: profile["name"].as_str().context("no profile name")?.to_string(),
        uuid: profile["id"].as_str().context("no profile id")?.to_string(),
        access_token: mc_token,
        refresh_token: refresh,
        expires_at: now() + expires_in,
    })
}
