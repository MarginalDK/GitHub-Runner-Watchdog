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
use crate::wsl::{self, WslDir};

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
    is_runner_dir_as(dir, WslDir::from_path(dir).is_some())
}

/// En runner i WSL er Linux-udgaven af runneren (`run.sh`, `bin/Runner.Listener`),
/// også når appen kører på Windows.
fn is_runner_dir_as(dir: &Path, wsl: bool) -> bool {
    dir.join(run_script_name(wsl)).is_file() || dir.join("bin").join(listener_exe_name(wsl)).is_file()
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

fn run_script_name(wsl: bool) -> &'static str {
    if wsl {
        "run.sh"
    } else {
        RUN_SCRIPT
    }
}

fn listener_exe_name(wsl: bool) -> &'static str {
    if cfg!(windows) && !wsl {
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
    /// Linux systemd-service installeret med `sudo ./svc.sh install`.
    Systemd { unit: String },
    /// systemd-service i en WSL-distribution, styret fra Windows med `wsl.exe -u root systemctl`.
    WslSystemd { distro: String, unit: String },
}

impl Service {
    pub fn display_name(&self) -> String {
        match self {
            Service::Launchd { label, .. } => label.clone(),
            Service::Windows { name } => name.clone(),
            Service::Systemd { unit } => unit.clone(),
            Service::WslSystemd { unit, .. } => unit.clone(),
        }
    }
}

/// `svc.sh install` / `config.cmd --runasservice` skriver en `.service`-fil i runner-mappen.
pub fn detect_service(dir: &Path) -> Option<Service> {
    let content = std::fs::read_to_string(dir.join(".service")).ok()?;
    service_from(&content, WslDir::from_path(dir))
}

/// Tolker indholdet af `.service`. For en runner i WSL er det navnet på systemd-enheden.
fn service_from(content: &str, wsl: Option<WslDir>) -> Option<Service> {
    let content = content.trim_start_matches('\u{feff}').trim();
    if content.is_empty() {
        return None;
    }
    if let Some(w) = wsl {
        Some(Service::WslSystemd { distro: w.distro, unit: content.to_string() })
    } else if cfg!(target_os = "macos") {
        let plist = PathBuf::from(content);
        if !plist.is_file() {
            return None;
        }
        let label = plist.file_stem()?.to_string_lossy().to_string();
        Some(Service::Launchd { label, plist })
    } else if cfg!(windows) {
        Some(Service::Windows { name: content.to_string() })
    } else if cfg!(target_os = "linux") {
        // svc.sh skriver enhedens navn, fx `actions.runner.org-repo.navn.service`.
        Some(Service::Systemd { unit: content.to_string() })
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
    /// Processerne kunne ikke undersøges (fx svarede WSL ikke). Så vides det ikke, om runneren kører.
    pub error: Option<String>,
}

pub struct Scanner {
    sys: Option<System>,
    /// Holder WSL-distributionen i gang, mens en runner i den overvåges.
    keepalive: Option<wsl::KeepAlive>,
}

impl Scanner {
    pub fn new() -> Self {
        Self { sys: System::new().ok(), keepalive: None }
    }

    /// Finder Runner.Listener / Runner.Worker der kører fra den givne runner-mappe.
    /// Ligger mappen i WSL, spørges WSL via `wsl.exe`.
    pub async fn scan(&mut self, dir: &Path) -> Procs {
        let Some(w) = WslDir::from_path(dir) else {
            self.keepalive = None;
            return self.scan_local(dir);
        };
        if self.keepalive.as_ref().map(|k| k.distro() != w.distro).unwrap_or(true) {
            self.keepalive = Some(wsl::KeepAlive::new(&w.distro));
        }
        if let Some(k) = self.keepalive.as_mut() {
            k.ensure();
        }
        tokio::task::spawn_blocking(move || wsl::scan(&w))
            .await
            .unwrap_or_else(|e| Err(e.to_string()))
            .unwrap_or_else(|e| Procs { error: Some(e), ..Procs::default() })
    }

    fn scan_local(&mut self, dir: &Path) -> Procs {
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
        let pre = pre.trim_start_matches("\\\\?\\").trim_end_matches('\\');
        // Kun hele mappenavne: C:\actions-runner-2 ligger ikke i C:\actions-runner.
        match p.trim_start_matches("\\\\?\\").strip_prefix(pre) {
            Some(rest) => rest.is_empty() || rest.starts_with('\\'),
            None => false,
        }
    } else {
        path.starts_with(prefix)
    }
}

// ---------------------------------------------------------------------------
// App-styret tilstand: appen kører selv run.sh / run.cmd
// ---------------------------------------------------------------------------

/// Starter runneren som underproces. Output sendes til event-loggen.
pub fn spawn_app_mode(dir: &Path, events: Arc<EventLog>) -> Result<u32, String> {
    let wsl_dir = WslDir::from_path(dir);
    let script = dir.join(run_script_name(wsl_dir.is_some()));
    if !script.is_file() {
        return Err(format!("Fandt ikke {}", script.display()));
    }
    let child = match &wsl_dir {
        // Runneren i WSL startes med wsl.exe som den bruger, der ejer mappen.
        Some(w) => wsl::spawn_run(w).map_err(|e| format!("Kunne ikke starte {}/run.sh i WSL ({}): {e}", w.dir, w.distro))?,
        None => spawn_local(dir, &script)?,
    };
    watch_child(child, events)
}

fn spawn_local(dir: &Path, script: &Path) -> Result<std::process::Child, String> {
    #[cfg(unix)]
    let mut cmd = {
        use std::os::unix::process::CommandExt;
        let mut c = Command::new("/bin/bash");
        c.arg(script);
        // Egen procesgruppe, så vi kan stoppe hele træet, og så runneren
        // ikke dør hvis appen lukkes.
        c.process_group(0);
        c
    };

    #[cfg(windows)]
    let mut cmd = {
        use std::os::windows::process::CommandExt;
        // Rust starter selv .cmd-filer via cmd.exe med korrekt quoting.
        let mut c = Command::new(script);
        c.creation_flags(CREATE_NO_WINDOW);
        c
    };

    cmd.current_dir(dir)
        .env_remove("ACTIONS_RUNNER_SVC")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    cmd.spawn().map_err(|e| format!("Kunne ikke starte {}: {e}", script.display()))
}

/// Sender runnerens output til event-loggen og logger, når processen afslutter.
fn watch_child(mut child: std::process::Child, events: Arc<EventLog>) -> Result<u32, String> {
    let pid = child.id();

    if let Some(out) = child.stdout.take() {
        let ev = events.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(out).lines().map_while(Result::ok) {
                ev.runner_output(&clean_line(&line), false);
            }
        });
    }
    if let Some(err) = child.stderr.take() {
        let ev = events.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(err).lines().map_while(Result::ok) {
                ev.runner_output(&clean_line(&line), true);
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

/// Windows-linjeskift og NUL-tegn (fra wsl.exe's egne UTF-16-beskeder) fjernes.
fn clean_line(line: &str) -> String {
    line.trim_end_matches('\r').replace('\0', "")
}

/// Stopper alle runner-processer fra mappen. Forsøger først en pæn nedlukning,
/// så runneren selv afmelder sin session hos GitHub.
pub async fn stop_app_mode(dir: &Path, scanner: &mut Scanner, child_pid: Option<u32>) -> Result<(), String> {
    if let Some(w) = WslDir::from_path(dir) {
        // Linux-processerne stoppes inde i WSL. Appens wsl.exe (child_pid) slutter selv,
        // når run.sh er stoppet, så den skal ikke dræbes bagefter (pid'en kan være genbrugt).
        let _ = child_pid;
        return tokio::task::spawn_blocking(move || wsl::stop(&w)).await.unwrap_or_else(|e| Err(e.to_string()));
    }

    let procs = scanner.scan(dir).await;

    #[cfg(unix)]
    {
        for pid in &procs.listener {
            unsafe {
                libc::kill(*pid as libc::pid_t, libc::SIGINT);
            }
        }
        for _ in 0..30 {
            tokio::time::sleep(Duration::from_millis(500)).await;
            if scanner.scan(dir).await.listener.is_empty() {
                break;
            }
        }
        let rest = scanner.scan(dir).await;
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
        let p = scanner.scan(dir).await;
        if p.listener.is_empty() && p.worker.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    Ok(())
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
        Service::Systemd { unit } => systemd_control(unit, action),
        Service::WslSystemd { distro, unit } => wsl::systemctl(distro, service_verb(action), unit),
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

/// systemd-enheder fra `svc.sh` er systemtjenester og kræver normalt root.
/// Prøv først uden adgangskode via polkit, derefter `sudo -n` (virker med en
/// NOPASSWD-regel i sudoers). Ingen af delene spørger om adgangskode.
fn service_verb(action: ServiceAction) -> &'static str {
    match action {
        ServiceAction::Start => "start",
        ServiceAction::Stop => "stop",
        ServiceAction::Restart => "restart",
    }
}

fn systemd_control(unit: &str, action: ServiceAction) -> Result<(), String> {
    let verb = service_verb(action);
    run_cmd("systemctl", &["--no-ask-password", verb, unit])
        .or_else(|_| run_cmd("sudo", &["-n", "systemctl", verb, unit]))
        .map(|_| ())
        .map_err(|e| {
            format!(
                "{e}\nLinux kræver normalt root-rettigheder for at styre runner-servicen. \
                 Vælg \"App-styret\" under Indstillinger → Styring, eller tillad kommandoen \
                 \"systemctl {verb} {unit}\" uden adgangskode i sudoers."
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Opretter en falsk runner-mappe. `runner_json` skrives som `.runner`.
    fn fake_runner(runner_json: Option<&str>) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(RUN_SCRIPT), "").unwrap();
        if let Some(json) = runner_json {
            std::fs::write(dir.path().join(".runner"), json).unwrap();
        }
        dir
    }

    const RUNNER_JSON: &str = r#"{"agentId":42,"agentName":"mac-mini","poolId":1,"gitHubUrl":"https://github.com/MinOrg","workFolder":"_work"}"#;

    #[test]
    fn recognises_runner_folders() {
        let empty = tempfile::tempdir().unwrap();
        assert!(!is_runner_dir(empty.path()));
        assert!(!is_configured(empty.path()));

        let unconfigured = fake_runner(None);
        assert!(is_runner_dir(unconfigured.path()));
        assert!(!is_configured(unconfigured.path()));

        let configured = fake_runner(Some(RUNNER_JSON));
        assert!(is_configured(configured.path()));

        // Kun bin/Runner.Listener (uden run-script) tæller også som runner-mappe.
        let bin_only = tempfile::tempdir().unwrap();
        std::fs::create_dir(bin_only.path().join("bin")).unwrap();
        std::fs::write(bin_only.path().join("bin").join(listener_exe_name(false)), "").unwrap();
        assert!(is_runner_dir(bin_only.path()));
    }

    #[test]
    fn a_runner_in_wsl_is_the_linux_runner() {
        // Linux-udgaven af runneren: run.sh og bin/Runner.Listener (uden .exe).
        let linux = tempfile::tempdir().unwrap();
        std::fs::write(linux.path().join("run.sh"), "").unwrap();
        assert!(is_runner_dir_as(linux.path(), true));
        // Windows-appen genkender ikke Linux-runneren, medmindre mappen ligger i WSL.
        assert_eq!(is_runner_dir_as(linux.path(), false), !cfg!(windows));

        let linux_bin = tempfile::tempdir().unwrap();
        std::fs::create_dir(linux_bin.path().join("bin")).unwrap();
        std::fs::write(linux_bin.path().join("bin").join("Runner.Listener"), "").unwrap();
        assert!(is_runner_dir_as(linux_bin.path(), true));

        // Windows-udgaven i WSL tæller ikke: den kan ikke køre der.
        let windows = tempfile::tempdir().unwrap();
        std::fs::write(windows.path().join("run.cmd"), "").unwrap();
        assert!(!is_runner_dir_as(windows.path(), true));
    }

    #[test]
    fn service_in_wsl_is_a_systemd_unit_in_that_distro() {
        let w = WslDir { distro: "Ubuntu".into(), dir: "/home/mig/actions-runner".into() };
        assert_eq!(
            service_from("actions.runner.MinOrg.wsl-box.service\n", Some(w.clone())),
            Some(Service::WslSystemd { distro: "Ubuntu".into(), unit: "actions.runner.MinOrg.wsl-box.service".into() })
        );
        assert_eq!(service_from("  \n", Some(w)), None);
        let svc = Service::WslSystemd { distro: "Ubuntu".into(), unit: "actions.runner.x.service".into() };
        assert_eq!(svc.display_name(), "actions.runner.x.service");
    }

    #[test]
    fn reads_runner_file_with_and_without_bom() {
        let dir = fake_runner(Some(RUNNER_JSON));
        let info = read_runner_info(dir.path()).unwrap();
        assert_eq!(info.agent_id, 42);
        assert_eq!(info.agent_name, "mac-mini");
        assert_eq!(info.github_url, "https://github.com/MinOrg");

        // Windows-runneren skriver .runner med BOM.
        let bom = format!("\u{feff}{RUNNER_JSON}");
        let dir = fake_runner(Some(&bom));
        assert_eq!(read_runner_info(dir.path()).unwrap().agent_id, 42);
    }

    #[test]
    fn missing_or_broken_runner_file_is_an_error() {
        let dir = fake_runner(None);
        assert!(read_runner_info(dir.path()).unwrap_err().contains("ikke konfigureret"));

        let dir = fake_runner(Some("{ ødelagt"));
        assert!(read_runner_info(dir.path()).unwrap_err().contains("Kunne ikke læse .runner"));
    }

    #[test]
    fn chooses_effective_mode() {
        let svc = Some(Service::Windows { name: "x".into() });
        assert_eq!(effective_mode(ControlMode::Auto, &None), EffectiveMode::App);
        assert_eq!(effective_mode(ControlMode::Auto, &svc), EffectiveMode::Service);
        assert_eq!(effective_mode(ControlMode::App, &svc), EffectiveMode::App);
        assert_eq!(effective_mode(ControlMode::Service, &svc), EffectiveMode::Service);
        // Ingen service installeret: falder tilbage til app-styret.
        assert_eq!(effective_mode(ControlMode::Service, &None), EffectiveMode::App);
    }

    #[test]
    fn no_service_file_means_no_service() {
        let dir = fake_runner(Some(RUNNER_JSON));
        assert_eq!(detect_service(dir.path()), None);
        std::fs::write(dir.path().join(".service"), "  \n").unwrap();
        assert_eq!(detect_service(dir.path()), None);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn detects_systemd_service() {
        let dir = fake_runner(Some(RUNNER_JSON));
        std::fs::write(dir.path().join(".service"), "actions.runner.MinOrg.linux-box.service\n").unwrap();
        assert_eq!(
            detect_service(dir.path()),
            Some(Service::Systemd { unit: "actions.runner.MinOrg.linux-box.service".into() })
        );
    }

    #[test]
    #[cfg(windows)]
    fn detects_windows_service() {
        let dir = fake_runner(Some(RUNNER_JSON));
        std::fs::write(dir.path().join(".service"), "\u{feff}actions.runner.MinOrg.win-box\r\n").unwrap();
        assert_eq!(
            detect_service(dir.path()),
            Some(Service::Windows { name: "actions.runner.MinOrg.win-box".into() })
        );
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn detects_launchd_service_only_if_plist_exists() {
        let dir = fake_runner(Some(RUNNER_JSON));
        let plist = dir.path().join("actions.runner.MinOrg.mac-mini.plist");
        std::fs::write(dir.path().join(".service"), plist.to_string_lossy().as_ref()).unwrap();
        // Plist-filen er slettet (servicen afinstalleret uden at rydde op).
        assert_eq!(detect_service(dir.path()), None);

        std::fs::write(&plist, "").unwrap();
        assert_eq!(
            detect_service(dir.path()),
            Some(Service::Launchd { label: "actions.runner.MinOrg.mac-mini".into(), plist })
        );
    }

    #[test]
    fn path_prefix_matching() {
        let base = std::env::temp_dir().join("actions-runner");
        assert!(path_starts_with(&base.join("bin").join("Runner.Listener"), &base));
        // En anden runner-mappe med samme præfiks i navnet må ikke matche.
        let other = std::env::temp_dir().join("actions-runner-2").join("bin");
        assert!(!path_starts_with(&other, &base));
    }

    #[test]
    #[cfg(windows)]
    fn windows_paths_match_case_insensitively_and_with_long_prefix() {
        assert!(path_starts_with(
            Path::new(r"\\?\C:\Actions-Runner\bin\Runner.Listener.exe"),
            Path::new(r"c:\actions-runner"),
        ));
        assert!(path_starts_with(Path::new("C:/actions-runner/bin/x.exe"), Path::new(r"C:\actions-runner")));
        assert!(path_starts_with(Path::new(r"C:\actions-runner\bin"), Path::new(r"C:\actions-runner\")));
        assert!(!path_starts_with(Path::new(r"C:\actions-runner-2\bin\x.exe"), Path::new(r"C:\actions-runner")));
    }
}
