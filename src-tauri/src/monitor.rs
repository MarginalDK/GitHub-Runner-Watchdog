//! Watchdog'en: samler status fra runnerens log, processer og (valgfrit) GitHub's API,
//! og genstarter runneren når den er nede eller har mistet forbindelsen.

use serde::Serialize;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};
use tauri::{AppHandle, Emitter};
use tauri_plugin_notification::NotificationExt;
use tokio::sync::{mpsc, oneshot};

use crate::config::Config;
use crate::diag::{classify, DiagLine, DiagTail, Signal};
use crate::events::{now_ms, Event, EventLog, Level};
use crate::github::{self, ApiResult};
use crate::runner::{self, EffectiveMode, RunnerInfo, Scanner, Service, ServiceAction};
use crate::tray::Tray;
use crate::wsl::WslDir;

const TICK: Duration = Duration::from_secs(5);
/// Hvis der går så længe mellem to tick, har computeren sovet.
const SLEEP_GAP: Duration = Duration::from_secs(90);
/// Vent lidt efter opvågning, så netværket er oppe igen.
const WAKE_DELAY: Duration = Duration::from_secs(20);
/// Når en runner har været online så længe, nulstilles fejltælleren (bruges til at dæmpe notifikationer).
const STABLE_AFTER: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub enum Health {
    NotConfigured,
    Stopped,
    #[default]
    Starting,
    Online,
    Busy,
    Reconnecting,
    Offline,
    NeedsReconfigure,
    Paused,
    Error,
}

#[derive(Debug)]
pub enum Cmd {
    Start,
    Stop,
    Restart,
    ConfigChanged,
    TokenChanged,
    /// Appen opdateres: stop en app-styret runner pænt og grib ikke ind, før den nye
    /// version kører. Svarer med en fejl, hvis et job kører.
    PrepareUpdate(oneshot::Sender<Result<(), String>>),
    /// Opdateringen mislykkedes: overvåg runneren igen.
    UpdateAborted,
}

#[derive(Debug, Clone, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    pub health: Health,
    pub title: String,
    pub detail: String,
    pub runner_name: Option<String>,
    pub scope: Option<String>,
    pub github_url: Option<String>,
    pub runner_dir: Option<String>,
    pub mode: Option<String>,
    pub listener_pids: Vec<u32>,
    pub busy: bool,
    pub service_installed: bool,
    /// Runneren ligger i WSL: distributionen og mappens sti inde i Linux.
    pub wsl_distro: Option<String>,
    pub wsl_dir: Option<String>,
    pub job: Option<String>,
    pub health_since: i64,
    pub last_online: Option<i64>,
    pub restarts: u32,
    pub last_restart: Option<i64>,
    pub last_restart_reason: Option<String>,
    /// Sekunder til watchdog'en griber ind, hvis tilstanden ikke ændrer sig.
    pub action_in_secs: Option<u64>,
    pub api_enabled: bool,
    pub api: Option<String>,
    pub auto_restart: bool,
    pub paused: bool,
    pub events: Vec<Event>,
    pub updated: i64,
}

pub struct Shared {
    pub config: Mutex<Config>,
    pub config_path: PathBuf,
    pub status: Mutex<Status>,
    pub events: Arc<EventLog>,
    pub tx: mpsc::UnboundedSender<Cmd>,
}

impl Shared {
    pub fn config(&self) -> Config {
        self.config.lock().unwrap().clone()
    }

    pub fn update_config(&self, f: impl FnOnce(&mut Config)) -> Result<Config, String> {
        let mut cfg = self.config.lock().unwrap();
        f(&mut cfg);
        cfg.save(&self.config_path)?;
        Ok(cfg.clone())
    }

    pub fn send(&self, cmd: Cmd) {
        let _ = self.tx.send(cmd);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Conn {
    Unknown,
    Online,
    Reconnecting,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    Start,
    Restart,
}

pub struct Monitor {
    app: AppHandle,
    shared: Arc<Shared>,
    tray: Arc<Tray>,
    rx: Option<mpsc::UnboundedReceiver<Cmd>>,

    tail: DiagTail,
    tail_dir: Option<PathBuf>,
    first_poll: bool,
    scanner: Scanner,
    /// Seneste fejl fra processcanningen (fx svarer WSL ikke), så den kun logges én gang.
    scan_error: Option<String>,
    http: reqwest::Client,
    token: Option<String>,
    token_loaded: bool,

    // Fra runnerens log
    conn: Conn,
    conn_since: Instant,
    job: Option<String>,
    reg_deleted_at: Option<i64>,
    updating_until: Option<Instant>,

    // GitHub API
    api: Option<ApiResult>,
    api_checked_at: Option<Instant>,
    api_offline_since: Option<Instant>,

    // Styring
    child_pid: Option<u32>,
    last_action_at: Option<Instant>,
    next_allowed_action: Option<Instant>,
    failures: u32,
    restarts: u32,
    last_restart_ms: Option<i64>,
    last_restart_reason: Option<String>,
    last_error: Option<String>,
    online_since: Option<Instant>,
    last_online_ms: Option<i64>,
    wake_at: Option<Instant>,
    last_tick_wall: SystemTime,

    health: Health,
    health_since: Instant,
    health_since_ms: i64,
    had_problem: bool,
    last_tray: Option<(Health, String, bool)>,
    /// Appen er ved at blive opdateret: watchdog'en griber ikke ind.
    app_updating: bool,
}

impl Monitor {
    pub fn new(app: AppHandle, shared: Arc<Shared>, tray: Arc<Tray>, rx: mpsc::UnboundedReceiver<Cmd>) -> Self {
        Self {
            app,
            shared,
            tray,
            rx: Some(rx),
            tail: DiagTail::new(),
            tail_dir: None,
            first_poll: true,
            scanner: Scanner::new(),
            scan_error: None,
            http: github::client(),
            token: None,
            token_loaded: false,
            conn: Conn::Unknown,
            conn_since: Instant::now(),
            job: None,
            reg_deleted_at: None,
            updating_until: None,
            api: None,
            api_checked_at: None,
            api_offline_since: None,
            child_pid: None,
            last_action_at: None,
            next_allowed_action: None,
            failures: 0,
            restarts: 0,
            last_restart_ms: None,
            last_restart_reason: None,
            last_error: None,
            online_since: None,
            last_online_ms: None,
            wake_at: None,
            last_tick_wall: SystemTime::now(),
            health: Health::Starting,
            health_since: Instant::now(),
            health_since_ms: now_ms(),
            had_problem: false,
            last_tray: None,
            app_updating: false,
        }
    }

    pub async fn run(mut self) {
        let mut rx = self.rx.take().expect("monitor kan kun køres én gang");
        self.shared.events.info("Runner Watchdog er startet");
        let mut ticker = tokio::time::interval(TICK);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = ticker.tick() => self.tick().await,
                cmd = rx.recv() => match cmd {
                    Some(cmd) => {
                        self.handle(cmd).await;
                        self.tick().await;
                    }
                    None => break,
                },
            }
        }
    }

    fn events(&self) -> &EventLog {
        &self.shared.events
    }

    // -----------------------------------------------------------------------
    // Kommandoer fra UI / tray
    // -----------------------------------------------------------------------

    async fn handle(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::ConfigChanged => {
                self.api_checked_at = None;
                self.api = None;
                self.api_offline_since = None;
                return;
            }
            Cmd::TokenChanged => {
                self.token_loaded = false;
                self.api_checked_at = None;
                self.api = None;
                return;
            }
            Cmd::PrepareUpdate(reply) => {
                let result = self.prepare_update().await;
                let _ = reply.send(result);
                return;
            }
            Cmd::UpdateAborted => {
                if std::mem::take(&mut self.app_updating) {
                    self.events().warn("Opdateringen blev ikke installeret. Watchdog'en passer runneren igen.");
                }
                return;
            }
            Cmd::Start | Cmd::Stop | Cmd::Restart => {}
        }

        let cfg = self.shared.config();
        let Some(dir) = cfg.runner_dir.clone().filter(|d| runner::is_runner_dir(d)) else {
            self.events().error("Der er ikke valgt en gyldig runner-mappe");
            return;
        };
        let service = runner::detect_service(&dir);
        let mode = runner::effective_mode(cfg.control_mode, &service);

        match cmd {
            Cmd::Stop => {
                if let Err(e) = self.shared.update_config(|c| c.paused = true) {
                    self.events().error(format!("Kunne ikke gemme indstillinger: {e}"));
                }
                self.stop(&dir, mode, &service).await;
            }
            Cmd::Start | Cmd::Restart => {
                if let Err(e) = self.shared.update_config(|c| c.paused = false) {
                    self.events().error(format!("Kunne ikke gemme indstillinger: {e}"));
                }
                // Brugeren vil prøve igen – glem gamle fejl og back-off.
                self.reg_deleted_at = None;
                self.failures = 0;
                self.next_allowed_action = Some(Instant::now() + Duration::from_secs(30));
                let action = if matches!(cmd, Cmd::Start) { Action::Start } else { Action::Restart };
                self.perform(&cfg, action, &dir, mode, &service, "manuelt", true).await;
            }
            _ => {}
        }
    }

    /// Gør klar til at appen opdateres og genstartes. Et kørende job afbrydes aldrig.
    async fn prepare_update(&mut self) -> Result<(), String> {
        let cfg = self.shared.config();
        let Some(dir) = cfg.runner_dir.clone().filter(|d| runner::is_runner_dir(d)) else {
            self.app_updating = true;
            return Ok(());
        };
        let procs = self.scanner.scan(&dir).await;
        let listener = !procs.listener.is_empty();
        if listener && (!procs.worker.is_empty() || self.job.is_some()) {
            return Err("Et job kører på runneren. Installér opdateringen, når jobbet er færdigt.".into());
        }
        self.app_updating = true;

        // En service kører uafhængigt af appen og fortsætter under opdateringen.
        let service = runner::detect_service(&dir);
        let app_mode = runner::effective_mode(cfg.control_mode, &service) == EffectiveMode::App;
        if !app_mode || !listener {
            return Ok(());
        }
        // Den app-styrede runner er en underproces af appen: stop den pænt, så den afmelder
        // sig hos GitHub. Den nye version starter den igen.
        self.events().info("Stopper runneren, mens Runner Watchdog opdateres");
        match runner::stop_app_mode(&dir, &mut self.scanner, self.child_pid.take()).await {
            Ok(()) => {
                self.conn = Conn::Unknown;
                self.job = None;
                Ok(())
            }
            Err(e) => {
                self.app_updating = false;
                Err(format!("Kunne ikke stoppe runneren før opdateringen: {e}"))
            }
        }
    }

    async fn stop(&mut self, dir: &Path, mode: EffectiveMode, service: &Option<Service>) {
        self.events().info("Stopper runneren (manuelt)");
        match (mode, service) {
            (EffectiveMode::Service, Some(svc)) => {
                let svc = svc.clone();
                let res = tokio::task::spawn_blocking(move || runner::service_control(&svc, ServiceAction::Stop))
                    .await
                    .unwrap_or_else(|e| Err(e.to_string()));
                if let Err(e) = res {
                    self.events().error(format!("Kunne ikke stoppe servicen: {e}"));
                }
            }
            _ => {
                if let Err(e) = runner::stop_app_mode(dir, &mut self.scanner, self.child_pid.take()).await {
                    self.events().error(e);
                }
            }
        }
        self.conn = Conn::Unknown;
        self.job = None;
        self.wake_at = None;
    }

    #[allow(clippy::too_many_arguments)]
    async fn perform(
        &mut self,
        cfg: &Config,
        action: Action,
        dir: &Path,
        mode: EffectiveMode,
        service: &Option<Service>,
        reason: &str,
        manual: bool,
    ) {
        let verb = if action == Action::Start { "Starter" } else { "Genstarter" };
        if manual {
            self.events().info(format!("{verb} runneren (manuelt)"));
        } else {
            self.events().warn(format!("{verb} runneren: {reason}"));
            if cfg.notifications && self.failures < 3 {
                self.notify(&format!("{verb} GitHub runneren"), reason);
            }
        }

        let result = match (mode, service) {
            (EffectiveMode::Service, Some(svc)) => {
                let svc = svc.clone();
                let act = if action == Action::Start { ServiceAction::Start } else { ServiceAction::Restart };
                tokio::task::spawn_blocking(move || runner::service_control(&svc, act))
                    .await
                    .unwrap_or_else(|e| Err(e.to_string()))
            }
            _ => match action {
                Action::Restart => {
                    // Kunne den gamle runner ikke stoppes, startes der ikke en til ved siden af.
                    match runner::stop_app_mode(dir, &mut self.scanner, self.child_pid.take()).await {
                        Ok(()) => self.spawn_runner(dir),
                        Err(e) => Err(e),
                    }
                }
                Action::Start => {
                    let procs = self.scanner.scan(dir).await;
                    if let Some(e) = procs.error {
                        Err(format!("Kan ikke se, om runneren allerede kører: {e}"))
                    } else if !procs.listener.is_empty() {
                        // Kører allerede – intet at gøre.
                        Ok(())
                    } else {
                        self.spawn_runner(dir)
                    }
                }
            },
        };

        let now = Instant::now();
        self.conn = Conn::Unknown;
        self.job = None;
        self.wake_at = None;
        self.api_offline_since = None;
        // Giv runneren et minut før API'et spørges igen.
        self.api_checked_at = Some(now);
        self.last_action_at = Some(now);
        self.set_health(Health::Starting, now);

        match result {
            Ok(()) => {
                if !manual || action == Action::Restart {
                    self.restarts += 1;
                    self.last_restart_ms = Some(now_ms());
                    self.last_restart_reason = Some(if manual { "Manuel genstart".into() } else { reason.to_string() });
                }
                self.last_error = None;
            }
            Err(e) => {
                self.events().error(format!("{verb} mislykkedes: {e}"));
                self.last_error = Some(e);
            }
        }
    }

    fn spawn_runner(&mut self, dir: &Path) -> Result<(), String> {
        runner::spawn_app_mode(dir, self.shared.events.clone()).map(|pid| {
            self.child_pid = Some(pid);
        })
    }

    // -----------------------------------------------------------------------
    // Overvågning
    // -----------------------------------------------------------------------

    async fn tick(&mut self) {
        let cfg = self.shared.config();
        let now = Instant::now();
        self.detect_wake(&cfg, now);

        let dir = match cfg.runner_dir.clone() {
            Some(d) if runner::is_runner_dir(&d) => d,
            other => {
                let detail = if other.is_some() {
                    "Den valgte mappe indeholder ikke en GitHub Actions runner."
                } else {
                    "Vælg mappen med din GitHub runner under Indstillinger."
                };
                let status = Status {
                    health: Health::NotConfigured,
                    title: "Ikke sat op".into(),
                    detail: detail.into(),
                    runner_dir: other.map(|d| d.display().to_string()),
                    ..self.base_status(&cfg)
                };
                self.set_health(Health::NotConfigured, now);
                self.emit(status);
                return;
            }
        };

        if self.tail_dir.as_ref() != Some(&dir) {
            self.reset_for_dir(&dir);
        }

        let info = runner::read_runner_info(&dir);
        let service = runner::detect_service(&dir);
        let mode = runner::effective_mode(cfg.control_mode, &service);

        // Er runneren konfigureret igen siden registreringen blev slettet?
        if let (Some(deleted), Some(mtime)) = (self.reg_deleted_at, runner::runner_file_mtime(&dir)) {
            let mtime_ms = mtime
                .duration_since(SystemTime::UNIX_EPOCH)
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0);
            if mtime_ms > deleted {
                self.reg_deleted_at = None;
                self.events().info("Runneren er konfigureret igen");
            }
        }

        // Runnerens egen log
        let lines = self.tail.poll(&dir);
        let initial = std::mem::replace(&mut self.first_poll, false);
        let show_from = if initial { lines.len().saturating_sub(30) } else { 0 };
        for (i, line) in lines.iter().enumerate() {
            self.apply_line(line, i >= show_from);
        }

        // Processer
        let procs = self.scanner.scan(&dir).await;
        if procs.error != self.scan_error {
            match &procs.error {
                Some(e) => self.events().warn(format!("Kan ikke se runnerens processer: {e}")),
                None => self.events().info("Runnerens processer kan ses igen"),
            }
            self.scan_error = procs.error.clone();
        }
        let listener = !procs.listener.is_empty();
        if !listener && procs.error.is_none() {
            self.conn = Conn::Unknown;
            self.job = None;
        }
        let busy = listener && (!procs.worker.is_empty() || self.job.is_some());

        // GitHub API
        if cfg.api_check {
            self.check_api(&info, now).await;
        } else {
            self.api = None;
            self.api_offline_since = None;
        }

        let updating = self.updating_until.map(|t| now < t).unwrap_or(false);
        let info_err = info.as_ref().err().cloned();
        let decision = evaluate(
            &Snapshot {
                not_configured: info_err.as_deref(),
                procs_error: procs.error.as_deref(),
                reg_deleted: self.reg_deleted_at.is_some(),
                listener,
                busy,
                job: self.job.as_deref(),
                updating,
                conn: self.conn,
                conn_since: self.conn_since,
                api_offline_since: self.api_offline_since,
                last_action_at: self.last_action_at,
                last_error: self.last_error.as_deref(),
                prev_health: self.health,
                health_since: self.health_since,
                wake_at: self.wake_at,
                next_allowed_action: self.next_allowed_action,
            },
            &cfg,
            now,
        );
        let Decision { health, title, detail, act, mut action_at, clear_wake } = decision;
        if clear_wake {
            self.wake_at = None;
        }

        let prev = self.health;
        self.set_health(health, now);
        self.on_transition(&cfg, prev, health, &detail);

        if matches!(health, Health::Online | Health::Busy) {
            let since = *self.online_since.get_or_insert(now);
            self.last_online_ms = Some(now_ms());
            self.last_error = None;
            if now.saturating_duration_since(since) >= STABLE_AFTER {
                self.failures = 0;
            }
        } else {
            self.online_since = None;
        }

        // ---- Watchdog: griber ind ----
        let mut status_override: Option<(String, String)> = None;
        if self.app_updating {
            status_override = Some((
                "Opdaterer Runner Watchdog…".into(),
                "Runneren startes igen, når den nye version kører.".into(),
            ));
            action_at = None;
        } else if let Some((action, reason)) = act {
            self.perform(&cfg, action, &dir, mode, &service, &reason, false).await;
            self.failures += 1;
            // Fast interval: watchdog'en giver aldrig op, uanset hvor længe forbindelsen har været væk.
            let retry = Duration::from_secs(cfg.retry_interval_secs);
            self.next_allowed_action = Some(Instant::now() + retry);
            let verb = if action == Action::Start { "Starter…" } else { "Genstarter…" };
            status_override = Some((verb.into(), capitalize(&reason)));
            action_at = None;
        }

        // ---- Byg status ----
        let (title, detail) = status_override.unwrap_or((title, detail));
        let info = info.ok();
        let wsl = WslDir::from_path(&dir);
        let mode_label = match (mode, &service) {
            (EffectiveMode::Service, Some(Service::Launchd { label, .. })) => format!("Service (launchd: {label})"),
            (EffectiveMode::Service, Some(Service::Windows { name })) => format!("Windows-service ({name})"),
            (EffectiveMode::Service, Some(Service::Systemd { unit })) => format!("Service (systemd: {unit})"),
            (EffectiveMode::Service, Some(Service::WslSystemd { distro, unit })) => {
                format!("Service i WSL {distro} (systemd: {unit})")
            }
            _ => {
                let base = if service.is_some() { "App-styret (service ignoreres)" } else { "App-styret (run-script)" };
                match &wsl {
                    Some(w) => format!("{base} i WSL {}", w.distro),
                    None => base.into(),
                }
            }
        };
        let status = Status {
            health: self.health,
            title,
            detail,
            runner_name: info.as_ref().map(|i| i.agent_name.clone()),
            scope: info.as_ref().map(|i| github::scope_label(&i.github_url)),
            github_url: info.as_ref().map(|i| i.github_url.clone()),
            runner_dir: Some(dir.display().to_string()),
            mode: Some(mode_label),
            listener_pids: procs.listener.clone(),
            busy,
            service_installed: service.is_some(),
            wsl_distro: wsl.as_ref().map(|w| w.distro.clone()),
            wsl_dir: wsl.as_ref().map(|w| w.dir.clone()),
            job: self.job.clone(),
            action_in_secs: action_at.map(|t| t.saturating_duration_since(now).as_secs()),
            api: self.api.as_ref().map(|a| a.label()),
            ..self.base_status(&cfg)
        };
        self.emit(status);
    }

    fn base_status(&self, cfg: &Config) -> Status {
        Status {
            health: self.health,
            health_since: self.health_since_ms,
            last_online: self.last_online_ms,
            restarts: self.restarts,
            last_restart: self.last_restart_ms,
            last_restart_reason: self.last_restart_reason.clone(),
            api_enabled: cfg.api_check,
            auto_restart: cfg.auto_restart,
            paused: cfg.paused,
            runner_dir: cfg.runner_dir.as_ref().map(|d| d.display().to_string()),
            ..Default::default()
        }
    }

    fn reset_for_dir(&mut self, dir: &Path) {
        self.tail = DiagTail::new();
        self.tail_dir = Some(dir.to_path_buf());
        self.first_poll = true;
        self.conn = Conn::Unknown;
        self.job = None;
        self.reg_deleted_at = None;
        self.updating_until = None;
        self.api = None;
        self.api_checked_at = None;
        self.api_offline_since = None;
        self.last_error = None;
        self.failures = 0;
        self.next_allowed_action = None;
        self.scan_error = None;
        match WslDir::from_path(dir) {
            Some(w) => self.events().info(format!("Overvåger runneren i WSL ({}): {}", w.distro, w.dir)),
            None => self.events().info(format!("Overvåger runneren i {}", dir.display())),
        }
    }

    fn set_health(&mut self, health: Health, now: Instant) {
        if health != self.health {
            self.health = health;
            self.health_since = now;
            self.health_since_ms = now_ms();
        }
    }

    fn apply_line(&mut self, line: &DiagLine, show: bool) {
        let ts = line.ts.unwrap_or_else(now_ms);
        if show {
            let level = if line.is_error { Level::Error } else { Level::Runner };
            self.shared.events.push_at(level, line.text.clone(), ts);
        }
        let at = instant_at(ts);
        match classify(&line.text) {
            Signal::Online => {
                self.conn = Conn::Online;
                self.conn_since = at;
                self.reg_deleted_at = None;
            }
            Signal::Reconnecting => {
                if self.conn != Conn::Reconnecting {
                    self.conn = Conn::Reconnecting;
                    self.conn_since = at;
                }
            }
            Signal::JobStarted(name) => self.job = Some(name),
            Signal::JobFinished => self.job = None,
            Signal::RegistrationDeleted => self.reg_deleted_at = Some(ts),
            Signal::Fatal => self.conn = Conn::Unknown,
            Signal::Updating => self.updating_until = Some(at + Duration::from_secs(300)),
            Signal::None => {}
        }
    }

    fn detect_wake(&mut self, cfg: &Config, now: Instant) {
        let wall = SystemTime::now();
        let gap = wall.duration_since(self.last_tick_wall).unwrap_or_default();
        self.last_tick_wall = wall;
        if gap >= SLEEP_GAP {
            self.events().info(format!("Computeren har været i dvale i ca. {}", fmt_duration(gap)));
            if cfg.restart_after_wake && !cfg.paused {
                self.wake_at = Some(now + WAKE_DELAY);
            }
        }
    }

    async fn check_api(&mut self, info: &Result<RunnerInfo, String>, now: Instant) {
        let interval = if matches!(self.api, Some(ApiResult::Offline)) { 30 } else { 60 };
        if self.api_checked_at.map(|t| now.saturating_duration_since(t) < Duration::from_secs(interval)).unwrap_or(false) {
            return;
        }
        self.api_checked_at = Some(now);

        if !self.token_loaded {
            self.token = tokio::task::spawn_blocking(github::load_token).await.ok().flatten();
            self.token_loaded = true;
        }
        let Ok(info) = info else { return };
        let result = match (&self.token, github::target(&info.github_url, info.agent_id)) {
            (None, _) => ApiResult::Unauthorized("intet token gemt".into()),
            (_, None) => ApiResult::Failed(format!("ukendt GitHub-URL: {}", info.github_url)),
            (Some(token), Some(target)) => github::fetch(&self.http, &target.api_url, token).await,
        };
        if result == ApiResult::Offline {
            self.api_offline_since.get_or_insert(now);
        } else {
            self.api_offline_since = None;
        }
        if self.api.as_ref() != Some(&result) {
            let level = match result {
                ApiResult::Online { .. } => Level::Info,
                _ => Level::Warn,
            };
            let mut label = result.label();
            if result == ApiResult::NotFound {
                label = "ikke fundet (registreringen er slettet, eller tokenet mangler adgang)".into();
            }
            self.shared.events.push(level, format!("GitHub API: {label}"));
        }
        self.api = Some(result);
    }

    fn on_transition(&mut self, cfg: &Config, prev: Health, next: Health, detail: &str) {
        if prev == next || !cfg.notifications {
            return;
        }
        let was_ok = matches!(prev, Health::Online | Health::Busy);
        match next {
            Health::Reconnecting | Health::Stopped | Health::Offline | Health::Error if was_ok => {
                self.had_problem = true;
                self.notify("GitHub runneren har mistet forbindelsen", detail);
            }
            Health::NeedsReconfigure => {
                self.had_problem = true;
                self.notify(
                    "GitHub runneren skal konfigureres igen",
                    "Registreringen er slettet på GitHub. Åbn Runner Watchdog for vejledning.",
                );
            }
            Health::Online if self.had_problem => {
                self.had_problem = false;
                self.notify("GitHub runneren er online igen", "Forbundet og klar til jobs.");
            }
            _ => {}
        }
    }

    fn notify(&self, title: &str, body: &str) {
        let _ = self.app.notification().builder().title(title).body(body).show();
    }

    fn emit(&mut self, mut status: Status) {
        status.events = self.shared.events.snapshot(200);
        status.updated = now_ms();
        let key = (status.health, status.title.clone(), status.paused);
        if self.last_tray.as_ref() != Some(&key) {
            self.tray.update(status.health, &status.title, status.runner_name.as_deref(), status.paused);
            self.last_tray = Some(key);
        }
        let _ = self.app.emit("status", &status);
        *self.shared.status.lock().unwrap() = status;
    }
}

// ---------------------------------------------------------------------------
// Beslutningslogik (ren funktion – ingen sideeffekter, så den kan testes)
// ---------------------------------------------------------------------------

/// Alt, hvad watchdog'en ved om runneren på ét tidspunkt.
#[derive(Debug, Clone)]
struct Snapshot<'a> {
    /// `Some(fejl)` hvis runneren ikke er konfigureret (`.runner` mangler/er ugyldig).
    not_configured: Option<&'a str>,
    /// `Some(fejl)` hvis processerne ikke kunne undersøges. Så vides det ikke, om runneren
    /// kører, og watchdog'en griber ikke ind (den kunne ellers starte en runner mere).
    procs_error: Option<&'a str>,
    /// GitHub har slettet registreringen.
    reg_deleted: bool,
    /// `Runner.Listener` kører.
    listener: bool,
    /// Et job kører.
    busy: bool,
    job: Option<&'a str>,
    /// Runneren opdaterer sig selv.
    updating: bool,
    conn: Conn,
    conn_since: Instant,
    api_offline_since: Option<Instant>,
    last_action_at: Option<Instant>,
    last_error: Option<&'a str>,
    /// Tilstanden ved sidste tick, og hvornår den startede.
    prev_health: Health,
    health_since: Instant,
    /// Genstart efter dvale er planlagt til dette tidspunkt.
    wake_at: Option<Instant>,
    /// Tidligste tidspunkt for næste indgreb (fast interval mellem forsøg).
    next_allowed_action: Option<Instant>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Decision {
    health: Health,
    title: String,
    detail: String,
    /// Indgreb der skal udføres nu.
    act: Option<(Action, String)>,
    /// Hvornår watchdog'en griber ind, hvis intet ændrer sig.
    action_at: Option<Instant>,
    /// En planlagt genstart efter dvale er brugt eller ikke længere relevant.
    clear_wake: bool,
}

/// Udleder runnerens tilstand og afgør, om watchdog'en skal starte/genstarte den.
fn evaluate(s: &Snapshot, cfg: &Config, now: Instant) -> Decision {
    let grace = Duration::from_secs(cfg.reconnect_grace_secs);
    let start_timeout = Duration::from_secs(cfg.start_timeout_secs);
    let api_grace = Duration::from_secs(cfg.api_offline_grace_secs);
    let api_offline_for = s.api_offline_since.map(|t| now.saturating_duration_since(t));

    // ---- Afled tilstand ----
    let recently_acted = s.last_action_at.map(|t| now.saturating_duration_since(t) < Duration::from_secs(45)).unwrap_or(false);
    let (health, title, detail): (Health, String, String) = if let Some(e) = s.not_configured {
        (Health::NotConfigured, "Ikke konfigureret".into(), e.to_string())
    } else if cfg.paused {
        (
            Health::Paused,
            "Stoppet".into(),
            "Du har stoppet runneren. Tryk Start for at starte den og genoptage overvågningen.".into(),
        )
    } else if s.reg_deleted {
        (
            Health::NeedsReconfigure,
            "Skal konfigureres igen".into(),
            "GitHub har slettet runner-registreringen. Kør config igen i runner-mappen (se vejledningen nedenfor) og tryk Start.".into(),
        )
    } else if let Some(e) = s.procs_error {
        (Health::Error, "Kan ikke se runneren".into(), format!("Kunne ikke undersøge, om runneren kører: {e}"))
    } else if !s.listener {
        if recently_acted {
            (Health::Starting, "Starter…".into(), "Venter på at runner-processen starter.".into())
        } else if let Some(err) = s.last_error {
            (Health::Error, "Kunne ikke starte".into(), err.to_string())
        } else {
            (Health::Stopped, "Kører ikke".into(), "Runner-processen kører ikke.".into())
        }
    } else if s.busy {
        (
            Health::Busy,
            "Kører job".into(),
            s.job.map(str::to_string).unwrap_or_else(|| "Runneren udfører et job.".into()),
        )
    } else if s.updating {
        (Health::Starting, "Opdaterer…".into(), "Runneren opdaterer sig selv og genstarter om lidt.".into())
    } else {
        match s.conn {
            Conn::Reconnecting => (
                Health::Reconnecting,
                "Forbindelsen er mistet".into(),
                format!(
                    "Runneren har forsøgt at genoprette forbindelsen til GitHub i {}.",
                    fmt_duration(now.saturating_duration_since(s.conn_since))
                ),
            ),
            Conn::Online if api_offline_for.map(|d| d >= api_grace).unwrap_or(false) => (
                Health::Offline,
                "Offline ifølge GitHub".into(),
                "Runneren tror selv den er forbundet, men GitHub melder den offline.".into(),
            ),
            Conn::Online => (Health::Online, "Online".into(), "Forbundet til GitHub og klar til jobs.".into()),
            Conn::Unknown => (Health::Starting, "Forbinder…".into(), "Venter på at runneren melder sig klar.".into()),
        }
    };
    // Skifter tilstanden, starter dens ur forfra.
    let health_since = if health == s.prev_health { s.health_since } else { now };

    // ---- Skal vi gribe ind? ----
    let mut planned: Option<(Action, String)> = None;
    let mut action_at: Option<Instant> = None;
    let mut clear_wake = false;
    if cfg.auto_restart && !cfg.paused && s.not_configured.is_none() && s.procs_error.is_none() && !s.updating {
        match health {
            Health::Stopped | Health::Error => {
                planned = Some((Action::Start, "runneren kørte ikke".into()));
            }
            Health::Starting if s.listener => {
                let deadline = health_since + start_timeout;
                action_at = Some(deadline);
                if now >= deadline {
                    planned = Some((
                        Action::Restart,
                        format!("runneren meldte sig ikke klar inden for {}", fmt_duration(start_timeout)),
                    ));
                }
            }
            Health::Reconnecting => {
                let deadline = s.conn_since + grace;
                action_at = Some(deadline);
                if now >= deadline {
                    planned = Some((
                        Action::Restart,
                        format!("ingen forbindelse til GitHub i {}", fmt_duration(now.saturating_duration_since(s.conn_since))),
                    ));
                }
            }
            Health::Offline => {
                planned = Some((Action::Restart, "GitHub meldte runneren offline".into()));
            }
            _ => {}
        }

        if let Some(wake_at) = s.wake_at {
            if s.busy {
                clear_wake = true;
            } else if now >= wake_at {
                clear_wake = true;
                if planned.is_none() && s.listener {
                    planned = Some((Action::Restart, "computeren er vågnet fra dvale".into()));
                }
            } else if planned.is_none() {
                action_at = Some(wake_at);
            }
        }
    }

    if let Some(allowed) = s.next_allowed_action {
        if action_at.map(|a| a < allowed).unwrap_or(planned.is_some()) {
            action_at = Some(allowed);
        }
    }

    let allowed = s.next_allowed_action.map(|t| now >= t).unwrap_or(true);
    let act = planned.filter(|_| allowed);
    if act.is_some() {
        action_at = None;
    }

    Decision { health, title, detail, act, action_at, clear_wake }
}

/// Omregner et tidsstempel fra logfilen til et `Instant`.
fn instant_at(ts_ms: i64) -> Instant {
    let now = Instant::now();
    let age = now_ms() - ts_ms;
    if age <= 0 {
        return now;
    }
    now.checked_sub(Duration::from_millis(age as u64)).unwrap_or(now)
}

pub fn fmt_duration(d: Duration) -> String {
    let s = d.as_secs();
    if s < 60 {
        format!("{s} sek.")
    } else if s < 3600 {
        format!("{} min.", s / 60)
    } else if s < 86_400 {
        format!("{} t. {} min.", s / 3600, (s % 3600) / 60)
    } else {
        format!("{} døgn", s / 86_400)
    }
}

fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn secs(s: u64) -> Duration {
        Duration::from_secs(s)
    }

    /// Fast "nu" langt fra programstart, så vi kan regne baglæns uden underløb.
    fn now() -> Instant {
        Instant::now() + secs(100_000)
    }

    /// En sund runner: kører, er forbundet og har været det længe.
    fn healthy(now: Instant) -> Snapshot<'static> {
        Snapshot {
            not_configured: None,
            procs_error: None,
            reg_deleted: false,
            listener: true,
            busy: false,
            job: None,
            updating: false,
            conn: Conn::Online,
            conn_since: now - secs(3600),
            api_offline_since: None,
            last_action_at: None,
            last_error: None,
            prev_health: Health::Online,
            health_since: now - secs(3600),
            wake_at: None,
            next_allowed_action: None,
        }
    }

    fn cfg() -> Config {
        Config::default()
    }

    fn action(d: &Decision) -> Option<Action> {
        d.act.as_ref().map(|(a, _)| *a)
    }

    #[test]
    fn healthy_runner_is_left_alone() {
        let n = now();
        let d = evaluate(&healthy(n), &cfg(), n);
        assert_eq!(d.health, Health::Online);
        assert_eq!(d.act, None);
        assert_eq!(d.action_at, None);
    }

    // ---- Et job må aldrig blive afbrudt ----

    #[test]
    fn never_interrupts_a_running_job() {
        let n = now();
        let s = Snapshot {
            busy: true,
            job: Some("build"),
            // Selv om alt andet peger på en genstart:
            conn: Conn::Reconnecting,
            conn_since: n - secs(3600),
            api_offline_since: Some(n - secs(3600)),
            wake_at: Some(n - secs(60)),
            ..healthy(n)
        };
        let d = evaluate(&s, &cfg(), n);
        assert_eq!(d.health, Health::Busy);
        assert_eq!(d.detail, "build");
        assert_eq!(d.act, None);
        assert!(d.clear_wake, "en genstart efter dvale skal droppes, når et job kører");
    }

    // ---- Runneren kører ikke ----

    #[test]
    fn starts_a_stopped_runner_immediately() {
        let n = now();
        let s = Snapshot { listener: false, conn: Conn::Unknown, ..healthy(n) };
        let d = evaluate(&s, &cfg(), n);
        assert_eq!(d.health, Health::Stopped);
        assert_eq!(action(&d), Some(Action::Start));
    }

    #[test]
    fn retries_after_a_failed_start() {
        let n = now();
        let s = Snapshot {
            listener: false,
            last_action_at: Some(n - secs(120)),
            last_error: Some("Fandt ikke run.sh"),
            ..healthy(n)
        };
        let d = evaluate(&s, &cfg(), n);
        assert_eq!(d.health, Health::Error);
        assert_eq!(d.detail, "Fandt ikke run.sh");
        assert_eq!(action(&d), Some(Action::Start));
    }

    #[test]
    fn waits_for_the_process_right_after_starting_it() {
        let n = now();
        let s = Snapshot { listener: false, last_action_at: Some(n - secs(10)), ..healthy(n) };
        let d = evaluate(&s, &cfg(), n);
        assert_eq!(d.health, Health::Starting);
        assert_eq!(d.act, None);
    }

    // ---- Mistet forbindelse ----

    #[test]
    fn gives_the_runner_time_to_reconnect_itself() {
        let n = now();
        let grace = secs(cfg().reconnect_grace_secs);
        let s = Snapshot { conn: Conn::Reconnecting, conn_since: n - secs(10), ..healthy(n) };
        let d = evaluate(&s, &cfg(), n);
        assert_eq!(d.health, Health::Reconnecting);
        assert_eq!(d.act, None);
        assert_eq!(d.action_at, Some(n - secs(10) + grace));
    }

    #[test]
    fn restarts_when_reconnect_grace_has_passed() {
        let n = now();
        let grace = cfg().reconnect_grace_secs;
        let s = Snapshot { conn: Conn::Reconnecting, conn_since: n - secs(grace), ..healthy(n) };
        let d = evaluate(&s, &cfg(), n);
        assert_eq!(action(&d), Some(Action::Restart));
    }

    // ---- Runneren melder sig ikke klar ----

    #[test]
    fn restarts_a_runner_that_never_becomes_ready() {
        let n = now();
        let timeout = cfg().start_timeout_secs;
        let waiting = Snapshot { conn: Conn::Unknown, prev_health: Health::Starting, ..healthy(n) };

        let s = Snapshot { health_since: n - secs(timeout - 1), ..waiting.clone() };
        assert_eq!(evaluate(&s, &cfg(), n).act, None);

        let s = Snapshot { health_since: n - secs(timeout), ..waiting };
        assert_eq!(action(&evaluate(&s, &cfg(), n)), Some(Action::Restart));
    }

    #[test]
    fn start_timeout_counts_from_when_starting_began() {
        // Var runneren online før, starter fristen nu – ikke da den blev online.
        let n = now();
        let s = Snapshot { conn: Conn::Unknown, prev_health: Health::Online, health_since: n - secs(99_999), ..healthy(n) };
        let d = evaluate(&s, &cfg(), n);
        assert_eq!(d.health, Health::Starting);
        assert_eq!(d.act, None);
        assert_eq!(d.action_at, Some(n + secs(cfg().start_timeout_secs)));
    }

    #[test]
    fn does_not_restart_while_the_runner_updates_itself() {
        let n = now();
        let s = Snapshot { updating: true, conn: Conn::Reconnecting, conn_since: n - secs(3600), ..healthy(n) };
        let d = evaluate(&s, &cfg(), n);
        assert_eq!(d.health, Health::Starting);
        assert_eq!(d.act, None);
    }

    // ---- GitHub's API ----

    #[test]
    fn restarts_when_github_reports_offline_beyond_grace() {
        let n = now();
        let grace = cfg().api_offline_grace_secs;

        let s = Snapshot { api_offline_since: Some(n - secs(grace - 1)), ..healthy(n) };
        let d = evaluate(&s, &cfg(), n);
        assert_eq!(d.health, Health::Online);
        assert_eq!(d.act, None);

        let s = Snapshot { api_offline_since: Some(n - secs(grace)), ..healthy(n) };
        let d = evaluate(&s, &cfg(), n);
        assert_eq!(d.health, Health::Offline);
        assert_eq!(action(&d), Some(Action::Restart));
    }

    // ---- Dvale ----

    #[test]
    fn restarts_after_wake_once_the_delay_has_passed() {
        let n = now();
        let s = Snapshot { wake_at: Some(n + secs(5)), ..healthy(n) };
        let d = evaluate(&s, &cfg(), n);
        assert_eq!(d.act, None);
        assert_eq!(d.action_at, Some(n + secs(5)));
        assert!(!d.clear_wake);

        let s = Snapshot { wake_at: Some(n), ..healthy(n) };
        let d = evaluate(&s, &cfg(), n);
        assert_eq!(d.act.as_ref().map(|(a, r)| (*a, r.as_str())), Some((Action::Restart, "computeren er vågnet fra dvale")));
        assert!(d.clear_wake);
    }

    #[test]
    fn wake_does_not_turn_a_start_into_a_restart() {
        let n = now();
        let s = Snapshot { listener: false, wake_at: Some(n - secs(1)), ..healthy(n) };
        let d = evaluate(&s, &cfg(), n);
        assert_eq!(action(&d), Some(Action::Start));
        assert!(d.clear_wake);
    }

    // ---- Interval mellem forsøg: giv aldrig op, men hamr ikke løs ----

    #[test]
    fn waits_for_the_retry_interval_between_attempts() {
        let n = now();
        let s = Snapshot { listener: false, next_allowed_action: Some(n + secs(30)), ..healthy(n) };
        let d = evaluate(&s, &cfg(), n);
        assert_eq!(d.health, Health::Stopped);
        assert_eq!(d.act, None);
        assert_eq!(d.action_at, Some(n + secs(30)));
    }

    #[test]
    fn keeps_retrying_however_long_it_has_been_down() {
        let n = now();
        let s = Snapshot {
            listener: false,
            last_action_at: Some(n - secs(60)),
            last_error: Some("fejl"),
            next_allowed_action: Some(n),
            ..healthy(n)
        };
        assert_eq!(action(&evaluate(&s, &cfg(), n)), Some(Action::Start));
    }

    #[test]
    fn deadline_is_pushed_back_by_the_retry_interval() {
        let n = now();
        let s = Snapshot {
            conn: Conn::Reconnecting,
            conn_since: n - secs(10),
            next_allowed_action: Some(n + secs(300)),
            ..healthy(n)
        };
        assert_eq!(evaluate(&s, &cfg(), n).action_at, Some(n + secs(300)));
    }

    // ---- Situationer, hvor watchdog'en aldrig griber ind ----

    #[test]
    fn hands_off_when_paused_by_user() {
        let n = now();
        let s = Snapshot { listener: false, wake_at: Some(n - secs(1)), ..healthy(n) };
        let c = Config { paused: true, ..cfg() };
        let d = evaluate(&s, &c, n);
        assert_eq!(d.health, Health::Paused);
        assert_eq!(d.act, None);
        assert_eq!(d.action_at, None);
    }

    #[test]
    fn hands_off_when_auto_restart_is_disabled() {
        let n = now();
        let s = Snapshot { listener: false, ..healthy(n) };
        let c = Config { auto_restart: false, ..cfg() };
        let d = evaluate(&s, &c, n);
        assert_eq!(d.health, Health::Stopped);
        assert_eq!(d.act, None);
    }

    #[test]
    fn does_not_restart_when_registration_is_deleted() {
        // En genstart hjælper ikke – runneren skal konfigureres igen.
        let n = now();
        let s = Snapshot { reg_deleted: true, listener: false, ..healthy(n) };
        let d = evaluate(&s, &cfg(), n);
        assert_eq!(d.health, Health::NeedsReconfigure);
        assert_eq!(d.act, None);
    }

    #[test]
    fn does_not_act_when_the_processes_cannot_be_seen() {
        // Fx svarer WSL ikke. Runneren kører måske stadig, så der må ikke startes en til.
        let n = now();
        let s = Snapshot {
            procs_error: Some("wsl.exe svarede ikke inden for 30 sek."),
            listener: false,
            conn: Conn::Unknown,
            wake_at: Some(n - secs(1)),
            ..healthy(n)
        };
        let d = evaluate(&s, &cfg(), n);
        assert_eq!(d.health, Health::Error);
        assert!(d.detail.contains("wsl.exe svarede ikke"));
        assert_eq!(d.act, None);
        assert_eq!(d.action_at, None);

        // Når processerne kan ses igen, startes runneren som normalt.
        let s = Snapshot { procs_error: None, ..s };
        assert_eq!(action(&evaluate(&s, &cfg(), n)), Some(Action::Start));
    }

    #[test]
    fn paused_wins_over_a_scan_error() {
        let n = now();
        let s = Snapshot { procs_error: Some("fejl"), listener: false, ..healthy(n) };
        let d = evaluate(&s, &Config { paused: true, ..cfg() }, n);
        assert_eq!(d.health, Health::Paused);
        assert_eq!(d.act, None);
    }

    #[test]
    fn does_not_start_an_unconfigured_runner() {
        let n = now();
        let s = Snapshot { not_configured: Some(".runner mangler"), listener: false, ..healthy(n) };
        let d = evaluate(&s, &cfg(), n);
        assert_eq!(d.health, Health::NotConfigured);
        assert_eq!(d.act, None);
    }

    // ---- Hjælpefunktioner ----

    #[test]
    fn formats_durations() {
        assert_eq!(fmt_duration(secs(59)), "59 sek.");
        assert_eq!(fmt_duration(secs(60)), "1 min.");
        assert_eq!(fmt_duration(secs(3600 + 5 * 60)), "1 t. 5 min.");
        assert_eq!(fmt_duration(secs(2 * 86_400)), "2 døgn");
        assert_eq!(capitalize("ingen forbindelse"), "Ingen forbindelse");
    }
}
