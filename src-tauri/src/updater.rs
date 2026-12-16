//! Opdateringer: tjekker GitHub Releases for en ny version af appen og installerer den.
//!
//! Appen henter `latest.json` fra den seneste release (se `plugins.updater` i tauri.conf.json).
//! Installerne er signeret med projektets nøgle, og pluginnet afviser en fil, hvis signaturen
//! ikke passer med den offentlige nøgle i appen.

use serde::Serialize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};
use tauri::{AppHandle, Emitter, Manager};
use tauri_plugin_notification::NotificationExt;
use tauri_plugin_updater::{Update, UpdaterExt};
use tokio::sync::oneshot;

use crate::monitor::{Cmd, Shared};
use crate::tray::Tray;

/// Første tjek et halvt minut efter start, så login ikke bliver tungere.
const FIRST_CHECK: Duration = Duration::from_secs(30);
/// Derefter tjekkes der ca. hver 6. time.
const CHECK_EVERY: Duration = Duration::from_secs(6 * 3600);
/// Hvor ofte løkken vågner for at se, om det er tid. Ur-tiden bruges, så dvale tæller med.
const WAKE_EVERY: Duration = Duration::from_secs(15 * 60);

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateInfo {
    pub version: String,
    pub current_version: String,
    pub notes: Option<String>,
}

/// Sendes til vinduet som hændelsen "update".
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateEvent {
    pub update: Option<UpdateInfo>,
    /// Brugeren bad selv om tjekket (vis også "ingen ny version" og fejl).
    pub manual: bool,
    pub error: Option<String>,
}

#[derive(Default)]
pub struct UpdateState {
    pending: Mutex<Option<Update>>,
    /// Den version, der allerede er givet besked om (logges og notificeres kun én gang).
    announced: Mutex<Option<String>>,
    installing: AtomicBool,
}

fn info_of(u: &Update) -> UpdateInfo {
    UpdateInfo {
        version: u.version.clone(),
        current_version: u.current_version.clone(),
        notes: u.body.clone().filter(|b| !b.trim().is_empty()),
    }
}

/// Den ventende opdatering, hvis der er fundet en.
pub fn pending(app: &AppHandle) -> Option<UpdateInfo> {
    app.state::<UpdateState>().pending.lock().unwrap().as_ref().map(info_of)
}

/// Starter det automatiske tjek i baggrunden.
pub fn start(app: AppHandle) {
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(FIRST_CHECK).await;
        let mut last_check: Option<SystemTime> = None;
        loop {
            let due = last_check
                .and_then(|t| SystemTime::now().duration_since(t).ok())
                .map(|d| d >= CHECK_EVERY)
                .unwrap_or(true);
            let enabled = app.state::<Arc<Shared>>().config().check_updates;
            if due && enabled {
                // Fejl (fx ingen netværk) ignoreres her. Der prøves igen ved næste tjek.
                let _ = check(&app, false).await;
                last_check = Some(SystemTime::now());
            }
            tokio::time::sleep(WAKE_EVERY).await;
        }
    });
}

/// Spørger GitHub om en ny version og giver vinduet, tray-menuen og evt. en notifikation besked.
pub async fn check(app: &AppHandle, manual: bool) -> Result<Option<UpdateInfo>, String> {
    let result = async { app.updater().map_err(|e| e.to_string())?.check().await.map_err(|e| e.to_string()) }.await;
    let state = app.state::<UpdateState>();

    let update = match result {
        Ok(u) => u,
        Err(e) => {
            let msg = format!("Kunne ikke søge efter opdateringer: {e}");
            if manual {
                let _ = app.emit("update", UpdateEvent { update: pending(app), manual, error: Some(msg.clone()) });
            }
            return Err(msg);
        }
    };

    let info = update.as_ref().map(info_of);
    *state.pending.lock().unwrap() = update;
    app.state::<Arc<Tray>>().set_update(info.as_ref().map(|i| i.version.as_str()));

    if let Some(i) = &info {
        let first_time = state.announced.lock().unwrap().replace(i.version.clone()).as_deref() != Some(&i.version);
        if first_time {
            let shared = app.state::<Arc<Shared>>();
            shared.events.info(format!("Version {} af Runner Watchdog er klar til at blive installeret", i.version));
            let window_visible = app
                .get_webview_window("main")
                .and_then(|w| w.is_visible().ok())
                .unwrap_or(false);
            if !manual && !window_visible && shared.config().notifications {
                let _ = app
                    .notification()
                    .builder()
                    .title("Ny version af Runner Watchdog")
                    .body(format!(
                        "Version {} er klar. Åbn Runner Watchdog fra menulinjen/systembakken for at installere den.",
                        i.version
                    ))
                    .show();
            }
        }
    }

    let _ = app.emit("update", UpdateEvent { update: info.clone(), manual, error: None });
    Ok(info)
}

/// Henter, installerer og genstarter appen med den nye version.
///
/// Mens en job kører, installeres der ikke. En app-styret runner stoppes pænt, lige før
/// installationen, og startes igen af den nye version. En service røres ikke.
pub async fn install(app: AppHandle) -> Result<(), String> {
    let state = app.state::<UpdateState>();
    let update = state
        .pending
        .lock()
        .unwrap()
        .clone()
        .ok_or("Der er ingen opdatering at installere. Søg efter opdateringer igen.")?;
    if state.installing.swap(true, Ordering::SeqCst) {
        return Err("Opdateringen er allerede i gang.".into());
    }
    let result = install_inner(&app, &update).await;
    if result.is_err() {
        state.installing.store(false, Ordering::SeqCst);
        // Lad watchdog'en passe runneren igen.
        app.state::<Arc<Shared>>().send(Cmd::UpdateAborted);
    }
    result
}

async fn install_inner(app: &AppHandle, update: &Update) -> Result<(), String> {
    let shared = app.state::<Arc<Shared>>().inner().clone();
    if shared.status.lock().unwrap().busy {
        return Err("Et job kører på runneren. Installér opdateringen, når jobbet er færdigt.".into());
    }
    shared.events.info(format!("Henter Runner Watchdog {} …", update.version));

    // Hent (og tjek signaturen) først, så runneren kun er stoppet ganske kort.
    let mut downloaded: u64 = 0;
    let bytes = update
        .download(
            |chunk, total| {
                downloaded += chunk as u64;
                let _ = app.emit("update-progress", (downloaded, total));
            },
            || {},
        )
        .await
        .map_err(|e| {
            let msg = format!("Kunne ikke hente opdateringen: {e}");
            shared.events.error(&msg);
            msg
        })?;

    // Watchdog'en stopper en app-styret runner og holder pause, til den nye version kører.
    // Den afviser, hvis et job er gået i gang i mellemtiden.
    let (tx, rx) = oneshot::channel();
    shared.send(Cmd::PrepareUpdate(tx));
    match tokio::time::timeout(Duration::from_secs(120), rx).await {
        Ok(Ok(Ok(()))) => {}
        Ok(Ok(Err(e))) => return Err(e),
        _ => return Err("Watchdog'en svarede ikke. Prøv igen.".into()),
    }

    shared.events.info(format!("Installerer Runner Watchdog {} og genstarter", update.version));
    // På Windows starter dette installeren og afslutter appen. Installeren starter den nye version.
    update.install(bytes).map_err(|e| {
        let msg = format!("Kunne ikke installere opdateringen: {e}");
        shared.events.error(&msg);
        msg
    })?;
    app.restart();
}

#[cfg(test)]
mod tests {
    /// Opdateringerne kræver, at tauri.conf.json peger på releasens latest.json over https,
    /// har den offentlige nøgle, og at buildet laver signerede updater-filer.
    #[test]
    fn updater_is_configured() {
        let conf: serde_json::Value =
            serde_json::from_str(include_str!("../tauri.conf.json")).expect("tauri.conf.json er ikke gyldig JSON");
        assert_eq!(conf["bundle"]["createUpdaterArtifacts"], true);
        let updater = &conf["plugins"]["updater"];
        let pubkey = updater["pubkey"].as_str().unwrap_or_default();
        assert!(pubkey.len() > 40, "mangler den offentlige nøgle");
        let endpoints = updater["endpoints"].as_array().expect("mangler endpoints");
        assert!(!endpoints.is_empty());
        for e in endpoints {
            let e = e.as_str().unwrap();
            assert!(e.starts_with("https://github.com/") && e.ends_with("/releases/latest/download/latest.json"), "{e}");
        }
    }
}
