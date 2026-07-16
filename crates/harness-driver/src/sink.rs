//! Stream destinations for harness events and tracing records.
//!
//! Each destination has two effects on the in-memory capture:
//!
//! - [`LogDestination::Capture`] keeps the stream in memory and writes nothing.
//! - [`LogDestination::Discard`] drops the stream entirely (the deque is not appended to;
//!   `driver.events()` / `driver.tracing_logs()` return `[]`).
//! - [`LogDestination::Stdout`] / [`Stderr`] / [`File`] keep the in-memory copy and additionally
//!   write a one-line summary to the chosen sink.
//!
//! Env-var precedence is documented at the builder level; see
//! [`crate::driver::DriverBuilder`]. The two env vars are
//! `HARNESS_DRIVER_EVENTS` and `HARNESS_DRIVER_LOG`.

use std::collections::HashMap;
use std::fs::File;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::OnceLock;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum LogDestination {
    #[default]
    Capture,
    Stdout,
    Stderr,
    File(PathBuf),
    Discard,
}

impl LogDestination {
    pub fn from_env(key: &str) -> Option<Self> {
        let raw = std::env::var(key).ok()?;
        let value = raw.trim();
        if value.is_empty() {
            return None;
        }
        let lowered = value.to_ascii_lowercase();
        match lowered.as_str() {
            "capture" => Some(LogDestination::Capture),
            "stdout" => Some(LogDestination::Stdout),
            "stderr" => Some(LogDestination::Stderr),
            "none" | "discard" | "off" => Some(LogDestination::Discard),
            other => {
                if let Some(path) = other.strip_prefix("file:") {
                    Some(LogDestination::File(PathBuf::from(path)))
                } else {
                    tracing::warn!(key, value, "unknown LogDestination env value; ignoring");
                    None
                }
            }
        }
    }

    pub fn is_capture(&self) -> bool {
        matches!(self, LogDestination::Capture)
    }

    pub fn write_line(&self, line: &str) {
        match self {
            LogDestination::Capture | LogDestination::Discard => {}
            LogDestination::Stdout => {
                let buf = stdout_buffer();
                let mut g = buf.lock().unwrap();
                let _ = g.write_all(line.as_bytes());
                let _ = g.write_all(b"\n");
                let _ = g.flush();
            }
            LogDestination::Stderr => {
                let buf = stderr_buffer();
                let mut g = buf.lock().unwrap();
                let _ = g.write_all(line.as_bytes());
                let _ = g.write_all(b"\n");
                let _ = g.flush();
            }
            LogDestination::File(path) => {
                write_file_line(path, line);
            }
        }
    }
}

fn stdout_buffer() -> &'static Mutex<std::io::Stdout> {
    static CELL: OnceLock<Mutex<std::io::Stdout>> = OnceLock::new();
    CELL.get_or_init(|| Mutex::new(std::io::stdout()))
}

fn stderr_buffer() -> &'static Mutex<std::io::Stderr> {
    static CELL: OnceLock<Mutex<std::io::Stderr>> = OnceLock::new();
    CELL.get_or_init(|| Mutex::new(std::io::stderr()))
}

fn file_registry() -> &'static Mutex<HashMap<PathBuf, Mutex<Option<File>>>> {
    static CELL: OnceLock<Mutex<HashMap<PathBuf, Mutex<Option<File>>>>> = OnceLock::new();
    CELL.get_or_init(|| Mutex::new(HashMap::new()))
}

fn write_file_line(path: &PathBuf, line: &str) {
    let mut registry: MutexGuard<'_, HashMap<PathBuf, Mutex<Option<File>>>> =
        file_registry().lock().unwrap();
    let entry = registry.entry(path.clone()).or_insert_with(|| Mutex::new(None));
    let g = entry.get_mut().unwrap();
    if g.is_none() {
        match OpenOptions::new().create(true).append(true).open(path) {
            Ok(f) => *g = Some(f),
            Err(e) => {
                tracing::warn!(path = %path.display(), error = %e, "failed to open log file");
                return;
            }
        }
    }
    if let Some(f) = g.as_mut() {
        let _ = f.write_all(line.as_bytes());
        let _ = f.write_all(b"\n");
        let _ = f.flush();
    }
}
