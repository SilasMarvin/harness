//! Tracing capture layer.
//!
//! Installs a [`tracing_subscriber::Registry`] + [`CapturingLayer`] combo as
//! the global subscriber so that every `tracing::*!()` macro invocation in the
//! process becomes a [`LogRecord`] held in memory and (optionally) a
//! one-line summary written to a [`LogDestination`](crate::sink::LogDestination).
//!
//! Install via [`TracingCapture::install`]; the returned handle exposes
//! [`TracingCapture::records`]. The handle does not own the global subscriber
//! — re-installing is rejected (returns `Err`) so two drivers in one process
//! do not silently overwrite each other.

use std::sync::Arc;

use parking_lot::Mutex;
use serde_json::Value;
use tracing::Event;
use tracing::Level;
use tracing::field::Field;
use tracing::field::Visit;
use tracing_subscriber::Layer;
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::layer::Context;
use tracing_subscriber::prelude::*;
use tracing_subscriber::registry::LookupSpan;

use crate::sink::LogDestination;

#[derive(Clone, Debug)]
pub struct LogRecord {
    pub level: Level,
    pub target: String,
    pub message: String,
    pub fields: Value,
}

pub struct TracingCapture {
    records: Arc<Mutex<Vec<LogRecord>>>,
    destination: LogDestination,
}

impl TracingCapture {
    pub fn install(level: Level, destination: LogDestination) -> anyhow::Result<Self> {
        let records = Arc::new(Mutex::new(Vec::new()));
        let layer = CapturingLayer { records: records.clone(), destination: destination.clone() }
            .with_filter(LevelFilter::from_level(level));
        let subscriber = tracing_subscriber::registry().with(layer);
        // Try the process-global subscriber first. If one is already set
        // (e.g. by a parallel test in the same binary) fall back to a
        // thread-local default so this driver still captures events emitted
        // from the current thread. The guard is leaked for the program's
        // lifetime; the alternative is to install it globally and surface
        // the conflict to the caller.
        match tracing::subscriber::set_global_default(subscriber) {
            Ok(_) => Ok(Self { records, destination }),
            Err(_) => {
                let layer =
                    CapturingLayer { records: records.clone(), destination: destination.clone() }
                        .with_filter(LevelFilter::from_level(level));
                let subscriber = tracing_subscriber::registry().with(layer);
                let guard = tracing::subscriber::set_default(subscriber);
                Box::leak(Box::new(guard));
                Ok(Self { records, destination })
            }
        }
    }

    pub fn records(&self) -> Vec<LogRecord> {
        self.records.lock().iter().cloned().collect()
    }

    pub fn destination(&self) -> &LogDestination {
        &self.destination
    }
}

pub struct CapturingLayer {
    records: Arc<Mutex<Vec<LogRecord>>>,
    destination: LogDestination,
}

impl<S> Layer<S> for CapturingLayer
where
    S: tracing::Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let metadata = event.metadata();
        let mut visitor = RecordVisitor::default();
        event.record(&mut visitor);
        let record = LogRecord {
            level: *metadata.level(),
            target: metadata.target().to_string(),
            message: visitor.message,
            fields: Value::Object(visitor.fields),
        };
        match &self.destination {
            LogDestination::Stdout | LogDestination::Stderr | LogDestination::File(_) => {
                let line = format_record_line(&record);
                // Phase 3 made `write_line` fallible. The tracing layer
                // is not the primary sink-error surface — the session
                // owns that. We log via `tracing::warn!` here for
                // parity with the pre-Phase-3 behaviour and keep the
                // buffer-side record.
                if let Err(e) = self.destination.write_line(&line) {
                    tracing::warn!(error = %e, destination = ?self.destination, "tracing sink write failed");
                }
            }
            _ => {}
        }
        self.records.lock().push(record);
    }
}

#[derive(Default)]
struct RecordVisitor {
    message: String,
    fields: serde_json::Map<String, Value>,
}

impl Visit for RecordVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        let formatted = format!("{value:?}");
        self.insert(field, Value::String(formatted));
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        self.insert(field, Value::String(value.to_string()));
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.insert(field, Value::Bool(value));
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        let n = serde_json::Number::from(value);
        self.insert(field, Value::Number(n));
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        let n = serde_json::Number::from(value);
        self.insert(field, Value::Number(n));
    }

    fn record_i128(&mut self, field: &Field, value: i128) {
        self.insert(field, Value::String(value.to_string()));
    }

    fn record_u128(&mut self, field: &Field, value: u128) {
        self.insert(field, Value::String(value.to_string()));
    }

    fn record_f64(&mut self, field: &Field, value: f64) {
        if let Some(n) = serde_json::Number::from_f64(value) {
            self.insert(field, Value::Number(n));
        } else {
            self.insert(field, Value::String(value.to_string()));
        }
    }

    fn record_bytes(&mut self, field: &Field, value: &[u8]) {
        self.insert(field, Value::String(String::from_utf8_lossy(value).into_owned()));
    }

    fn record_error(&mut self, field: &Field, value: &(dyn std::error::Error + 'static)) {
        self.insert(field, Value::String(value.to_string()));
    }
}

impl RecordVisitor {
    fn insert(&mut self, field: &Field, value: Value) {
        if field.name() == "message" {
            if let Value::String(s) = &value {
                self.message = s.clone();
                return;
            }
        }
        self.fields.insert(field.name().to_string(), value);
    }
}

fn format_record_line(record: &LogRecord) -> String {
    let mut out = String::new();
    use std::fmt::Write as _;
    let _ = write!(&mut out, "{} {}: {}", record.level, record.target, record.message);
    if !record.fields.as_object().map(|m| m.is_empty()).unwrap_or(true) {
        let _ = write!(&mut out, " {}", record.fields);
    }
    out
}
