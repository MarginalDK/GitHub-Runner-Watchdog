//! Kommandoer der kaldes fra vinduet (ui/main.js).

use serde::Serialize;
use std::path::PathBuf;
use std::sync::Arc;
use tauri::{AppHandle, State};
use tauri_plugin_autostart::ManagerExt;
use tauri_plugin_dialog::DialogExt;

use crate::config::Config;
use crate::github;
use crate::monitor::{Cmd, Shared, Status};
use crate::runner;
use crate::updater::{self, UpdateInfo};
use crate::wsl::WslDir;

type SharedState<'a> = State<'a, Arc<Shared>>;

#[tauri::command]
pub fn get_status(shared: SharedState<'_>) -> Status {
    shared.status.lock().unwrap().clone()
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Settings {
    config: Config,
    has_token: bool,
    autostart: bool,
    service: Option<String>,
    dir_valid: bool,
    dir_configured: bool,
    /// WSL-distributionen, hvis runner-mappen ligger i WSL.
    wsl_distro: Option<String>,
    log_file: String,
    version: String,
}

#[tauri::command]
pub async fn get_settings(app: AppHandle, shared: SharedState<'_>) -> Result<Settings, String> {
    let config = shared.config();
    let has_token = tokio::task::spawn_blocking(github::load_token)
        .await
        .map_err(|e| e.to_string())?
        .is_some();
    let dir = config.runner_dir.clone();
    Ok(Settings {
        has_token,
        autostart: app.autolaunch().is_enabled().unwrap_or(false),
        service: dir.as_ref().and_then(|d| runner::detect_service(d)).map(|s| s.display_name()),
        dir_valid: dir.as_ref().map(|d| runner::is_runner_dir(d)).unwrap_or(false),
        dir_configured: dir.as_ref().map(|d| runner::is_configured(d)).unwrap_or(false),
        wsl_distro: dir.as_ref().and_then(|d| WslDir::from_path(d)).map(|w| w.distro),
        log_file: shared.events.file_path().display().to_string(),
        version: app.package_info().version.to_string(),
        config,
    })
}

#[tauri::command]
pub fn save_settings(shared: SharedState<'_>, config: Config) -> Result<(), String> {
    let new = config.sanitized();
    let old = shared.config();
    shared.update_config(|c| {
        let paused = c.paused;
        let init = c.autostart_initialized;
        *c = new;
        c.paused = paused;
        c.autostart_initialized = init;
    })?;
    if old.runner_dir != shared.config().runner_dir {
        shared.events.info("Runner-mappen er ændret");
    }
    shared.send(Cmd::ConfigChanged);
    Ok(())
}

#[tauri::command]
pub async fn pick_runner_dir(app: AppHandle) -> Option<String> {
    app.dialog()
        .file()
        .set_title("Vælg mappen med din GitHub runner (fx actions-runner)")
        .blocking_pick_folder()
        .and_then(|p| p.into_path().ok())
        .map(|p| p.display().to_string())
}

/// (er en runner-mappe, er konfigureret, WSL-distribution hvis mappen ligger i WSL)
#[tauri::command]
pub fn check_runner_dir(path: String) -> (bool, bool, Option<String>) {
    let p = PathBuf::from(path);
    (runner::is_runner_dir(&p), runner::is_configured(&p), WslDir::from_path(&p).map(|w| w.distro))
}

#[tauri::command]
pub fn start_runner(shared: SharedState<'_>) {
    shared.send(Cmd::Start);
}

#[tauri::command]
pub fn stop_runner(shared: SharedState<'_>) {
    shared.send(Cmd::Stop);
}

/// "Genopret forbindelse": lukker runneren pænt ned og starter den igen.
#[tauri::command]
pub fn reconnect_runner(shared: SharedState<'_>) {
    shared.send(Cmd::Restart);
}

#[tauri::command]
pub async fn save_token(shared: SharedState<'_>, token: String) -> Result<(), String> {
    let token = token.trim().to_string();
    if token.is_empty() {
        return Err("Tokenet er tomt".into());
    }
    tokio::task::spawn_blocking(move || github::save_token(&token))
        .await
        .map_err(|e| e.to_string())??;
    shared.events.info("GitHub-token er gemt");
    shared.send(Cmd::TokenChanged);
    Ok(())
}

#[tauri::command]
pub async fn delete_token(shared: SharedState<'_>) -> Result<(), String> {
    tokio::task::spawn_blocking(github::delete_token).await.map_err(|e| e.to_string())??;
    shared.events.info("GitHub-token er fjernet");
    shared.send(Cmd::TokenChanged);
    Ok(())
}

/// Tester et token (det indtastede, eller det gemte) mod GitHub's API.
#[tauri::command]
pub async fn test_token(shared: SharedState<'_>, token: Option<String>) -> Result<String, String> {
    let token = match token.map(|t| t.trim().to_string()).filter(|t| !t.is_empty()) {
        Some(t) => t,
        None => tokio::task::spawn_blocking(github::load_token)
            .await
            .map_err(|e| e.to_string())?
            .ok_or("Der er ikke gemt noget token")?,
    };
    let dir = shared.config().runner_dir.ok_or("Vælg runner-mappen først")?;
    let info = runner::read_runner_info(&dir)?;
    let target = github::target(&info.github_url, info.agent_id).ok_or("Ukendt GitHub-URL i .runner")?;
    let result = github::fetch(&github::client(), &target.api_url, &token).await;
    match result {
        github::ApiResult::Online { .. } | github::ApiResult::Offline => {
            Ok(format!("Det virker. GitHub melder \"{}\" for {}", result.label(), info.agent_name))
        }
        github::ApiResult::NotFound => Err(format!(
            "GitHub fandt ikke runneren \"{}\" (id {}). Enten er registreringen slettet, eller tokenet har ikke adgang til {}.",
            info.agent_name, info.agent_id, target.scope_label
        )),
        other => Err(other.label()),
    }
}

#[tauri::command]
pub fn set_autostart(app: AppHandle, enabled: bool) -> Result<bool, String> {
    let al = app.autolaunch();
    if enabled {
        al.enable().map_err(|e| e.to_string())?;
    } else {
        al.disable().map_err(|e| e.to_string())?;
    }
    al.is_enabled().map_err(|e| e.to_string())
}

#[tauri::command]
pub fn open_runner_dir(shared: SharedState<'_>) -> Result<(), String> {
    let dir = shared.config().runner_dir.ok_or("Ingen runner-mappe valgt")?;
    open_in_os(&dir)
}

#[tauri::command]
pub fn open_log_file(shared: SharedState<'_>) -> Result<(), String> {
    open_in_os(shared.events.file_path())
}

fn open_in_os(path: &std::path::Path) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    let program = "open";
    #[cfg(windows)]
    let program = "explorer";
    #[cfg(not(any(target_os = "macos", windows)))]
    let program = "xdg-open";
    std::process::Command::new(program).arg(path).spawn().map(|_| ()).map_err(|e| e.to_string())
}

/// Den opdatering, der allerede er fundet (vinduet spørger, når det åbnes).
#[tauri::command]
pub fn get_update(app: AppHandle) -> Option<UpdateInfo> {
    updater::pending(&app)
}

/// "Søg efter opdateringer" i indstillingerne.
#[tauri::command]
pub async fn check_update(app: AppHandle) -> Result<Option<UpdateInfo>, String> {
    updater::check(&app, true).await
}

/// Henter og installerer den fundne opdatering og genstarter appen.
#[tauri::command]
pub async fn install_update(app: AppHandle) -> Result<(), String> {
    updater::install(app).await
}
