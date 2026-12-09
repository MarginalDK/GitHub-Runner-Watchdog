//! Alt der har med selve runner-mappen at gøre: konfiguration, processer og start/stop.

use serde::Deserialize;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;
use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};

use crate::config::ControlMode;
use crate::events::EventLog;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[cfg(windows)]
const RUN_SCRIPT: &str = "run.cmd";
#[cfg(not(windows))]
const RUN_SCRIPT: &str = "run.sh";

#[derive(Debug, Clone)]
pub struct RunnerInfo {
    pub agent_id: u64,
    pub agent_name: String,
    pub github_url: String,
}

#[derive(Deserialize)]
struct RawRunnerFile {
    #[serde(rename = "agentId")]
    agent_id: u64,
    #[serde(rename = "agentName")]
    agent_name: String,
    #[serde(rename = "gitHubUrl")]
    github_url: String,
}

/// Mappen indeholder en runner (uanset om den er konfigureret).
pub fn is_runner_dir(dir: &Path) -> bool {
    dir.join(RUN_SCRIPT).is_file() || dir.join("bin").join(listener_exe_name()).is_file()
}

/// Mappen indeholder en konfigureret runner (`.runner` findes).
pub fn is_configured(dir: &Path) -> bool {
    is_runner_dir(dir) && dir.join(".runner").is_file()
}

pub fn read_runner_info(dir: &Path) -> Result<RunnerInfo, String> {
    let raw = std::fs::read_to_string(dir.join(".runner"))
        .map_err(|_| "Runneren er ikke konfigureret (.runner mangler)".to_string())?;
    let raw = raw.trim_start_matches('\u{feff}');
    let parsed: RawRunnerFile =
        serde_json::from_str(raw).map_err(|e| format!("Kunne ikke læse .runner: {e}"))?;
    Ok(RunnerInfo {
        agent_id: parsed.agent_id,
        agent_name: parsed.agent_name,
        github_url: parsed.github_url,
    })
}

pub fn runner_file_mtime(dir: &Path) -> Option<std::time::SystemTime> {
    std::fs::metadata(dir.join(".runner")).and_then(|m| m.modified()).ok()
}

fn listener_exe_name() -> &'static str {
    if cfg!(windows) {
        "Runner.Listener.exe"
    } else {
        "Runner.Listener"
    }
}

// ---------------------------------------------------------------------------
// Service-detektion
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Service {
    /// macOS LaunchAgent installeret med `./svc.sh install`.
    Launchd { label: String, plist: PathBuf },
    /// Windows-service installeret med `config.cmd --runasservice`.
    Windows { name: String },
}

impl Service {
    pub fn display_name(&self) -> String {
        match self {
            Service::Launchd { label, .. } => label.clone(),
            Service::Windows { name } => name.clone(),
        }
    }
}

/// `svc.sh install` / `config.cmd --runasservice` skriver en `.service`-fil i runner-mappen.
pub fn detect_service(dir: &Path) -> Option<Service> {
    let content = std::fs::read_to_string(dir.join(".service")).ok()?;
    let content = content.trim_start_matches('\u{feff}').trim();
    if content.is_empty() {
        return None;
    }
    if cfg!(target_os = "macos") {
        let plist = PathBuf::from(content);
        if !plist.is_file() {
            return None;
        }
        let label = plist.file_stem()?.to_string_lossy().to_string();
        Some(Service::Launchd { label, plist })
    } else if cfg!(windows) {
        Some(Service::Windows { name: content.to_string() })
    } else {
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EffectiveMode {
    App,
    Service,
}

pub fn effective_mode(mode: ControlMode, service: &Option<Service>) -> EffectiveMode {
    match (mode, service) {
        (ControlMode::App, _) => EffectiveMode::App,
        (ControlMode::Service, Some(_)) => EffectiveMode::Service,
        (ControlMode::Service, None) => EffectiveMode::App,
        (ControlMode::Auto, Some(_)) => EffectiveMode::Service,
        (ControlMode::Auto, None) => EffectiveMode::App,
    }
}

// ---------------------------------------------------------------------------
// Proces-scanning
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Clone)]
pub struct Procs {
    pub listener: Vec<u32>,
    pub worker: Vec<u32>,
}

pub struct Scanner {
    sys: Option<System>,
}

impl Scanner {
    pub fn new() -> Self {
        Self { sys: System::new().ok() }
    }

    /// Finder Runner.Listener / Runner.Worker der kører fra den givne runner-mappe.
    pub fn scan(&mut self, dir: &Path) -> Procs {
        let mut out = Procs::default();
        let Some(sys) = self.sys.as_mut() else {
            return out;
        };
        sys.refresh_processes_specifics(
            ProcessesToUpdate::All,
            true,
            ProcessRefreshKind::nothing().with_exe(UpdateKind::OnlyIfNotSet),
        );
        let root = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
        for (pid, proc_) in sys.processes() {
            let name = proc_.name().to_string_lossy().to_lowercase();
            let is_listener = name.starts_with("runner.listener");
            let is_worker = name.starts_with("runner.worker");
            if !is_listener && !is_worker {
                continue;
            }
            // Processer fra en anden runner-mappe ignoreres. Kan stien ikke læses
            // (fx en Windows-service der kører som en anden bruger), accepteres den.
            let belongs = match proc_.exe() {
                Some(exe) => path_starts_with(exe, &root) || path_starts_with(exe, dir),
                None => true,
            };
            if !belongs {
                continue;
            }
            if is_listener {
                out.listener.push(pid.as_u32());
            } else {
                out.worker.push(pid.as_u32());
            }
        }
        out
    }
}

fn path_starts_with(path: &Path, prefix: &Path) -> bool {
    if cfg!(windows) {
        let p = path.to_string_lossy().to_lowercase().replace('/', "\\");
        let pre = prefix.to_string_lossy().to_lowercase().replace('/', "\\");
        let pre = pre.trim_start_matches("\\\\?\\");
        p.trim_start_matches("\\\\?\\").starts_with(pre)
    } else {
        path.starts_with(prefix)
    }
}

// ---------------------------------------------------------------------------
// App-styret tilstand: appen kører selv run.sh / run.cmd
// ---------------------------------------------------------------------------

/// Starter runneren som underproces. Output sendes til event-loggen.
pub fn spawn_app_mode(dir: &Path, events: Arc<EventLog>) -> Result<u32, String> {
    let script = dir.join(RUN_SCRIPT);
    if !script.is_file() {
        return Err(format!("Fandt ikke {}", script.display()));
    }

    #[cfg(unix)]
    let mut cmd = {
        use std::os::unix::process::CommandExt;
        let mut c = Command::new("/bin/bash");
        c.arg(&script);
        // Egen procesgruppe, så vi kan stoppe hele træet, og så runneren
        // ikke dør hvis appen lukkes.
        c.process_group(0);
        c
    };

    #[cfg(windows)]
    let mut cmd = {
        use std::os::windows::process::CommandExt;
        // Rust starter selv .cmd-filer via cmd.exe med korrekt quoting.
        let mut c = Command::new(&script);
        c.creation_flags(CREATE_NO_WINDOW);
        c
    };

    cmd.current_dir(dir)
        .env_remove("ACTIONS_RUNNER_SVC")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Kunne ikke starte {}: {e}", script.display()))?;
    let pid = child.id();

    if let Some(out) = child.stdout.take() {
        let ev = events.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(out).lines().map_while(Result::ok) {
                ev.runner_output(&line, false);
            }
        });
    }
    if let Some(err) = child.stderr.take() {
        let ev = events.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(err).lines().map_while(Result::ok) {
                ev.runner_output(&line, true);
            }
        });
    }
    std::thread::spawn(move || {
        if let Ok(status) = child.wait() {
            let code = status.code().map(|c| c.to_string()).unwrap_or_else(|| "signal".into());
            events.info(format!("Runner-processen (pid {pid}) afsluttede med kode {code}"));
        }
    });
    Ok(pid)
}

/// Stopper alle runner-processer fra mappen. Forsøger først en pæn nedlukning,
/// så runneren selv afmelder sin session hos GitHub.
pub async fn stop_app_mode(dir: &Path, scanner: &mut Scanner, child_pid: Option<u32>) {
    let procs = scanner.scan(dir);

    #[cfg(unix)]
    {
        for pid in &procs.listener {
            unsafe {
                libc::kill(*pid as libc::pid_t, libc::SIGINT);
            }
        }
        for _ in 0..30 {
            tokio::time::sleep(Duration::from_millis(500)).await;
            if scanner.scan(dir).listener.is_empty() {
                break;
            }
        }
        let rest = scanner.scan(dir);
        for pid in rest.listener.iter().chain(rest.worker.iter()) {
            unsafe {
                libc::kill(*pid as libc::pid_t, libc::SIGKILL);
            }
        }
        if let Some(pgid) = child_pid {
            unsafe {
                libc::kill(-(pgid as libc::pid_t), libc::SIGKILL);
            }
        }
    }

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let mut pids: Vec<u32> = procs.listener.iter().chain(procs.worker.iter()).copied().collect();
        if let Some(p) = child_pid {
            pids.push(p);
        }
        for pid in pids {
            let _ = Command::new("taskkill")
                .args(["/PID", &pid.to_string(), "/T", "/F"])
                .creation_flags(CREATE_NO_WINDOW)
                .output();
        }
    }

    // Giv OS'et et øjeblik til at rydde op.
    for _ in 0..10 {
        let p = scanner.scan(dir);
        if p.listener.is_empty() && p.worker.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

// ---------------------------------------------------------------------------
// Service-tilstand
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceAction {
    Start,
    Stop,
    Restart,
}

pub fn service_control(service: &Service, action: ServiceAction) -> Result<(), String> {
    match service {
        Service::Launchd { label, plist } => launchd_control(label, plist, action),
        Service::Windows { name } => windows_service_control(name, action),
    }
}

fn run_cmd(program: &str, args: &[&str]) -> Result<String, String> {
    let mut cmd = Command::new(program);
    cmd.args(args).stdin(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let out = cmd.output().map_err(|e| format!("{program}: {e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
    if out.status.success() {
        Ok(stdout)
    } else {
        let msg = if stderr.is_empty() { stdout } else { stderr };
        Err(format!("{program} {}: {msg}", args.join(" ")))
    }
}

#[cfg(unix)]
fn uid() -> u32 {
    unsafe { libc::getuid() }
}
#[cfg(not(unix))]
fn uid() -> u32 {
    0
}

fn launchd_control(label: &str, plist: &Path, action: ServiceAction) -> Result<(), String> {
    let domain = format!("gui/{}", uid());
    let target = format!("{domain}/{label}");
    let loaded = run_cmd("launchctl", &["print", &target]).is_ok();
    let plist_str = plist.to_string_lossy().to_string();

    let ensure_loaded = || -> Result<(), String> {
        if loaded {
            return Ok(());
        }
        run_cmd("launchctl", &["bootstrap", &domain, &plist_str])
            .or_else(|_| run_cmd("launchctl", &["load", "-w", &plist_str]))
            .map(|_| ())
    };

    match action {
        ServiceAction::Stop => {
            if loaded {
                // runsvc.sh oversætter SIGTERM til SIGINT, så runneren lukker pænt.
                run_cmd("launchctl", &["kill", "SIGTERM", &target]).map(|_| ())
            } else {
                Ok(())
            }
        }
        ServiceAction::Start => {
            ensure_loaded()?;
            run_cmd("launchctl", &["kickstart", &target]).map(|_| ())
        }
        ServiceAction::Restart => {
            ensure_loaded()?;
            run_cmd("launchctl", &["kickstart", "-k", &target]).map(|_| ())
        }
    }
}

fn windows_service_control(name: &str, action: ServiceAction) -> Result<(), String> {
    let safe = name.replace('\'', "''");
    let script = match action {
        ServiceAction::Start => format!("Start-Service -Name '{safe}' -ErrorAction Stop"),
        ServiceAction::Stop => format!("Stop-Service -Name '{safe}' -Force -ErrorAction Stop"),
        ServiceAction::Restart => format!("Restart-Service -Name '{safe}' -Force -ErrorAction Stop"),
    };
    run_cmd(
        "powershell.exe",
        &["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command", &script],
    )
    .map(|_| ())
    .map_err(|e| {
        format!(
            "{e}\nWindows kræver normalt administrator-rettigheder for at styre runner-servicen. \
             Vælg \"App-styret\" under Indstillinger → Styring, eller kør appen som administrator."
        )
    })
}
