//! Runnere, der ligger i WSL (Windows Subsystem for Linux), set fra Windows-versionen af appen.
//!
//! Runner-mappen vælges som en Windows-sti til WSL, fx `\\wsl.localhost\Ubuntu\home\mig\actions-runner`.
//! Filerne i mappen (`.runner`, `.service`, `_diag`) kan Windows læse direkte gennem stien.
//! Processerne kører derimod inde i WSL's Linux, hvor Windows ikke kan se dem. Dem finder,
//! starter og stopper vi med `wsl.exe`. Det meste af arbejdet gøres af et lille POSIX-script
//! ([`SCRIPT`]), som sendes til `sh` i WSL via stdin. Så skal intet citeres på kommandolinjen,
//! og det samme script kan testes direkte på Linux.

use std::io::{Read, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use crate::runner::Procs;

const WSL_EXE: &str = "wsl.exe";
const SCAN_TIMEOUT: Duration = Duration::from_secs(30);
const STOP_TIMEOUT: Duration = Duration::from_secs(60);
const OWNER_TIMEOUT: Duration = Duration::from_secs(30);
const SYSTEMCTL_TIMEOUT: Duration = Duration::from_secs(120);

/// En runner-mappe inde i en WSL-distribution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WslDir {
    /// Distributionens navn, fx `Ubuntu` eller `Ubuntu-24.04`.
    pub distro: String,
    /// Mappens sti inde i Linux, fx `/home/mig/actions-runner`.
    pub dir: String,
}

impl WslDir {
    /// WSL-mappen, hvis stien peger ind i WSL. Kun på Windows: andre steder findes WSL-stier ikke.
    pub fn from_path(path: &Path) -> Option<Self> {
        if cfg!(windows) {
            parse_path(&path.to_string_lossy())
        } else {
            None
        }
    }
}

/// Fortolker `\\wsl.localhost\<distro>\<sti>` og `\\wsl$\<distro>\<sti>` (også med `/`
/// og med præfikset `\\?\UNC\`).
pub fn parse_path(s: &str) -> Option<WslDir> {
    let s = s.trim().replace('/', "\\");
    let rest = if s.len() >= 8 && s[..8].eq_ignore_ascii_case(r"\\?\UNC\") {
        &s[8..]
    } else {
        s.strip_prefix(r"\\")?
    };
    let mut parts = rest.split('\\').filter(|p| !p.is_empty());
    let host = parts.next()?;
    if !host.eq_ignore_ascii_case("wsl.localhost") && !host.eq_ignore_ascii_case("wsl$") {
        return None;
    }
    let distro = parts.next()?.to_string();
    let path: Vec<&str> = parts.collect();
    Some(WslDir { distro, dir: format!("/{}", path.join("/")) })
}

// ---------------------------------------------------------------------------
// Scriptet der kører inde i WSL
// ---------------------------------------------------------------------------

/// Kaldes med `set -- <handling> <runner-mappe>` foran (se [`script`]).
///
/// - `scan`: skriver `listener <pid>` / `worker <pid>` for hver `Runner.Listener` /
///   `Runner.Worker`, hvis program ligger i runner-mappen. Programmet findes via
///   `/proc/<pid>/exe`, så andre runner-mapper ikke forveksles, og en runner, der har
///   opdateret sig selv (gammel `bin`-mappe slettet), stadig genkendes.
/// - `stop`: lukker runneren pænt: dræber først `run.sh`/`run-helper.sh` fra mappen, så
///   de ikke starter den igen, sender så SIGINT til `Runner.Listener` (runneren afmelder
///   sin session hos GitHub), og dræber efter 15 sek. det, der stadig kører.
/// - `owner`: skriver navnet på den bruger, der ejer mappen.
pub const SCRIPT: &str = r#"
act=$1
dir=$2
[ "$dir" = / ] || dir=${dir%/}
root=$(readlink -f "$dir" 2>/dev/null)
[ -n "$root" ] || root=$dir
nl='
'

under() {
  case $1 in
    "$dir"/*|"$root"/*) return 0 ;;
  esac
  return 1
}

scan() {
  ls -l /proc/[0-9]*/exe 2>/dev/null | while IFS= read -r line; do
    case $line in *" -> "*) ;; *) continue ;; esac
    link=${line%% -> *}
    link=${link##* }
    target=${line#* -> }
    target=${target% (deleted)}
    case ${target##*/} in
      Runner.Listener) kind=listener ;;
      Runner.Worker) kind=worker ;;
      *) continue ;;
    esac
    under "$target" || continue
    pid=${link#/proc/}
    echo "$kind ${pid%/exe}"
  done
}

pids() {
  scan | while read -r kind pid; do
    if [ -z "$1" ] || [ "$kind" = "$1" ]; then echo "$pid"; fi
  done
}

wrappers() {
  for f in /proc/[0-9]*/cmdline; do
    pid=${f#/proc/}
    pid=${pid%/cmdline}
    [ "$pid" = "$$" ] && continue
    cmd=$(tr '\0' '\n' 2>/dev/null < "$f") || continue
    case "$nl$cmd$nl" in
      *"$nl$dir/run.sh$nl"*|*"$nl$dir/run-helper.sh$nl"*|*"$nl$root/run.sh$nl"*|*"$nl$root/run-helper.sh$nl"*)
        echo "$pid" ;;
    esac
  done
}

stop() {
  w=$(wrappers)
  [ -n "$w" ] && kill -KILL $w 2>/dev/null
  l=$(pids listener)
  [ -n "$l" ] && kill -INT $l 2>/dev/null
  i=0
  while [ $i -lt 30 ] && [ -n "$(pids listener)" ]; do sleep 0.5; i=$((i+1)); done
  rest=$(pids)
  [ -n "$rest" ] && kill -KILL $rest 2>/dev/null
  i=0
  while [ $i -lt 10 ] && [ -n "$(pids)" ]; do sleep 0.5; i=$((i+1)); done
  [ -z "$(pids)" ]
}

case $act in
  scan) scan ;;
  stop) stop ;;
  owner) stat -c %U "$dir" ;;
  *) echo "Ukendt handling: $act" >&2; exit 2 ;;
esac
"#;

/// Citerer en værdi til `sh` med enkelt-anførselstegn.
fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// Det komplette script for en handling på en runner-mappe.
pub fn script(action: &str, dir: &str) -> String {
    format!("set -- {} {}\n{SCRIPT}", sh_quote(action), sh_quote(dir))
}

pub fn parse_scan(out: &str) -> Procs {
    let mut procs = Procs::default();
    for line in out.lines() {
        let mut it = line.split_whitespace();
        let (Some(kind), Some(pid)) = (it.next(), it.next().and_then(|p| p.parse::<u32>().ok())) else {
            continue;
        };
        match kind {
            "listener" => procs.listener.push(pid),
            "worker" => procs.worker.push(pid),
            _ => {}
        }
    }
    procs
}

/// Et brugernavn, som `wsl.exe -u` kan bruge (og ikke root: runneren må ikke køre som root).
fn valid_owner(s: &str) -> Option<String> {
    let s = s.trim();
    let ok = !s.is_empty()
        && s != "root"
        && s != "UNKNOWN"
        && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '$'));
    ok.then(|| s.to_string())
}

// ---------------------------------------------------------------------------
// wsl.exe
// ---------------------------------------------------------------------------

fn command(program: &str) -> Command {
    let mut c = Command::new(program);
    // wsl.exe skriver ellers sine egne beskeder i UTF-16.
    c.env("WSL_UTF8", "1");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        c.creation_flags(CREATE_NO_WINDOW);
    }
    c
}

/// Argumenter til `wsl.exe` for en distribution, evt. som en bestemt bruger.
fn base_args(distro: &str, user: Option<&str>) -> Vec<String> {
    let mut a = vec!["-d".to_string(), distro.to_string()];
    if let Some(u) = user {
        a.push("-u".into());
        a.push(u.into());
    }
    a
}

/// Kører scriptet som root (kræver ingen adgangskode med `wsl.exe -u root`), så alle
/// processer kan ses og stoppes, også hvis runneren kører som en anden bruger.
fn script_args(distro: &str) -> Vec<String> {
    let mut a = base_args(distro, Some("root"));
    a.extend(["-e", "sh", "-s"].map(String::from));
    a
}

/// Argumenter, der starter `run.sh` i WSL. Uden `-u` bruges distributionens standardbruger.
pub fn run_args(w: &WslDir, owner: Option<&str>) -> Vec<String> {
    let mut a = base_args(&w.distro, owner);
    let script = format!("{}/run.sh", w.dir.trim_end_matches('/'));
    a.extend(["--cd".to_string(), w.dir.clone(), "-e".into(), "bash".into(), script]);
    a
}

fn systemctl_args(distro: &str, verb: &str, unit: &str) -> Vec<String> {
    let mut a = base_args(distro, Some("root"));
    a.extend(["-e", "systemctl", "--no-ask-password", verb, unit].map(String::from));
    a
}

/// `wsl.exe` skriver sine egne fejlbeskeder i UTF-16, selv når programmerne i Linux skriver UTF-8.
pub fn decode(bytes: &[u8]) -> String {
    let utf16 = bytes.len() >= 2 && bytes.len().is_multiple_of(2) && bytes[1] == 0 && bytes[0] != 0;
    let s = if utf16 {
        let units: Vec<u16> = bytes.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).collect();
        String::from_utf16_lossy(&units)
    } else {
        String::from_utf8_lossy(bytes).into_owned()
    };
    s.trim_start_matches('\u{feff}').replace('\0', "").replace("\r\n", "\n").trim().to_string()
}

/// Kører et program, sender `input` på stdin og venter højst `timeout`.
/// Returnerer stdout, eller en fejl med programmets besked.
pub fn run_with_stdin(program: &str, args: &[String], input: &str, timeout: Duration) -> Result<String, String> {
    let mut child = command(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound && program == WSL_EXE {
                "WSL er ikke installeret (wsl.exe blev ikke fundet)".to_string()
            } else {
                format!("{program}: {e}")
            }
        })?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(input.as_bytes());
        // stdin lukkes her, så sh får slut-på-fil.
    }
    let read_all = |pipe: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut p) = pipe {
                let _ = p.read_to_end(&mut buf);
            }
            buf
        })
    };
    let out = read_all(child.stdout.take().map(|p| Box::new(p) as Box<dyn Read + Send>));
    let err = read_all(child.stderr.take().map(|p| Box::new(p) as Box<dyn Read + Send>));

    let status = wait_timeout(&mut child, timeout);
    let stdout = decode(&out.join().unwrap_or_default());
    let stderr = decode(&err.join().unwrap_or_default());
    match status {
        None => Err(format!("{program} svarede ikke inden for {} sek.", timeout.as_secs())),
        Some(s) if s.success() => Ok(stdout),
        Some(s) => {
            let msg = if stderr.is_empty() { stdout } else { stderr };
            let code = s.code().map(|c| c.to_string()).unwrap_or_else(|| "signal".into());
            Err(if msg.is_empty() { format!("{program} afsluttede med kode {code}") } else { msg })
        }
    }
}

fn wait_timeout(child: &mut Child, timeout: Duration) -> Option<std::process::ExitStatus> {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

/// Finder runnerens processer inde i WSL.
pub fn scan(w: &WslDir) -> Result<Procs, String> {
    run_with_stdin(WSL_EXE, &script_args(&w.distro), &script("scan", &w.dir), SCAN_TIMEOUT).map(|o| parse_scan(&o))
}

/// Stopper runneren inde i WSL (pænt først, se [`SCRIPT`]).
pub fn stop(w: &WslDir) -> Result<(), String> {
    run_with_stdin(WSL_EXE, &script_args(&w.distro), &script("stop", &w.dir), STOP_TIMEOUT)
        .map(|_| ())
        .map_err(|e| format!("Runneren i WSL kunne ikke stoppes: {e}"))
}

/// Brugeren, der ejer runner-mappen. Runneren startes som den bruger.
pub fn owner(w: &WslDir) -> Option<String> {
    run_with_stdin(WSL_EXE, &script_args(&w.distro), &script("owner", &w.dir), OWNER_TIMEOUT)
        .ok()
        .and_then(|o| valid_owner(&o))
}

/// Starter `run.sh` i WSL som underproces af appen. Output kan læses fra stdout/stderr.
pub fn spawn_run(w: &WslDir) -> std::io::Result<Child> {
    let owner = owner(w);
    command(WSL_EXE)
        .args(run_args(w, owner.as_deref()))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
}

/// systemd-service i WSL (installeret med `sudo ./svc.sh install`). Køres som root via
/// `wsl.exe -u root`, så der kræves ingen adgangskode.
pub fn systemctl(distro: &str, verb: &str, unit: &str) -> Result<(), String> {
    run_with_stdin(WSL_EXE, &systemctl_args(distro, verb, unit), "", SYSTEMCTL_TIMEOUT)
        .map(|_| ())
        .map_err(|e| {
            let hint = if e.contains("System has not been booted with systemd") || e.contains("Failed to connect to bus") {
                "systemd er ikke slået til i WSL. Tilføj [boot] systemd=true i /etc/wsl.conf og kør \
                 \"wsl --shutdown\", eller vælg \"App-styret\" under Indstillinger → Styring."
            } else {
                "Vælg evt. \"App-styret\" under Indstillinger → Styring."
            };
            format!("systemctl {verb} {unit} i WSL ({distro}): {e}\n{hint}")
        })
}

// ---------------------------------------------------------------------------
// Hold WSL i gang
// ---------------------------------------------------------------------------

/// WSL lukker en distribution ned kort efter, at ingen Windows-programmer bruger den,
/// selv om en systemd-service kører i den. Vi holder derfor en `cat` kørende i WSL med
/// stdin fra appen. Lukker appen, lukker stdin, `cat` slutter, og WSL må lukke ned igen.
pub struct KeepAlive {
    distro: String,
    child: Option<Child>,
    last_spawn: Option<Instant>,
}

impl KeepAlive {
    pub fn new(distro: &str) -> Self {
        Self { distro: distro.to_string(), child: None, last_spawn: None }
    }

    pub fn distro(&self) -> &str {
        &self.distro
    }

    /// Startes igen, hvis den er stoppet (fx efter `wsl --shutdown`), dog højst hvert minut.
    pub fn ensure(&mut self) {
        if let Some(c) = self.child.as_mut() {
            if matches!(c.try_wait(), Ok(None)) {
                return;
            }
            self.child = None;
        }
        if self.last_spawn.map(|t| t.elapsed() < Duration::from_secs(60)).unwrap_or(false) {
            return;
        }
        self.last_spawn = Some(Instant::now());
        let mut args = base_args(&self.distro, None);
        args.extend(["-e", "cat"].map(String::from));
        self.child = command(WSL_EXE)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .ok();
    }
}

impl Drop for KeepAlive {
    fn drop(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wsl(distro: &str, dir: &str) -> Option<WslDir> {
        Some(WslDir { distro: distro.into(), dir: dir.into() })
    }

    // ---- Stier ----

    #[test]
    fn parses_wsl_paths() {
        assert_eq!(parse_path(r"\\wsl.localhost\Ubuntu\home\mig\actions-runner"), wsl("Ubuntu", "/home/mig/actions-runner"));
        assert_eq!(parse_path(r"\\wsl$\Ubuntu-24.04\opt\actions-runner"), wsl("Ubuntu-24.04", "/opt/actions-runner"));
        // Store/små bogstaver i værtsnavnet, skråstreg i enden, / i stedet for \.
        assert_eq!(parse_path(r"\\WSL.LOCALHOST\Ubuntu\home\mig\actions-runner\"), wsl("Ubuntu", "/home/mig/actions-runner"));
        assert_eq!(parse_path("//wsl.localhost/Ubuntu/home/mig/actions-runner"), wsl("Ubuntu", "/home/mig/actions-runner"));
        // Lang sti fra fx canonicalize.
        assert_eq!(parse_path(r"\\?\UNC\wsl.localhost\Ubuntu\home\mig\actions-runner"), wsl("Ubuntu", "/home/mig/actions-runner"));
        // Mellemrum og specialtegn bevares.
        assert_eq!(parse_path(r"\\wsl$\Ubuntu\home\mig\min runner's"), wsl("Ubuntu", "/home/mig/min runner's"));
        // Kun distributionen: roden.
        assert_eq!(parse_path(r"\\wsl.localhost\Ubuntu"), wsl("Ubuntu", "/"));
    }

    #[test]
    fn other_paths_are_not_wsl() {
        assert_eq!(parse_path(r"C:\actions-runner"), None);
        assert_eq!(parse_path(r"\\server\share\actions-runner"), None);
        assert_eq!(parse_path(r"\\?\C:\actions-runner"), None);
        assert_eq!(parse_path("/home/mig/actions-runner"), None);
        assert_eq!(parse_path(r"\\wsl.localhost"), None);
        assert_eq!(parse_path(r"\\wsl.localhostx\Ubuntu\home"), None);
    }

    #[test]
    #[cfg(not(windows))]
    fn wsl_paths_only_count_on_windows() {
        assert_eq!(WslDir::from_path(Path::new(r"\\wsl.localhost\Ubuntu\home\mig\actions-runner")), None);
    }

    #[test]
    #[cfg(windows)]
    fn wsl_paths_count_on_windows() {
        assert_eq!(
            WslDir::from_path(Path::new(r"\\wsl.localhost\Ubuntu\home\mig\actions-runner")),
            wsl("Ubuntu", "/home/mig/actions-runner")
        );
    }

    // ---- Kommandolinjer til wsl.exe ----

    #[test]
    fn builds_wsl_command_lines() {
        let w = WslDir { distro: "Ubuntu".into(), dir: "/home/mig/actions-runner".into() };
        assert_eq!(
            run_args(&w, Some("mig")),
            ["-d", "Ubuntu", "-u", "mig", "--cd", "/home/mig/actions-runner", "-e", "bash", "/home/mig/actions-runner/run.sh"]
        );
        assert_eq!(run_args(&w, None)[..2], ["-d", "Ubuntu"]);
        assert!(!run_args(&w, None).contains(&"-u".to_string()));
        assert_eq!(script_args("Ubuntu"), ["-d", "Ubuntu", "-u", "root", "-e", "sh", "-s"]);
        assert_eq!(
            systemctl_args("Ubuntu", "restart", "actions.runner.org.navn.service"),
            ["-d", "Ubuntu", "-u", "root", "-e", "systemctl", "--no-ask-password", "restart", "actions.runner.org.navn.service"]
        );
    }

    #[test]
    fn script_quotes_the_folder() {
        let s = script("scan", "/home/mig/min runner's");
        assert!(s.starts_with("set -- 'scan' '/home/mig/min runner'\\''s'\n"));
    }

    #[test]
    fn owner_must_be_a_plain_non_root_user() {
        assert_eq!(valid_owner("mig\n"), Some("mig".into()));
        assert_eq!(valid_owner("runner-user"), Some("runner-user".into()));
        assert_eq!(valid_owner("root"), None);
        assert_eq!(valid_owner("UNKNOWN"), None);
        assert_eq!(valid_owner(""), None);
        assert_eq!(valid_owner("a b"), None);
    }

    // ---- Output ----

    #[test]
    fn parses_scan_output() {
        let p = parse_scan("listener 120\nworker 245\n\nnoget andet\nlistener x\nlistener 130\n");
        assert_eq!(p.listener, [120, 130]);
        assert_eq!(p.worker, [245]);
        assert!(parse_scan("").listener.is_empty());
    }

    #[test]
    fn decodes_utf8_and_utf16_output() {
        assert_eq!(decode("Listening for Jobs\n".as_bytes()), "Listening for Jobs");
        assert_eq!(decode("blåbær".as_bytes()), "blåbær");
        let utf16: Vec<u8> = "There is no distribution with the supplied name.\r\n"
            .encode_utf16()
            .flat_map(|u| u.to_le_bytes())
            .collect();
        assert_eq!(decode(&utf16), "There is no distribution with the supplied name.");
        assert_eq!(decode(b""), "");
    }

    // ---- Selve scriptet ----

    #[test]
    #[cfg(unix)]
    fn script_is_valid_posix_sh() {
        // Ubuntu's sh er dash. Findes den, tjekkes syntaksen også med den.
        for shell in ["sh", "dash", "bash"] {
            let ok = Command::new(shell).arg("-n").stdin(Stdio::piped()).spawn().and_then(|mut c| {
                c.stdin.take().unwrap().write_all(script("scan", "/x").as_bytes())?;
                c.wait()
            });
            if let Ok(status) = ok {
                assert!(status.success(), "{shell} kan ikke læse scriptet");
            }
        }
    }

    #[test]
    #[cfg(unix)]
    fn run_with_stdin_reports_output_errors_and_timeouts() {
        let sh = |input: &str, secs: u64| run_with_stdin("sh", &["-s".to_string()], input, Duration::from_secs(secs));
        assert_eq!(sh("echo hej", 10).unwrap(), "hej");
        assert_eq!(sh("echo øv >&2; exit 3", 10).unwrap_err(), "øv");
        assert_eq!(sh("exit 4", 10).unwrap_err(), "sh afsluttede med kode 4");
        let start = Instant::now();
        assert!(sh("exec sleep 30", 1).unwrap_err().contains("svarede ikke"));
        assert!(start.elapsed() < Duration::from_secs(10));
        assert_eq!(sh("echo x", 10).map_err(|_| ()), Ok("x".into()));
        assert!(run_with_stdin("findes-ikke-123", &[], "", Duration::from_secs(5)).is_err());
    }

    /// Kører scriptet på Linux præcis som i WSL, bare med `sh -s` i stedet for `wsl.exe … sh -s`.
    #[cfg(target_os = "linux")]
    mod linux {
        use super::super::*;
        use std::path::PathBuf;

        fn run(action: &str, dir: &Path) -> Result<String, String> {
            run_with_stdin("sh", &["-s".to_string()], &script(action, &dir.to_string_lossy()), Duration::from_secs(60))
        }

        /// Et lille program, der venter, til det får et signal. Det bygges med cc i stedet for
        /// at kopiere `sleep`: på nyere Ubuntu er `sleep` en del af ét fælles program (uutils),
        /// som afslutter med det samme, når det ikke hedder `sleep`.
        fn waiter() -> PathBuf {
            static WAITER: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
            WAITER
                .get_or_init(|| {
                    let dir = std::env::temp_dir().join(format!("runner-watchdog-test-{}", std::process::id()));
                    std::fs::create_dir_all(&dir).unwrap();
                    let src = dir.join("waiter.c");
                    std::fs::write(&src, "#include <unistd.h>\nint main(void) { for (;;) pause(); }\n").unwrap();
                    let exe = dir.join("waiter");
                    let ok = Command::new("cc").arg("-o").arg(&exe).arg(&src).status().map(|s| s.success());
                    assert!(matches!(ok, Ok(true)), "kunne ikke bygge testprogrammet med cc (build-essential mangler?)");
                    exe
                })
                .clone()
        }

        /// En falsk runner-mappe med `bin/Runner.Listener` og `bin/Runner.Worker`.
        fn fake_runner(parent: &Path, name: &str) -> PathBuf {
            let dir = parent.join(name);
            std::fs::create_dir_all(dir.join("bin")).unwrap();
            for exe in ["Runner.Listener", "Runner.Worker"] {
                std::fs::copy(waiter(), dir.join("bin").join(exe)).unwrap();
            }
            dir
        }

        struct Proc(std::process::Child);
        impl Proc {
            fn start(exe: PathBuf) -> Self {
                let mut p = Proc(Command::new(&exe).spawn().unwrap());
                std::thread::sleep(Duration::from_millis(100));
                assert!(p.alive(), "{} afsluttede med det samme", exe.display());
                p
            }
            fn pid(&self) -> u32 {
                self.0.id()
            }
            fn alive(&mut self) -> bool {
                matches!(self.0.try_wait(), Ok(None))
            }
        }
        impl Drop for Proc {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }

        fn wait_until(mut f: impl FnMut() -> bool) -> bool {
            for _ in 0..100 {
                if f() {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            false
        }

        #[test]
        fn scan_finds_only_processes_from_the_runner_folder() {
            let tmp = tempfile::tempdir().unwrap();
            let dir = fake_runner(tmp.path(), "actions-runner");
            // Samme præfiks i navnet: må ikke forveksles.
            let other = fake_runner(tmp.path(), "actions-runner-2");
            let listener = Proc::start(dir.join("bin/Runner.Listener"));
            let worker = Proc::start(dir.join("bin/Runner.Worker"));
            let foreign = Proc::start(other.join("bin/Runner.Listener"));
            std::thread::sleep(Duration::from_millis(200));

            let p = parse_scan(&run("scan", &dir).unwrap());
            assert_eq!(p.listener, [listener.pid()]);
            assert_eq!(p.worker, [worker.pid()]);

            // Skråstreg i enden af stien gør ingen forskel.
            let p = parse_scan(&run("scan", &PathBuf::from(format!("{}/", dir.display()))).unwrap());
            assert_eq!(p.listener, [listener.pid()]);

            let p = parse_scan(&run("scan", &other).unwrap());
            assert_eq!(p.listener, [foreign.pid()]);
            assert!(p.worker.is_empty());
        }

        #[test]
        fn scan_follows_a_symlinked_folder_and_an_updated_runner() {
            let tmp = tempfile::tempdir().unwrap();
            let dir = fake_runner(tmp.path(), "real-runner");
            let link = tmp.path().join("actions-runner");
            std::os::unix::fs::symlink(&dir, &link).unwrap();
            let listener = Proc::start(dir.join("bin/Runner.Listener"));
            std::thread::sleep(Duration::from_millis(200));
            // Runneren har opdateret sig selv: den gamle fil er væk, men processen kører.
            std::fs::remove_file(dir.join("bin/Runner.Listener")).unwrap();

            let p = parse_scan(&run("scan", &link).unwrap());
            assert_eq!(p.listener, [listener.pid()]);
        }

        #[test]
        fn scan_with_nothing_running_is_empty() {
            let tmp = tempfile::tempdir().unwrap();
            let dir = fake_runner(tmp.path(), "actions-runner");
            let p = parse_scan(&run("scan", &dir).unwrap());
            assert!(p.listener.is_empty() && p.worker.is_empty());
        }

        #[test]
        fn stop_stops_the_runner_and_its_scripts_but_nothing_else() {
            let tmp = tempfile::tempdir().unwrap();
            let dir = fake_runner(tmp.path(), "actions-runner");
            let other = fake_runner(tmp.path(), "actions-runner-2");
            // run.sh som appen starter den: bash <mappe>/run.sh
            std::fs::write(dir.join("run.sh"), "sleep 300\n").unwrap();
            let mut run_sh = Proc(Command::new("bash").arg(dir.join("run.sh")).spawn().unwrap());
            let mut listener = Proc::start(dir.join("bin/Runner.Listener"));
            let mut worker = Proc::start(dir.join("bin/Runner.Worker"));
            let mut foreign = Proc::start(other.join("bin/Runner.Listener"));
            // En helt anden proces, der bare står i runner-mappen, må ikke røres.
            let mut bystander = Proc(Command::new("sleep").arg("300").current_dir(&dir).spawn().unwrap());
            std::thread::sleep(Duration::from_millis(200));

            run("stop", &dir).unwrap();

            assert!(wait_until(|| !listener.alive()), "Runner.Listener kører stadig");
            assert!(wait_until(|| !worker.alive()), "Runner.Worker kører stadig");
            assert!(wait_until(|| !run_sh.alive()), "run.sh kører stadig");
            assert!(foreign.alive(), "en anden runner blev stoppet");
            assert!(bystander.alive(), "en fremmed proces i mappen blev stoppet");
            let p = parse_scan(&run("scan", &dir).unwrap());
            assert!(p.listener.is_empty() && p.worker.is_empty());
        }

        #[test]
        fn stop_with_nothing_running_succeeds() {
            let tmp = tempfile::tempdir().unwrap();
            let dir = fake_runner(tmp.path(), "actions-runner");
            assert!(run("stop", &dir).is_ok());
        }

        #[test]
        fn owner_is_the_user_owning_the_folder() {
            let tmp = tempfile::tempdir().unwrap();
            let me = run_with_stdin("id", &["-un".to_string()], "", Duration::from_secs(10)).unwrap();
            assert_eq!(run("owner", tmp.path()).unwrap(), me);
        }

        #[test]
        fn unknown_action_fails() {
            let tmp = tempfile::tempdir().unwrap();
            assert!(run("noget", tmp.path()).unwrap_err().contains("Ukendt handling"));
        }
    }
}
