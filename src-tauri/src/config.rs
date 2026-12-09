use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Hvordan runneren startes/stoppes.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ControlMode {
    /// Brug den installerede service hvis der findes en (`.service`), ellers app-styret.
    Auto,
    /// Appen starter selv `run.sh` / `run.cmd` som underproces.
    App,
    /// Styr den installerede service (launchd på macOS, Windows-service på Windows).
    Service,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Config {
    pub runner_dir: Option<PathBuf>,
    pub control_mode: ControlMode,
    /// Genstart automatisk når runneren er nede eller har mistet forbindelsen.
    pub auto_restart: bool,
    /// Hvor længe runneren må forsøge at genoprette forbindelsen selv, før vi genstarter.
    pub reconnect_grace_secs: u64,
    /// Hvor ofte der forsøges igen, så længe runneren ikke har forbindelse.
    /// Watchdog'en giver aldrig op – den bliver ved med dette interval.
    pub retry_interval_secs: u64,
    /// Hvor længe en nystartet runner har til at melde "Listening for Jobs".
    pub start_timeout_secs: u64,
    /// Genstart runneren når computeren vågner fra dvale.
    pub restart_after_wake: bool,
    /// Spørg GitHub's API om runnerens status (kræver token).
    pub api_check: bool,
    /// Hvor længe GitHub må melde "offline", før vi genstarter.
    pub api_offline_grace_secs: u64,
    pub notifications: bool,
    /// Brugeren har trykket "Stop" – watchdog'en rører ikke runneren.
    pub paused: bool,
    /// Autostart er slået til første gang appen kørte (så vi ikke overskriver brugerens valg).
    pub autostart_initialized: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            runner_dir: None,
            control_mode: ControlMode::Auto,
            auto_restart: true,
            reconnect_grace_secs: 60,
            retry_interval_secs: 60,
            start_timeout_secs: 180,
            restart_after_wake: true,
            api_check: false,
            api_offline_grace_secs: 180,
            notifications: true,
            paused: false,
            autostart_initialized: false,
        }
    }
}

impl Config {
    pub fn load(path: &Path) -> Self {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str::<Config>(&s).ok())
            .unwrap_or_default()
            .sanitized()
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let json = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, json).map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, path).map_err(|e| e.to_string())
    }

    pub fn sanitized(mut self) -> Self {
        self.reconnect_grace_secs = self.reconnect_grace_secs.clamp(20, 3600);
        self.retry_interval_secs = self.retry_interval_secs.clamp(30, 900);
        self.start_timeout_secs = self.start_timeout_secs.clamp(60, 3600);
        self.api_offline_grace_secs = self.api_offline_grace_secs.clamp(60, 3600);
        self
    }
}

pub fn home_dir() -> Option<PathBuf> {
    std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from)
}

/// Finder en runner-mappe de typiske steder, så appen virker uden opsætning.
pub fn guess_runner_dir() -> Option<PathBuf> {
    let mut roots: Vec<PathBuf> = Vec::new();
    if let Some(home) = home_dir() {
        roots.push(home);
    }
    if cfg!(windows) {
        roots.push(PathBuf::from("C:\\"));
    }
    for root in roots {
        let direct = root.join("actions-runner");
        if crate::runner::is_configured(&direct) {
            return Some(direct);
        }
        if let Ok(entries) = std::fs::read_dir(&root) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_lowercase();
                if name.starts_with("actions-runner") && crate::runner::is_configured(&entry.path()) {
                    return Some(entry.path());
                }
            }
        }
    }
    None
}
