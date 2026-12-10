//! Læser runnerens egen log (`_diag/Runner_*.log`). Den skrives både når runneren kører
//! som service og når den startes manuelt, så den er en fælles kilde til status.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use crate::events::{is_noise, strip_runner_timestamp};

/// Ved første indlæsning læses slutningen af filen. Den skal være stor nok til at finde
/// seneste "Listening for Jobs", selv om runneren har kørt i dagevis (ellers ville en
/// sund runner blive genstartet, fordi dens tilstand var ukendt).
const INITIAL_TAIL_BYTES: u64 = 64 * 1024 * 1024;
const MAX_READ_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct DiagLine {
    /// Unix-tid i ms fra logfilen.
    pub ts: Option<i64>,
    pub is_error: bool,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Signal {
    /// "Listening for Jobs", "Runner reconnected", "Connected to GitHub".
    Online,
    /// "Runner connect error: ... Retrying until reconnected."
    Reconnecting,
    JobStarted(String),
    JobFinished,
    /// Registreringen er slettet på GitHub – kræver ny `config`.
    RegistrationDeleted,
    /// "non-retryable error" – runneren afslutter.
    Fatal,
    /// Runneren opdaterer sig selv og genstarter om lidt.
    Updating,
    None,
}

pub fn classify(text: &str) -> Signal {
    let t = text.to_lowercase();
    if t.contains("registration has been deleted")
        || t.contains("please re-configure")
        || t.contains("runner registration has been deleted")
    {
        Signal::RegistrationDeleted
    } else if t.contains("non-retryable") {
        Signal::Fatal
    } else if t.contains("runner connect error") || t.contains("retrying until reconnected") {
        Signal::Reconnecting
    } else if t.contains("listening for jobs")
        || t.contains("runner reconnected")
        || t.contains("connected to github")
    {
        Signal::Online
    } else if let Some(idx) = t.find("running job:") {
        Signal::JobStarted(text[idx + "running job:".len()..].trim().to_string())
    } else if t.contains("completed with result") {
        Signal::JobFinished
    } else if t.contains("runner update")
        || t.contains("exit shortly for update")
        || (t.contains("downloading") && t.contains("runner"))
    {
        Signal::Updating
    } else {
        Signal::None
    }
}

pub struct DiagTail {
    current: Option<PathBuf>,
    offset: u64,
    carry: String,
    first_read: bool,
    skip_partial_line: bool,
}

impl DiagTail {
    pub fn new() -> Self {
        Self { current: None, offset: 0, carry: String::new(), first_read: true, skip_partial_line: false }
    }

    /// Returnerer nye linjer siden sidste kald.
    pub fn poll(&mut self, runner_dir: &Path) -> Vec<DiagLine> {
        let Some(newest) = newest_runner_log(&runner_dir.join("_diag")) else {
            return Vec::new();
        };
        let len = std::fs::metadata(&newest).map(|m| m.len()).unwrap_or(0);

        if self.current.as_ref() != Some(&newest) {
            // Ny logfil = ny Runner.Listener-proces. Læs den fra starten,
            // undtagen første gang appen starter (så læses kun slutningen).
            self.offset = if self.first_read { len.saturating_sub(INITIAL_TAIL_BYTES) } else { 0 };
            self.skip_partial_line = self.offset > 0;
            self.carry.clear();
            self.current = Some(newest.clone());
        }
        self.first_read = false;

        if len < self.offset {
            self.offset = 0;
            self.carry.clear();
        }
        if len == self.offset {
            return Vec::new();
        }

        let Ok(mut file) = File::open(&newest) else {
            return Vec::new();
        };
        if file.seek(SeekFrom::Start(self.offset)).is_err() {
            return Vec::new();
        }
        let mut buf = Vec::new();
        let read = file.take(MAX_READ_BYTES).read_to_end(&mut buf).unwrap_or(0);
        self.offset += read as u64;

        let mut text = std::mem::take(&mut self.carry);
        text.push_str(&String::from_utf8_lossy(&buf));

        let mut lines: Vec<&str> = text.split('\n').collect();
        // Sidste stykke er en ufærdig linje – gem den til næste gang.
        let last = lines.pop().unwrap_or("").to_string();
        if self.skip_partial_line && !lines.is_empty() {
            lines.remove(0);
            self.skip_partial_line = false;
        }
        let out = lines.into_iter().filter_map(parse_line).collect();
        self.carry = last;
        out
    }
}

fn newest_runner_log(diag: &Path) -> Option<PathBuf> {
    std::fs::read_dir(diag)
        .ok()?
        .flatten()
        .filter(|e| {
            let n = e.file_name().to_string_lossy().to_string();
            n.starts_with("Runner_") && n.ends_with(".log")
        })
        .filter_map(|e| {
            let modified = e.metadata().and_then(|m| m.modified()).ok()?;
            Some((modified, e.file_name(), e.path()))
        })
        .max_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)))
        .map(|(_, _, p)| p)
}

/// Kun linjer runneren skriver til konsollen er interessante:
/// `[2026-11-14 07:22:31Z INFO Terminal] WRITE LINE: ...` / `WRITE ERROR: ...`
fn parse_line(line: &str) -> Option<DiagLine> {
    let line = line.trim_end_matches('\r');
    let (start, is_error) = if let Some(i) = line.find("WRITE LINE: ") {
        (i + "WRITE LINE: ".len(), false)
    } else if let Some(i) = line.find("WRITE ERROR: ") {
        (i + "WRITE ERROR: ".len(), true)
    } else {
        return None;
    };
    let text = strip_runner_timestamp(line[start..].trim());
    if text.is_empty() || is_noise(text) {
        return None;
    }
    let ts = line
        .strip_prefix('[')
        .and_then(|s| s.get(..20))
        .and_then(|s| chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%SZ").ok())
        .map(|n| n.and_utc().timestamp_millis());
    Some(DiagLine { ts, is_error, text: text.to_string() })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_write_lines() {
        let l = parse_line("[2026-11-14 07:22:31Z ERR  Terminal] WRITE ERROR: 2026-11-14 07:22:31Z: Runner connect error: The HTTP request timed out after 00:01:40.. Retrying until reconnected.").unwrap();
        assert!(l.is_error);
        assert!(l.ts.is_some());
        assert_eq!(classify(&l.text), Signal::Reconnecting);
        assert!(l.text.starts_with("Runner connect error"));

        let l = parse_line("[2026-11-14 03:36:07Z INFO Terminal] WRITE LINE: 2026-11-14 03:36:07Z: Listening for Jobs").unwrap();
        assert_eq!(classify(&l.text), Signal::Online);

        assert!(parse_line("[2026-11-14 03:36:07Z INFO Terminal] WRITE LINE: ").is_none());
        assert!(parse_line("[2026-11-14 03:36:07Z INFO Other] something").is_none());
    }

    #[test]
    fn classifies_signals() {
        assert_eq!(
            classify("Failed to create a session. The runner registration has been deleted from the server, please re-configure."),
            Signal::RegistrationDeleted
        );
        assert_eq!(classify("An error occurred: Get next message failed with non-retryable error."), Signal::Fatal);
        assert_eq!(classify("Running job: build (macos)"), Signal::JobStarted("build (macos)".into()));
        assert_eq!(classify("Job build completed with result: Succeeded"), Signal::JobFinished);
        assert_eq!(classify("Runner reconnected."), Signal::Online);
    }

    // ---- DiagTail: læser kun nye linjer fra den nyeste logfil ----

    fn wl(text: &str) -> String {
        format!("[2026-11-14 07:22:31Z INFO Terminal] WRITE LINE: 2026-11-14 07:22:31Z: {text}\n")
    }

    fn texts(lines: Vec<DiagLine>) -> Vec<String> {
        lines.into_iter().map(|l| l.text).collect()
    }

    fn append(path: &Path, text: &str) {
        use std::io::Write;
        std::fs::OpenOptions::new().append(true).open(path).unwrap().write_all(text.as_bytes()).unwrap();
    }

    fn runner_with_diag() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let diag = dir.path().join("_diag");
        std::fs::create_dir(&diag).unwrap();
        (dir, diag)
    }

    #[test]
    fn tail_without_diag_folder_returns_nothing() {
        let dir = tempfile::tempdir().unwrap();
        assert!(DiagTail::new().poll(dir.path()).is_empty());
    }

    #[test]
    fn tail_reads_existing_lines_then_only_new_ones() {
        let (dir, diag) = runner_with_diag();
        let log = diag.join("Runner_20261114-072200-utc.log");
        std::fs::write(&log, wl("Connected to GitHub") + "[2026-11-14 07:22:31Z INFO Other] støj\n" + &wl("Listening for Jobs")).unwrap();
        // Andre logfiler (fx Worker_) ignoreres.
        std::fs::write(diag.join("Worker_20261114-072300-utc.log"), wl("Running job: forkert fil")).unwrap();

        let mut tail = DiagTail::new();
        assert_eq!(texts(tail.poll(dir.path())), ["Connected to GitHub", "Listening for Jobs"]);
        assert!(tail.poll(dir.path()).is_empty(), "intet nyt = ingen linjer");

        append(&log, &wl("Running job: build"));
        assert_eq!(texts(tail.poll(dir.path())), ["Running job: build"]);
    }

    #[test]
    fn tail_waits_for_a_line_to_be_finished() {
        let (dir, diag) = runner_with_diag();
        let log = diag.join("Runner_20261114-072200-utc.log");
        std::fs::write(&log, "").unwrap();
        let mut tail = DiagTail::new();
        assert!(tail.poll(dir.path()).is_empty());

        let line = wl("Listening for Jobs");
        let (first, rest) = line.split_at(30);
        append(&log, first);
        assert!(tail.poll(dir.path()).is_empty(), "halv linje må ikke tolkes endnu");
        append(&log, rest);
        assert_eq!(texts(tail.poll(dir.path())), ["Listening for Jobs"]);
    }

    #[test]
    fn tail_follows_a_new_log_file_from_its_start() {
        let (dir, diag) = runner_with_diag();
        std::fs::write(diag.join("Runner_20261114-072200-utc.log"), wl("Listening for Jobs")).unwrap();
        let mut tail = DiagTail::new();
        assert_eq!(tail.poll(dir.path()).len(), 1);

        // Runneren er genstartet og skriver i en ny fil.
        std::fs::write(diag.join("Runner_20261114-080000-utc.log"), wl("Connected to GitHub") + &wl("Listening for Jobs")).unwrap();
        assert_eq!(texts(tail.poll(dir.path())), ["Connected to GitHub", "Listening for Jobs"]);
    }

    #[test]
    fn tail_rereads_a_truncated_file() {
        let (dir, diag) = runner_with_diag();
        let log = diag.join("Runner_20261114-072200-utc.log");
        std::fs::write(&log, wl("Connected to GitHub") + &wl("Listening for Jobs")).unwrap();
        let mut tail = DiagTail::new();
        assert_eq!(tail.poll(dir.path()).len(), 2);

        std::fs::write(&log, wl("Runner reconnected.")).unwrap();
        assert_eq!(texts(tail.poll(dir.path())), ["Runner reconnected."]);
    }

    #[test]
    fn classifies_update_and_ignores_unknown_lines() {
        assert_eq!(classify("Runner update in progress, do not shutdown runner."), Signal::Updating);
        assert_eq!(classify("Runner will exit shortly for update, should be back online within 10 seconds."), Signal::Updating);
        assert_eq!(classify("Current runner version: '2.330.0'"), Signal::None);
        // "Running job:" bevarer jobnavnets store bogstaver.
        assert_eq!(classify("2026-11-14 Running job: Build MacOS"), Signal::JobStarted("Build MacOS".into()));
    }
}
