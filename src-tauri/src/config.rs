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
    /// Søg automatisk efter nye versioner af appen på GitHub Releases.
    pub check_updates: bool,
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
            check_updates: true,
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
    if cfg!(target_os = "linux") {
        // Almindeligt sted til runnere på Linux-servere.
        roots.push(PathBuf::from("/opt"));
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_or_corrupt_file_gives_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let d = Config::default();

        let c = Config::load(&path);
        assert!(c.auto_restart && !c.paused);
        assert_eq!(c.reconnect_grace_secs, d.reconnect_grace_secs);

        std::fs::write(&path, "{ ikke json").unwrap();
        let c = Config::load(&path);
        assert!(c.auto_restart && !c.paused);
        assert_eq!(c.control_mode, ControlMode::Auto);
    }

    #[test]
    fn older_config_keeps_its_values_and_gets_defaults_for_new_fields() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, r#"{"runnerDir":"/x/actions-runner","controlMode":"app","paused":true}"#).unwrap();
        let c = Config::load(&path);
        assert_eq!(c.runner_dir, Some(PathBuf::from("/x/actions-runner")));
        assert_eq!(c.control_mode, ControlMode::App);
        assert!(c.paused);
        assert_eq!(c.retry_interval_secs, Config::default().retry_interval_secs);
        // Indstillinger fra før 1.3.0 har ikke checkUpdates: søg efter opdateringer som standard.
        assert!(c.check_updates);
    }

    #[test]
    fn update_check_can_be_turned_off() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, r#"{"checkUpdates":false}"#).unwrap();
        assert!(!Config::load(&path).check_updates);
    }

    #[test]
    fn out_of_range_values_are_clamped() {
        // For korte frister ville få watchdog'en til at genstarte i ét væk.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(
            &path,
            r#"{"reconnectGraceSecs":0,"retryIntervalSecs":1,"startTimeoutSecs":5,"apiOfflineGraceSecs":999999}"#,
        )
        .unwrap();
        let c = Config::load(&path);
        assert_eq!(c.reconnect_grace_secs, 20);
        assert_eq!(c.retry_interval_secs, 30);
        assert_eq!(c.start_timeout_secs, 60);
        assert_eq!(c.api_offline_grace_secs, 3600);
    }

    #[test]
    fn save_then_load_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        // Mappen findes ikke endnu – save skal selv oprette den.
        let path = dir.path().join("ny").join("config.json");
        let c = Config {
            runner_dir: Some(PathBuf::from("/runner")),
            control_mode: ControlMode::Service,
            auto_restart: false,
            retry_interval_secs: 120,
            paused: true,
            ..Config::default()
        };
        c.save(&path).unwrap();
        assert!(!path.with_extension("json.tmp").exists(), "midlertidig fil skal være væk");

        let l = Config::load(&path);
        assert_eq!(l.runner_dir, c.runner_dir);
        assert_eq!(l.control_mode, ControlMode::Service);
        assert!(!l.auto_restart && l.paused);
        assert_eq!(l.retry_interval_secs, 120);
    }
}
