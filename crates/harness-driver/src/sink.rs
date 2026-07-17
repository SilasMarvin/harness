//! Stream destinations for harness events and tracing records.
//!
//! Each destination has two effects on the in-memory capture:
//!
//! - [`LogDestination::Capture`] keeps the stream in memory and writes nothing.
//! - [`LogDestination::Discard`] drops the stream entirely (the deque is not appended to;
//!   `session.events()` / `session.tracing_logs()` return `[]`).
//! - [`LogDestination::Stdout`] / [`Stderr`] / [`File`] keep the in-memory copy and additionally
//!   write a one-line summary to the chosen sink.
//!
//! Env-var precedence is documented at the builder level; see
//! [`crate::session::DriverSessionBuilder`]. The two env vars are
//! `HARNESS_DRIVER_EVENTS` and `HARNESS_DRIVER_LOG`. Env lookup is
//! opt-in: callers must pass
//! [`EnvironmentSource::Enabled`](crate::session::EnvironmentSource::Enabled)
//! for the builder to consult either variable. The default is
//! `Disabled` (env vars are ignored).
//!
//! # Parsing rules
//!
//! [`LogDestination::from_env`] parses env values case-insensitively
//! for the scheme but preserves the raw bytes for `file:` paths so a
//! caller can name a path with mixed case without losing it. The
//! function returns:
//!
//! - `Ok(None)` when the variable is unset or empty (no value to
//!   apply).
//! - `Ok(Some(dest))` for a valid value.
//! - `Err(ConfigError::InvalidValue { key, value })` for a value
//!   that is set but unrecognised. Callers must NOT silently fall
//!   back to a default — they must surface the typed error.

use std::collections::HashMap;
use std::fs::File;
use std::fs::OpenOptions;
use std::io;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;

use parking_lot::Mutex as PlMutex;

use crate::session::ConfigError;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum LogDestination {
    #[default]
    Capture,
    Stdout,
    Stderr,
    File(PathBuf),
    Discard,
}

/// A single sink failure recorded by the session. The session collects
/// every `io::Error` returned by [`LogDestination::write_line`] so the
/// caller can inspect them after the fact. The legacy
/// `tracing::warn!` path is preserved for backwards compatibility, but
/// the session no longer relies on it as the only sink for failures.
#[derive(Debug)]
pub struct SinkError {
    /// Where the failure happened (e.g. `Stdout`, `Stderr`, the
    /// resolved file path).
    pub destination: LogDestination,
    /// The underlying io error. Cloning a `SinkError` rebuilds a
    /// fresh `io::Error` from the original's `Display` text and
    /// `ErrorKind`, because `std::io::Error` is not `Clone`.
    pub error: io::Error,
}

impl Clone for SinkError {
    fn clone(&self) -> Self {
        // Rebuild via Display + ErrorKind so the cloned value still
        // surfaces the original cause. The `RawOsError` payload is
        // intentionally dropped; the textual form is the contract.
        Self {
            destination: self.destination.clone(),
            error: io::Error::new(self.error.kind(), self.error.to_string()),
        }
    }
}

impl std::fmt::Display for SinkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "sink write failed for {:?}: {}", self.destination, self.error)
    }
}

impl std::error::Error for SinkError {}

const FILE_SCHEME: &str = "file:";

impl LogDestination {
    /// Resolve a `LogDestination` from an environment variable.
    ///
    /// Returns `Ok(None)` when the variable is unset or empty.
    /// Returns `Ok(Some(dest))` for a recognised value. Returns
    /// `Err(ConfigError::InvalidValue)` for a value that is set but
    /// unrecognised — callers must surface the typed error rather
    /// than silently fall back to a default.
    ///
    /// The scheme is parsed case-insensitively
    /// (`file:`, `FILE:`, `File:` all work). The path component of a
    /// `file:` value is preserved byte-for-byte from the env value
    /// (after trim) so case-sensitive paths round-trip exactly.
    pub fn from_env(key: &str) -> Result<Option<Self>, ConfigError> {
        let raw = match std::env::var(key) {
            Ok(s) => s,
            Err(_) => return Ok(None),
        };
        Self::resolve(key, &raw)
    }

    /// Parse a `LogDestination` from a raw env-style value. Used by
    /// [`Self::from_env`] and by tests that want to drive the parser
    /// without touching process state. The same tri-state semantics
    /// apply: `Ok(None)` when `raw` is empty, `Ok(Some(dest))` for a
    /// recognised value, `Err(ConfigError::InvalidValue)` otherwise.
    pub fn resolve(key: &str, raw: &str) -> Result<Option<Self>, ConfigError> {
        let value = raw.trim();
        if value.is_empty() {
            return Ok(None);
        }
        let lowered = value.to_ascii_lowercase();
        if let Some(rest) = lowered.strip_prefix(FILE_SCHEME) {
            // Slice the original `value` (not the lowered copy) at the
            // length of the matched prefix so the path keeps its
            // original case. The lowered copy is only used to detect
            // the scheme; the path bytes are preserved verbatim from
            // the trimmed input.
            let path = &value[FILE_SCHEME.len()..];
            debug_assert_eq!(rest.len(), path.len());
            return Ok(Some(LogDestination::File(PathBuf::from(path))));
        }
        match lowered.as_str() {
            "capture" => Ok(Some(LogDestination::Capture)),
            "stdout" => Ok(Some(LogDestination::Stdout)),
            "stderr" => Ok(Some(LogDestination::Stderr)),
            "none" | "discard" | "off" => Ok(Some(LogDestination::Discard)),
            _ => Err(ConfigError::InvalidValue { key: key.to_string(), value: raw.to_string() }),
        }
    }

    pub fn is_capture(&self) -> bool {
        matches!(self, LogDestination::Capture)
    }

    /// Write `line` (followed by a newline) to the underlying sink.
    ///
    /// Returns `Ok(())` when the write succeeded (or when the
    /// destination does not require a write — `Capture` and
    /// `Discard`). Returns `Err(io::Error)` when the write failed;
    /// the caller is responsible for surfacing the failure
    /// structurally (the session appends it to its
    /// [`crate::session::DriverSession::sink_errors`] buffer and
    /// logs a `tracing::warn!` for backwards compatibility).
    pub fn write_line(&self, line: &str) -> io::Result<()> {
        match self {
            LogDestination::Capture | LogDestination::Discard => Ok(()),
            LogDestination::Stdout => {
                let buf = stdout_buffer();
                let mut g = buf.lock().unwrap();
                g.write_all(line.as_bytes())?;
                g.write_all(b"\n")?;
                g.flush()
            }
            LogDestination::Stderr => {
                let buf = stderr_buffer();
                let mut g = buf.lock().unwrap();
                g.write_all(line.as_bytes())?;
                g.write_all(b"\n")?;
                g.flush()
            }
            LogDestination::File(path) => write_file_line(path, line),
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

fn file_registry() -> &'static PlMutex<HashMap<PathBuf, PlMutex<Option<File>>>> {
    static CELL: OnceLock<PlMutex<HashMap<PathBuf, PlMutex<Option<File>>>>> = OnceLock::new();
    CELL.get_or_init(|| PlMutex::new(HashMap::new()))
}

fn write_file_line(path: &PathBuf, line: &str) -> io::Result<()> {
    let mut registry = file_registry().lock();
    let entry = registry.entry(path.clone()).or_insert_with(|| PlMutex::new(None));
    let mut g = entry.lock();
    if g.is_none() {
        let f = OpenOptions::new().create(true).append(true).open(path)?;
        *g = Some(f);
    }
    if let Some(f) = g.as_mut() {
        f.write_all(line.as_bytes())?;
        f.write_all(b"\n")?;
        f.flush()?;
    }
    Ok(())
}

/// Sink-error sink shared by the in-process destinations. The session
/// appends every [`SinkError`] it observes so the caller can drain
/// them after a run.
#[derive(Default)]
pub struct SinkErrorSink {
    inner: Arc<PlMutex<Vec<SinkError>>>,
}

impl Clone for SinkErrorSink {
    fn clone(&self) -> Self {
        // The Arc handles reference sharing; cloning the buffer's
        // contents would be racy and unnecessary for the call sites
        // (which only need a second owner of the same buffer).
        Self { inner: self.inner.clone() }
    }
}

impl SinkErrorSink {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record(&self, err: SinkError) {
        self.inner.lock().push(err);
    }

    pub fn drain(&self) -> Vec<SinkError> {
        std::mem::take(&mut *self.inner.lock())
    }

    pub fn snapshot(&self) -> Vec<SinkError> {
        self.inner.lock().clone()
    }
}
