//! Valgfri kontrol via GitHub's REST API: er runneren "online" set fra GitHub's side?

use serde::Deserialize;
use std::time::Duration;

const KEYRING_SERVICE: &str = "Runner Watchdog";
const KEYRING_USER: &str = "github-token";

#[derive(Debug, Clone)]
pub struct Target {
    pub api_url: String,
    pub scope_label: String,
}

/// Udleder API-endpoint ud fra `gitHubUrl` i `.runner`:
/// - `https://github.com/ORG`                 → organisation
/// - `https://github.com/OWNER/REPO`          → repository
/// - `https://github.com/enterprises/NAME`    → enterprise
/// GitHub Enterprise Server bruger `https://HOST/api/v3`.
pub fn target(github_url: &str, runner_id: u64) -> Option<Target> {
    let url = reqwest::Url::parse(github_url).ok()?;
    let host = url.host_str()?.to_string();
    let api_base = if host == "github.com" || host == "www.github.com" {
        "https://api.github.com".to_string()
    } else if host.ends_with(".ghe.com") {
        format!("https://api.{host}")
    } else {
        format!("{}://{host}/api/v3", url.scheme())
    };
    let segs: Vec<&str> = url.path_segments()?.filter(|s| !s.is_empty()).collect();
    let (path, label) = match segs.as_slice() {
        ["enterprises", name, ..] => (format!("enterprises/{name}"), format!("Enterprise: {name}")),
        [org] => (format!("orgs/{org}"), format!("Organisation: {org}")),
        [owner, repo, ..] => (format!("repos/{owner}/{repo}"), format!("Repository: {owner}/{repo}")),
        _ => return None,
    };
    Some(Target { api_url: format!("{api_base}/{path}/actions/runners/{runner_id}"), scope_label: label })
}

pub fn scope_label(github_url: &str) -> String {
    target(github_url, 0).map(|t| t.scope_label).unwrap_or_else(|| github_url.to_string())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApiResult {
    Online { busy: bool },
    Offline,
    /// Runneren findes ikke længere på GitHub (registreringen er slettet).
    NotFound,
    Unauthorized(String),
    Failed(String),
}

impl ApiResult {
    pub fn label(&self) -> String {
        match self {
            ApiResult::Online { busy: true } => "online (kører job)".into(),
            ApiResult::Online { busy: false } => "online".into(),
            ApiResult::Offline => "offline".into(),
            ApiResult::NotFound => "ikke fundet – registreringen er slettet".into(),
            ApiResult::Unauthorized(m) => format!("adgang nægtet: {m}"),
            ApiResult::Failed(m) => format!("fejl: {m}"),
        }
    }
}

#[derive(Deserialize)]
struct RunnerResponse {
    status: String,
    #[serde(default)]
    busy: bool,
}

pub fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .user_agent(concat!("runner-watchdog/", env!("CARGO_PKG_VERSION")))
        .build()
        .unwrap_or_default()
}

pub async fn fetch(client: &reqwest::Client, api_url: &str, token: &str) -> ApiResult {
    let resp = client
        .get(api_url)
        .bearer_auth(token)
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .send()
        .await;
    let resp = match resp {
        Ok(r) => r,
        Err(e) => return ApiResult::Failed(short_error(&e)),
    };
    let status = resp.status();
    if status.as_u16() == 404 {
        return ApiResult::NotFound;
    }
    if status.as_u16() == 401 || status.as_u16() == 403 {
        let body = resp.text().await.unwrap_or_default();
        let msg = serde_json::from_str::<serde_json::Value>(&body)
            .ok()
            .and_then(|v| v.get("message").and_then(|m| m.as_str()).map(String::from))
            .unwrap_or_else(|| status.to_string());
        return ApiResult::Unauthorized(msg);
    }
    if !status.is_success() {
        return ApiResult::Failed(format!("HTTP {status}"));
    }
    match resp.json::<RunnerResponse>().await {
        Ok(r) if r.status.eq_ignore_ascii_case("online") => ApiResult::Online { busy: r.busy },
        Ok(_) => ApiResult::Offline,
        Err(e) => ApiResult::Failed(short_error(&e)),
    }
}

fn short_error(e: &reqwest::Error) -> String {
    if e.is_timeout() {
        "timeout".into()
    } else if e.is_connect() {
        "ingen forbindelse".into()
    } else {
        e.to_string()
    }
}

// ---------------------------------------------------------------------------
// Token gemmes i macOS Nøglering / Windows Credential Manager
// ---------------------------------------------------------------------------

fn entry() -> Result<keyring::Entry, String> {
    keyring::Entry::new(KEYRING_SERVICE, KEYRING_USER).map_err(|e| e.to_string())
}

pub fn load_token() -> Option<String> {
    entry().ok()?.get_password().ok().filter(|t| !t.trim().is_empty())
}

pub fn save_token(token: &str) -> Result<(), String> {
    entry()?.set_password(token.trim()).map_err(|e| e.to_string())
}

pub fn delete_token() -> Result<(), String> {
    match entry()?.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(e) => Err(e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derives_targets() {
        let t = target("https://github.com/MyOrg", 33).unwrap();
        assert_eq!(t.api_url, "https://api.github.com/orgs/MyOrg/actions/runners/33");
        let t = target("https://github.com/me/repo", 5).unwrap();
        assert_eq!(t.api_url, "https://api.github.com/repos/me/repo/actions/runners/5");
        let t = target("https://github.com/enterprises/acme", 1).unwrap();
        assert_eq!(t.api_url, "https://api.github.com/enterprises/acme/actions/runners/1");
        let t = target("https://ghe.example.com/org", 2).unwrap();
        assert_eq!(t.api_url, "https://ghe.example.com/api/v3/orgs/org/actions/runners/2");
    }
}
