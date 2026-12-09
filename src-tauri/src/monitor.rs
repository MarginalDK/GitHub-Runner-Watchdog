//! Watchdog'en: samler status fra runnerens log, processer og (valgfrit) GitHub's API,
//! og genstarter runneren når den er nede eller har mistet forbindelsen.

use serde::Serialize;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};
use tauri::{AppHandle, Emitter};
use tauri_plugin_notification::NotificationExt;
use tokio::sync::mpsc;

use crate::config::Config;
use crate::diag::{classify, DiagLine, DiagTail, Signal};
use crate::events::{now_ms, Event, EventLog, Level};
use crate::github::{self, ApiResult};
use crate::runner::{self, EffectiveMode, RunnerInfo, Scanner, Service, ServiceAction};
use crate::tray::Tray;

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cmd {
    Start,
    Stop,
    Restart,
    ConfigChanged,
    TokenChanged,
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
            _ => {}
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
                let action = if cmd == Cmd::Start { Action::Start } else { Action::Restart };
                self.perform(&cfg, action, &dir, mode, &service, "manuelt", true).await;
            }
            _ => {}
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
            _ => runner::stop_app_mode(dir, &mut self.scanner, self.child_pid.take()).await,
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
            _ => {
                let running = !self.scanner.scan(dir).listener.is_empty();
                if action == Action::Restart || running {
                    if action == Action::Start {
                        // Kører allerede – intet at gøre.
                        Ok(())
                    } else {
                        runner::stop_app_mode(dir, &mut self.scanner, self.child_pid.take()).await;
                        runner::spawn_app_mode(dir, self.shared.events.clone()).map(|pid| {
                            self.child_pid = Some(pid);
                        })
                    }
                } else {
                    runner::spawn_app_mode(dir, self.shared.events.clone()).map(|pid| {
                        self.child_pid = Some(pid);
                    })
                }
            }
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
        let procs = self.scanner.scan(&dir);
        let listener = !procs.listener.is_empty();
        if !listener {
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
        let grace = Duration::from_secs(cfg.reconnect_grace_secs);
        let start_timeout = Duration::from_secs(cfg.start_timeout_secs);
        let api_grace = Duration::from_secs(cfg.api_offline_grace_secs);
        let api_offline_for = self.api_offline_since.map(|t| now.saturating_duration_since(t));

        // ---- Afled tilstand ----
        let recently_acted = self.last_action_at.map(|t| now.saturating_duration_since(t) < Duration::from_secs(45)).unwrap_or(false);
        let (health, title, detail): (Health, String, String) = if let Err(e) = &info {
            (Health::NotConfigured, "Ikke konfigureret".into(), e.clone())
        } else if cfg.paused {
            (
                Health::Paused,
                "Stoppet".into(),
                "Du har stoppet runneren. Tryk Start for at starte den og genoptage overvågningen.".into(),
            )
        } else if self.reg_deleted_at.is_some() {
            (
                Health::NeedsReconfigure,
                "Skal konfigureres igen".into(),
                "GitHub har slettet runner-registreringen. Kør config igen i runner-mappen (se vejledningen nedenfor) og tryk Start.".into(),
            )
        } else if !listener {
            if recently_acted {
                (Health::Starting, "Starter…".into(), "Venter på at runner-processen starter.".into())
            } else if let Some(err) = &self.last_error {
                (Health::Error, "Kunne ikke starte".into(), err.clone())
            } else {
                (Health::Stopped, "Kører ikke".into(), "Runner-processen kører ikke.".into())
            }
        } else if busy {
            (
                Health::Busy,
                "Kører job".into(),
                self.job.clone().unwrap_or_else(|| "Runneren udfører et job.".into()),
            )
        } else if updating {
            (Health::Starting, "Opdaterer…".into(), "Runneren opdaterer sig selv og genstarter om lidt.".into())
        } else {
            match self.conn {
                Conn::Reconnecting => (
                    Health::Reconnecting,
                    "Forbindelsen er mistet".into(),
                    format!(
                        "Runneren har forsøgt at genoprette forbindelsen til GitHub i {}.",
                        fmt_duration(now.saturating_duration_since(self.conn_since))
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

        // ---- Watchdog: skal vi gribe ind? ----
        let mut planned: Option<(Action, String)> = None;
        let mut action_at: Option<Instant> = None;
        if cfg.auto_restart && !cfg.paused && info.is_ok() && !updating {
            match health {
                Health::Stopped | Health::Error => {
                    planned = Some((Action::Start, "runneren kørte ikke".into()));
                }
                Health::Starting if listener => {
                    let deadline = self.health_since + start_timeout;
                    action_at = Some(deadline);
                    if now >= deadline {
                        planned = Some((
                            Action::Restart,
                            format!("runneren meldte sig ikke klar inden for {}", fmt_duration(start_timeout)),
                        ));
                    }
                }
                Health::Reconnecting => {
                    let deadline = self.conn_since + grace;
                    action_at = Some(deadline);
                    if now >= deadline {
                        planned = Some((
                            Action::Restart,
                            format!(
                                "ingen forbindelse til GitHub i {}",
                                fmt_duration(now.saturating_duration_since(self.conn_since))
                            ),
                        ));
                    }
                }
                Health::Offline => {
                    planned = Some((Action::Restart, "GitHub meldte runneren offline".into()));
                }
                _ => {}
            }

            if let Some(wake_at) = self.wake_at {
                if busy {
                    self.wake_at = None;
                } else if now >= wake_at {
                    self.wake_at = None;
                    if planned.is_none() && listener {
                        planned = Some((Action::Restart, "computeren er vågnet fra dvale".into()));
                    }
                } else if planned.is_none() {
                    action_at = Some(wake_at);
                }
            }
        }

        if let Some(allowed) = self.next_allowed_action {
            if action_at.map(|a| a < allowed).unwrap_or(planned.is_some()) {
                action_at = Some(allowed);
            }
        }

        let mut status_override: Option<(String, String)> = None;
        if let Some((action, reason)) = planned {
            let allowed = self.next_allowed_action.map(|t| now >= t).unwrap_or(true);
            if allowed {
                self.perform(&cfg, action, &dir, mode, &service, &reason, false).await;
                self.failures += 1;
                // Fast interval: watchdog'en giver aldrig op, uanset hvor længe forbindelsen har været væk.
                let retry = Duration::from_secs(cfg.retry_interval_secs);
                self.next_allowed_action = Some(Instant::now() + retry);
                let verb = if action == Action::Start { "Starter…" } else { "Genstarter…" };
                status_override = Some((verb.into(), capitalize(&reason)));
                action_at = None;
            }
        }

        // ---- Byg status ----
        let (title, detail) = status_override.unwrap_or((title, detail));
        let info = info.ok();
        let mode_label = match (mode, &service) {
            (EffectiveMode::Service, Some(Service::Launchd { label, .. })) => format!("Service (launchd: {label})"),
            (EffectiveMode::Service, Some(Service::Windows { name })) => format!("Windows-service ({name})"),
            _ => {
                if service.is_some() {
                    "App-styret (service ignoreres)".into()
                } else {
                    "App-styret (run-script)".into()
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
        self.events().info(format!("Overvåger runneren i {}", dir.display()));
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
