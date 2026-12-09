//! Hændelseslog: vises i vinduet og skrives til en fil i appens log-mappe.

use serde::Serialize;
use std::collections::VecDeque;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;

const MAX_EVENTS: usize = 300;
const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Info,
    Warn,
    Error,
    /// Output fra selve runneren.
    Runner,
}

#[derive(Debug, Clone, Serialize)]
pub struct Event {
    pub id: u64,
    /// Unix-tid i millisekunder.
    pub ts: i64,
    pub level: Level,
    pub text: String,
}

struct Inner {
    events: VecDeque<Event>,
    next_id: u64,
}

pub struct EventLog {
    inner: Mutex<Inner>,
    file: PathBuf,
}

impl EventLog {
    pub fn new(file: PathBuf) -> Self {
        if let Some(parent) = file.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        Self {
            inner: Mutex::new(Inner { events: VecDeque::new(), next_id: 1 }),
            file,
        }
    }

    pub fn file_path(&self) -> &PathBuf {
        &self.file
    }

    pub fn push_at(&self, level: Level, text: impl Into<String>, ts: i64) {
        let text = text.into();
        let mut inner = self.inner.lock().unwrap();

        // Runneren skriver det samme både til stdout/stderr og til sin _diag-log.
        // Undgå at vise linjen to gange.
        if level == Level::Runner || level == Level::Error {
            let duplicate = inner.events.iter().rev().take(40).any(|e| {
                (e.level == Level::Runner || e.level == Level::Error)
                    && e.text == text
                    && (ts - e.ts).abs() < 30_000
            });
            if duplicate {
                return;
            }
        }

        let id = inner.next_id;
        inner.next_id += 1;
        inner.events.push_back(Event { id, ts, level, text: text.clone() });
        while inner.events.len() > MAX_EVENTS {
            inner.events.pop_front();
        }
        drop(inner);
        self.write_file(level, &text, ts);
    }

    pub fn push(&self, level: Level, text: impl Into<String>) {
        self.push_at(level, text, now_ms());
    }

    pub fn info(&self, text: impl Into<String>) {
        self.push(Level::Info, text);
    }
    pub fn warn(&self, text: impl Into<String>) {
        self.push(Level::Warn, text);
    }
    pub fn error(&self, text: impl Into<String>) {
        self.push(Level::Error, text);
    }

    /// Linjer fra run.sh/run.cmd's stdout/stderr (app-styret tilstand).
    pub fn runner_output(&self, line: &str, is_stderr: bool) {
        let text = strip_runner_timestamp(line.trim());
        if text.is_empty() || is_noise(text) {
            return;
        }
        self.push(if is_stderr { Level::Error } else { Level::Runner }, text);
    }

    pub fn snapshot(&self, max: usize) -> Vec<Event> {
        let inner = self.inner.lock().unwrap();
        let skip = inner.events.len().saturating_sub(max);
        inner.events.iter().skip(skip).cloned().collect()
    }

    fn write_file(&self, level: Level, text: &str, ts: i64) {
        if let Ok(meta) = std::fs::metadata(&self.file) {
            if meta.len() > MAX_FILE_BYTES {
                let _ = std::fs::rename(&self.file, self.file.with_extension("old.log"));
            }
        }
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&self.file) {
            let when = chrono::DateTime::from_timestamp_millis(ts)
                .map(|d| d.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M:%S").to_string())
                .unwrap_or_default();
            let _ = writeln!(f, "{when} [{level:?}] {text}");
        }
    }
}

pub fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// Runneren skriver "2026-11-14 07:22:31Z: Listening for Jobs" – fjern tidsstemplet.
pub fn strip_runner_timestamp(text: &str) -> &str {
    let b = text.as_bytes();
    if b.len() > 22
        && b[4] == b'-'
        && b[7] == b'-'
        && b[10] == b' '
        && b[13] == b':'
        && b[19] == b'Z'
        && b[20] == b':'
    {
        text[21..].trim_start()
    } else {
        text
    }
}

/// ASCII-banneret og skillelinjer fra runnerens opstart.
pub fn is_noise(text: &str) -> bool {
    text.starts_with('|') || text.chars().all(|c| c == '-' || c == ' ')
}
