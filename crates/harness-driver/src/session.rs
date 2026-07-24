//! The driver session owns the harness, observer tasks, event stream,
//! and shutdown lifecycle.
//!
//! Construction goes through [`DriverSession::builder`], which returns
//! a [`DriverSessionBuilder`]. The builder consumes a [`HarnessBuilder`]
//! (or accepts a pre-built [`Arc<Harness>`] via
//! [`DriverSessionBuilder::attach`]) and installs an internal
//! Internal `EventLogObserver` is installed into the harness before calling
//! `try_build`. Callers cannot mismatch an observer and a log because
//! they never construct either.
//!
//! Configuration is validated at build time:
//!
//! - `mode(HarnessOnly)` + `with_panel(...)` is rejected with [`ConfigError::IncompatibleConfig`].
//! - An env-var value that is set but unrecognised is rejected with [`ConfigError::InvalidValue`]
//!   from `build()` / `try_build()` when [`EnvironmentSource::Enabled`] is in effect. There is no
//!   silent fallback to a default.
//!
//! # Phase 4.5 type-state surface
//!
//! `DriverSessionBuilder::try_build` returns a [`BuiltSession`] sum
//! type. Callers project onto a typed view:
//!
//! - [`BuiltSession::into_harness`] -> [`HarnessSession`] for harness-only mode.
//! - [`BuiltSession::into_tui`] -> [`TuiSession`] for TUI mode.
//!
//! Each typed view exposes only the methods that make sense for its
//! mode. Calling a TUI-only method (`step`, `drain_until_quiescent`,
//! `inject_*`, `render`, `open_panel`) on a [`HarnessSession`] is a
//! **compile error**, not a runtime panic. The shared surface
//! (`stream`, `wait_for_finished`, `wait_for_turn`,
//! `wait_for_event_of_kind`, `sink_errors`, `shutdown`) is available
//! on both views and on the [`BuiltSession`] enum itself.
//!
//! The Phase 4 `tui_mut() -> Option<&mut DriverTui>` accessor is
//! removed: it was a runtime check for a property that is now a
//! compile-time fact. The internal [`crate::runtime::DriverTui`]
//! struct is private to the harness-driver crate and reachable only
//! through [`TuiSession`].

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use anyhow::Context;
use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use crossterm::event::KeyModifiers;
use frontend_tui::InputEvent;
use frontend_tui::Panel;
use frontend_tui::PanelId;
use frontend_tui::QuitHandle;
use harness_core::AgentId;
use harness_core::CancelReason;
use harness_core::Content;
use harness_core::Harness;
use harness_core::HarnessBuilder;
use harness_core::Message;
use harness_core::ObservedEvent;
use harness_core::event_bus::Observer;
use harness_core::event_envelope::EventStreamOutcome;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use tokio::task::JoinHandle;

use crate::actions::ActionError;
use crate::actions::CancelOutcome;
use crate::actions::DeliveryOutcome;
use crate::actions::DriverError;
use crate::actions::IncompleteHistoryReason;
use crate::events::EventLog;
use crate::events::EventLogObserver;
use crate::runtime::DriverTui;
use crate::runtime::StepError;
use crate::runtime::StepOutcome;
use crate::sink::LogDestination;
use crate::sink::SinkError;
use crate::sink::SinkErrorSink;
use crate::stream::EventStream;
use crate::stream::WaitOutcome;

/// Session mode. `HarnessOnly` runs the harness without a TUI runtime;
/// `WithTui` mounts an offscreen `ratatui::Terminal` of the supplied
/// dimensions and routes harness broadcasts through the TUI runtime.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EventMode {
    HarnessOnly,
    WithTui { width: u16, height: u16 },
}

/// Retention policy for the session's in-memory [`EventStream`].
///
/// `Bounded(cap)` keeps the most recent `cap` events and surfaces a
/// `Lagged { from, to }` outcome when older events are dropped.
/// `Unbounded` retains every event the bus dispatches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RetentionPolicy {
    Bounded(usize),
    #[deprecated(
        since = "0.0.0",
        note = "Unbounded retention is unbounded-memory; prefer RetentionPolicy::Bounded(cap) with an explicit capacity."
    )]
    Unbounded,
}

impl Default for RetentionPolicy {
    fn default() -> Self {
        Self::Bounded(256)
    }
}

/// Source of environment variables for destination lookup.
///
/// `Disabled` (the default) means the builder never consults
/// `HARNESS_DRIVER_EVENTS`. `Enabled` reads it; an env-var value
/// that is set but unrecognised is surfaced as
/// [`ConfigError::InvalidValue`] from `build()`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum EnvironmentSource {
    #[default]
    Disabled,
    Enabled,
}

/// Deadline the session uses when joining observer tasks during
/// `shutdown`. The value is intentionally exposed as a constant so
/// callers and tests can size their own waits around it: a session's
/// `shutdown_observers` call is partitioned 50/50 between dispatch
/// teardown and observer join, so a 5-second budget covers the
/// pathological case of a slow observer without leaving the runtime
/// blocked indefinitely. Callers that need to assert a tighter
/// deadline in tests can wrap `shutdown` in their own
/// `tokio::time::timeout`.
pub const SHUTDOWN_OBSERVERS_DEADLINE: Duration = Duration::from_secs(5);

/// Report returned by [`BuiltSession::shutdown`] describing which
/// shutdown steps completed within their budgets.
///
/// `shutting_down_was_set` is the canonical "did the session flag
/// the shutdown signal before doing the teardown" pin — tests use it
/// to assert that the flag flipped before the observer join started,
/// so any concurrent `send` call observed the flag rather than
/// racing the teardown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShutdownReport {
    /// True when `Harness::shutdown_observers` joined every observer
    /// task within [`SHUTDOWN_OBSERVERS_DEADLINE`].
    pub observers_joined_within_deadline: bool,
    /// True when the harness's `cancel_root` was cancelled during
    /// shutdown. `shutdown_observers` always cancels as its first
    /// action, so this is effectively always `true` when
    /// `shutdown_observers` was reached; the field is exposed so
    /// callers can assert it explicitly.
    pub cancel_root_was_set: bool,
    /// True when the session's [`EventStream`] was closed during
    /// shutdown. Parked `wait_for` calls wake with
    /// `WaitOutcome::Closed` once this is set.
    pub event_stream_closed: bool,
    /// True when the session's `shutting_down` flag was set before
    /// the teardown sequence ran. Always `true` after a successful
    /// `shutdown`; the field is exposed for tests that want to
    /// confirm the ordering without calling `shutdown` itself.
    pub shutting_down_was_set: bool,
}

/// Correlated failure view assembled by
/// [`HarnessSession::diagnose`](crate::session::HarnessSession::diagnose) /
/// [`TuiSession::diagnose`](crate::session::TuiSession::diagnose).
///
/// Bundles everything a customer previously had to assemble by hand to
/// debug a single failing agent: the `wait_for_finished` outcome, the
/// agent join result, a per-event-kind summary, sink errors, and the
/// wall-clock time spent waiting. The report is built from the
/// session's own state, so callers can construct it without holding
/// the original `AgentHandle`.
#[derive(Debug)]
pub struct DriverDiagnosticReport {
    /// The `WaitOutcome` the caller passed in.
    pub wait_for_finished: WaitOutcome<EventStreamOutcome>,
    /// The join result reconstructed from the session's `AgentFinished`
    /// observation, so the caller can inspect it without consuming the
    /// `AgentHandle`.
    pub agent_join: Result<Arc<Message>, harness_core::Error>,
    /// Per-event-kind summary over the session's event stream since the
    /// start of the run. Order matches event arrival.
    pub event_summary: Vec<String>,
    /// Errors observed on the session's destination sink.
    pub sink_errors: Vec<SinkError>,
    /// Wall-clock elapsed between session start and report construction.
    pub elapsed: Duration,
}

/// Configuration errors surfaced at session build time.
///
/// The session validates its configuration synchronously inside
/// `build()` / `try_build()`. Incompatible configurations and invalid
/// env-var values are loud typed errors -- there is no silent fallback
/// to a default.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigError {
    /// A configuration that the builder cannot satisfy (e.g.
    /// `with_panel(...)` in harness-only mode).
    IncompatibleConfig { message: String },
    /// An environment variable was set but its value did not parse to
    /// a known destination.
    InvalidValue { key: String, value: String },
    /// The harness builder rejected the request (e.g. journal
    /// rehydration failure).
    HarnessBuild(String),
}

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::IncompatibleConfig { message } => {
                write!(f, "incompatible configuration: {message}")
            }
            Self::InvalidValue { key, value } => {
                write!(f, "invalid value for {key}: {value:?}")
            }
            Self::HarnessBuild(message) => {
                write!(f, "harness build failed: {message}")
            }
        }
    }
}

impl std::error::Error for ConfigError {}

/// Builder for [`BuiltSession`].
///
/// Construct via [`DriverSession::builder`] (which forwards to
/// [`Self::new`]) for the standard `HarnessBuilder`-consuming path,
/// or via [`Self::attach`] for the advanced "I already have an
/// `Arc<Harness>`" path. Both paths install the internal observer
/// pair so the caller cannot mismatch a log and an observer.
pub struct DriverSessionBuilder {
    harness_builder: Option<HarnessBuilder>,
    harness: Option<Arc<Harness>>,
    mode: EventMode,
    retention: RetentionPolicy,
    environment_source: EnvironmentSource,
    event_destination: Option<LogDestination>,
    plugins: Vec<Box<dyn frontend_tui::Plugin>>,
    panels: Vec<Box<dyn frontend_tui::Panel>>,
}

impl DriverSessionBuilder {
    /// Begin building a session. `harness_builder` is consumed; the
    /// session installs its internal observer into the builder before
    /// constructing the harness so the harness's broadcast and the
    /// session's event stream are wired up together.
    ///
    /// **Sync**, **consumes `harness_builder`**. Returns a
    /// `DriverSessionBuilder` with default mode (harness-only), default
    /// retention (bounded, capacity 256), and environment lookup
    /// disabled.
    pub fn new(harness_builder: HarnessBuilder) -> Self {
        Self {
            harness_builder: Some(harness_builder),
            harness: None,
            mode: EventMode::HarnessOnly,
            retention: RetentionPolicy::default(),
            environment_source: EnvironmentSource::default(),
            event_destination: None,
            plugins: Vec::new(),
            panels: Vec::new(),
        }
    }

    /// Advanced: attach the session to an already-built harness and
    /// return a non-owning [`AttachedSession`] handle.
    ///
    /// Round 2 fix #3: the previous `attach(harness)` returned a
    /// `BuiltSession` whose `shutdown(self)` cancelled the shared
    /// harness's `cancel_root`, terminating any unrelated owners
    /// and peer sessions. The fix splits the attached return type
    /// into a non-owning [`AttachedSession`] whose `close(self)`
    /// cancels only the consumer + stream, NOT the caller's harness.
    /// The harness survives across session boundaries.
    ///
    /// The caller retains ownership of the `Arc<Harness>` clone.
    /// The session owns its own clone for broadcast subscription
    /// and late-shutdown teardown of the consumer task; the caller's
    /// harness lifetime is unchanged by [`AttachedSession::close`]
    /// or [`AttachedSession::shutdown`]. The session does not
    /// promise to retain pre-attachment history.
    pub fn attach(harness: Arc<Harness>) -> AttachedSessionBuilder {
        AttachedSessionBuilder {
            harness,
            retention: RetentionPolicy::default(),
            event_destination: None,
        }
    }

    /// Set the session mode (`HarnessOnly` by default; `WithTui`
    /// requires a width/height).
    ///
    /// **Sync**, **consumes `self` (builder pattern)**. Returns the
    /// modified builder.
    pub fn mode(mut self, mode: EventMode) -> Self {
        self.mode = mode;
        self
    }

    /// Set the session's event retention policy. Defaults to
    /// [`RetentionPolicy::Bounded`] with a capacity of 256.
    ///
    /// **Sync**, **consumes `self` (builder pattern)**. Returns the
    /// modified builder.
    pub fn event_retention(mut self, retention: RetentionPolicy) -> Self {
        self.retention = retention;
        self
    }

    /// Enable or disable environment-variable lookup for the event
    /// destination. Defaults to [`EnvironmentSource::Disabled`].
    ///
    /// **Sync**, **consumes `self` (builder pattern)**. Returns the
    /// modified builder. Environment configuration is opt-in — the
    /// driver picks up no ambient state unless the caller wires one
    /// in here.
    pub fn environment_source(mut self, source: EnvironmentSource) -> Self {
        self.environment_source = source;
        self
    }

    /// Override the event destination for the session. Disables env
    /// lookup regardless of [`Self::environment_source`].
    ///
    /// **Sync**, **consumes `self` (builder pattern)**. Returns the
    /// modified builder.
    pub fn with_event_destination(mut self, dest: LogDestination) -> Self {
        self.event_destination = Some(dest);
        self
    }

    /// Attach a `Plugin` to the TUI runtime. A no-op in harness-only
    /// mode — [`Self::try_build`] rejects plugins in
    /// harness-only mode with [`ConfigError::IncompatibleConfig`].
    ///
    /// **Sync**, **consumes `self` (builder pattern)**. Returns the
    /// modified builder.
    pub fn with_plugin(mut self, p: Box<dyn frontend_tui::Plugin>) -> Self {
        self.plugins.push(p);
        self
    }

    /// Open a panel on the TUI runtime at build time. A no-op in
    /// harness-only mode — [`Self::try_build`] rejects panels in
    /// harness-only mode with [`ConfigError::IncompatibleConfig`].
    ///
    /// **Sync**, **consumes `self` (builder pattern)**. Returns the
    /// modified builder.
    pub fn with_panel(mut self, p: Box<dyn frontend_tui::Panel>) -> Self {
        self.panels.push(p);
        self
    }

    /// Validate that `mode` and the panel/plugin set are compatible.
    fn validate(&self) -> Result<(), ConfigError> {
        if matches!(self.mode, EventMode::HarnessOnly) && !self.panels.is_empty() {
            return Err(ConfigError::IncompatibleConfig {
                message: "with_panel(...) requires mode(WithTui { width, height })".into(),
            });
        }
        if matches!(self.mode, EventMode::HarnessOnly) && !self.plugins.is_empty() {
            return Err(ConfigError::IncompatibleConfig {
                message: "with_plugin(...) requires mode(WithTui { width, height })".into(),
            });
        }
        Ok(())
    }

    fn resolve_event_destination(&self) -> Result<LogDestination, ConfigError> {
        if let Some(d) = &self.event_destination {
            return Ok(d.clone());
        }
        if matches!(self.environment_source, EnvironmentSource::Enabled) {
            if let Some(d) = LogDestination::from_env("HARNESS_DRIVER_EVENTS")? {
                return Ok(d);
            }
        }
        Ok(LogDestination::Capture)
    }

    /// Build the session. Panics on configuration error; prefer
    /// [`Self::try_build`] for typed error handling. The signature
    /// follows the [`harness_core::HarnessBuilder::build`] convention:
    /// a panic-on-error shim over `try_build()` that points the caller
    /// at the typed entry point on `Err`.
    ///
    /// **Sync**, **consumes `self`**. Returns a [`BuiltSession`] on
    /// success; panics with the [`ConfigError`] on failure.
    pub fn build(self) -> BuiltSession {
        match self.try_build() {
            Ok(s) => s,
            Err(e) => {
                panic!("DriverSessionBuilder::build: {e}. Use try_build for typed error handling.")
            }
        }
    }

    /// Build the session, surfacing any configuration error as a
    /// typed [`ConfigError`]. Returns a [`BuiltSession`] sum type;
    /// callers project onto a typed view via [`BuiltSession::into_harness`]
    /// or [`BuiltSession::into_tui`].
    ///
    /// **Sync**, **consumes `self`**. Returns `Result<BuiltSession,
    /// ConfigError>` so the caller can handle
    /// [`ConfigError::IncompatibleConfig`],
    /// [`ConfigError::InvalidValue`], and
    /// [`ConfigError::HarnessBuild`] without unwinding the process.
    pub fn try_build(self) -> Result<BuiltSession, ConfigError> {
        self.validate()?;
        let event_dest = self.resolve_event_destination()?;

        let sink_errors = SinkErrorSink::new();
        // Keep the EventLog observer alive so destination writing
        // (`with_event_destination(Stdout|Stderr|File(...))`) and
        // the associated `SinkError` recording still work. Phase 4
        // removed the `events()` accessor that drained the
        // in-memory buffer; the field is retained here to keep the
        // observer installed on the harness builder.
        let event_log = Arc::new(EventLog::new(event_dest.clone(), sink_errors.clone()));

        // Build the harness. Two paths:
        //
        // 1. HarnessBuilder was supplied: install our internal observer into the builder so events
        //    flow into the session's log destination; then call `try_build`.
        // 2. Pre-built harness via `attach`: caller-owned harness; we do not mutate it. The
        //    session's stream still subscribes to the broadcast but the session's log is a private
        //    observer that nothing feeds.
        let harness = if let Some(hb) = self.harness_builder {
            let observer: Arc<dyn Observer> = Arc::new(EventLogObserver::new(event_log.clone()));
            let built = hb
                .observer(observer)
                .try_build()
                .map_err(|e| ConfigError::HarnessBuild(e.to_string()))?;
            Arc::new(built)
        } else {
            self.harness.expect(
                "DriverSessionBuilder requires either a HarnessBuilder or an attached Arc<Harness>",
            )
        };

        // Subscribe BEFORE spawning the consumer task. This narrows
        // the window where the bus could dispatch events without a
        // subscriber; in practice no events are dispatched until
        // `harness.spawn(...)` is called explicitly.
        let rx = harness.subscribe();
        let stream = match self.retention {
            RetentionPolicy::Bounded(cap) => EventStream::new(cap),
            #[allow(deprecated)]
            RetentionPolicy::Unbounded => EventStream::unbounded(),
        };
        // The finished-agent set powers `request_cancel`'s
        // `AlreadyFinished` distinction. The consumer task appends
        // every observed `AgentFinished` id; `request_cancel` reads
        // the set to distinguish "never spawned" from "finished
        // earlier in this session". Phase 5 introduces the set; Phase
        // 6 (session-owned shutdown) reuses it to decide whether an
        // in-flight `send` should resolve with `ShuttingDown`.
        let finished_agents: Arc<Mutex<HashSet<AgentId>>> = Arc::new(Mutex::new(HashSet::new()));
        // Round 2 fix #4: session-local consumer cancel flag and
        // notify. The session's `shutdown` sets the flag and
        // notifies the consumer; the consumer checks the flag and
        // races the recv against the notify so it exits even when
        // an external `Arc<Harness>` clone keeps the broadcast
        // sender alive indefinitely.
        let consumer_cancel: Arc<AtomicBool> = Arc::new(AtomicBool::new(false));
        let cancel_notify: Arc<tokio::sync::Notify> = Arc::new(tokio::sync::Notify::new());
        let consumer = spawn_consumer(
            rx,
            stream.clone(),
            finished_agents.clone(),
            consumer_cancel.clone(),
            cancel_notify.clone(),
        );

        // Phase 6: shared shutdown flag. Set true when
        // `BuiltSession::shutdown` runs. Each typed view holds a
        // clone of the Arc so `send` can read it without
        // referencing the sum type. `Arc<AtomicBool>` is used (not
        // `AtomicBool`) so the test-only accessor that flips the
        // flag can hand out a `&Arc<AtomicBool>` for inspection
        // without exposing the inner bool.
        let shutting_down: Arc<AtomicBool> = Arc::new(AtomicBool::new(false));

        match self.mode {
            EventMode::HarnessOnly => {
                // The harness-only view calls `Address::send` directly
                // from `send` (no bridge channel, no background drain
                // task). Phase 5 deletes the previous
                // `mpsc::UnboundedSender<BridgeCommand>` /
                // `spawn_drain` pair; the `send` future IS the
                // backpressured delivery. We hold the `event_log` Arc
                // inside the typed view so the destination-writing
                // observer stays alive across the session lifetime.
                let session = HarnessSession {
                    harness,
                    #[allow(dead_code)]
                    event_log,
                    sink_errors,
                    consumer: Some(consumer),
                    stream,
                    finished_agents,
                    shutting_down,
                    started_at: Instant::now(),
                    consumer_cancel,
                    cancel_notify,
                };
                Ok(BuiltSession::HarnessOnly(session))
            }
            EventMode::WithTui { width, height } => {
                use frontend_tui::test_seam;
                let mut runtime = test_seam::with(harness.clone(), self.plugins);
                for panel in self.panels {
                    let _ = runtime.open_panel(panel);
                }
                runtime.commit_commands();
                let backend = TestBackend::new(width, height);
                let terminal = Terminal::new(backend)
                    .context("creating ratatui terminal")
                    .map_err(|e| ConfigError::HarnessBuild(e.to_string()))?;
                let harness_rx = harness.subscribe();
                let tui = DriverTui::new(runtime, terminal, harness_rx);
                let session = TuiSession {
                    harness,
                    #[allow(dead_code)]
                    event_log,
                    sink_errors,
                    consumer: Some(consumer),
                    stream,
                    tui,
                    finished_agents,
                    shutting_down,
                    started_at: Instant::now(),
                    consumer_cancel,
                    cancel_notify,
                    mode: EventMode::WithTui { width, height },
                };
                Ok(BuiltSession::WithTui(Box::new(session)))
            }
        }
    }
}

/// Classify whether an [`ObservedEvent`] counts as an "error event"
/// for [`BuiltSession::assert_no_errors_since`] and its per-view
/// twins.
///
/// A text payload mentioning the word "Error" is **not** an error
/// event; neither is a `TurnCompleted` with a stop reason the
/// caller dislikes.
///
/// Two event variants count:
///
/// - [`harness_core::AgentFinished`] events whose `error` field is `Some(_)`.
/// - [`harness_core::ToolCallCompleted`] events whose `is_error` field is `true`.
///
/// Collect every event in `stream` whose `agent` matches `agent`,
/// summarised as a `Vec<String>` of stable event-kind names in arrival
/// order. Used by [`HarnessSession::diagnose`] /
/// [`TuiSession::diagnose`] to populate the report's `event_summary`.
fn collect_event_summary(stream: &EventStream, agent: AgentId) -> Vec<String> {
    let mut out = Vec::new();
    let mut cursor = stream.oldest_alive();
    loop {
        let events = match stream.events_since(cursor) {
            crate::stream::EventsSinceOutcome::Events(events) => events,
            crate::stream::EventsSinceOutcome::CursorExpired { .. } => break,
        };
        if events.is_empty() {
            break;
        }
        let mut next_cursor = cursor;
        for ev in &events {
            if ev.event.agent() == agent {
                if let Some(kind) = crate::stream::event_kind_name_public(ev.event.as_ref()) {
                    out.push(kind);
                }
            }
            next_cursor = ev.sequence + 1;
        }
        cursor = next_cursor;
    }
    out
}

/// Reconstruct the join result from the session's `AgentFinished`
/// observation for `agent`. Returns `Err` matching the `error` field
/// when the agent finished unsuccessfully, or
/// `Err(Error::Join("not finished"))` when no `AgentFinished` has
/// been observed yet.
fn reconstruct_join(
    stream: &EventStream,
    agent: AgentId,
) -> Result<Arc<harness_core::Message>, harness_core::Error> {
    use harness_core::AgentFinished;
    let mut cursor = stream.oldest_alive();
    loop {
        let events = match stream.events_since(cursor) {
            crate::stream::EventsSinceOutcome::Events(events) => events,
            crate::stream::EventsSinceOutcome::CursorExpired { .. } => break,
        };
        if events.is_empty() {
            break;
        }
        let mut last_finished_err: Option<String> = None;
        let mut saw_finished = false;
        let mut next_cursor = cursor;
        for ev in &events {
            if ev.event.agent() != agent {
                next_cursor = ev.sequence + 1;
                continue;
            }
            if let Some(finished) = ev.event.as_ref().as_any().downcast_ref::<AgentFinished>() {
                saw_finished = true;
                last_finished_err = finished.error.clone();
            }
            next_cursor = ev.sequence + 1;
        }
        cursor = next_cursor;
        if saw_finished {
            return match last_finished_err {
                Some(err) => Err(harness_core::Error::Provider(err)),
                None => Ok(Arc::new(harness_core::Message::assistant(""))),
            };
        }
        if next_cursor == cursor {
            // No progress — avoid an infinite loop.
            break;
        }
    }
    Err(harness_core::Error::Join("not finished".into()))
}

fn is_error_event(observed: &ObservedEvent) -> bool {
    use harness_core::AgentFinished;
    use harness_core::ToolCallCompleted;
    let ev: &dyn harness_core::Event = &*observed.event;
    if let Some(finished) = ev.as_any().downcast_ref::<AgentFinished>() {
        return finished.error.is_some();
    }
    if let Some(tc) = ev.as_any().downcast_ref::<ToolCallCompleted>() {
        return tc.is_error;
    }
    false
}

fn spawn_consumer(
    mut rx: tokio::sync::broadcast::Receiver<Arc<ObservedEvent>>,
    stream: EventStream,
    finished_agents: Arc<Mutex<HashSet<AgentId>>>,
    consumer_cancel: Arc<std::sync::atomic::AtomicBool>,
    cancel_notify: Arc<tokio::sync::Notify>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        // Anchor for `report_lagged`. `None` until the first
        // envelope is successfully received so a lag observed before
        // the first envelope is reported with range starting at the
        // first successfully received seq (the next envelope's seq)
        // rather than at 1. See Round 2 fix #8(b): initializing the
        // anchor to 0 would shift the lag range by 1 for any lag
        // that occurs before the first event lands.
        let mut last_seq: Option<harness_core::Sequence> = None;
        loop {
            // Round 2 fix #4: check the session-local cancel flag
            // BEFORE polling the broadcast receiver. An external
            // `Arc<Harness>` clone keeps the broadcast sender alive
            // indefinitely; without the local flag the consumer
            // would block on `rx.recv()` forever. The local flag is
            // owned by the session and is set by
            // `BuiltSession::shutdown`, so the consumer exits
            // regardless of broadcast-sender lifetime.
            if consumer_cancel.load(std::sync::atomic::Ordering::Acquire) {
                stream.close();
                break;
            }
            // Race the broadcast recv against the cancel notify so
            // the consumer wakes up immediately on shutdown even when
            // an external `Arc<Harness>` clone keeps the broadcast
            // sender alive.
            let cancel_fut = cancel_notify.notified();
            tokio::pin!(cancel_fut);
            tokio::select! {
                biased;
                _ = &mut cancel_fut => {
                    stream.close();
                    break;
                }
                result = rx.recv() => match result {
                    Ok(observed) => {
                        let seq = observed.sequence;
                        if observed
                            .event
                            .as_any()
                            .downcast_ref::<harness_core::event::AgentFinished>()
                            .is_some()
                        {
                            if let Ok(mut set) = finished_agents.lock() {
                                set.insert(observed.event.agent());
                            }
                        }
                        // Observe the envelope BEFORE recording the
                        // anchor so a `report_lagged` immediately after
                        // uses the seq of the just-received envelope, not
                        // a future one.
                        stream.push(observed);
                        last_seq = Some(seq);
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(missed)) => {
                        // Round 3 fix #2: `last_seq` is `Option<Sequence>` so we
                        // pass it through to `report_lagged` unchanged. The
                        // `None` branch in `report_lagged` reports the
                        // bus-origin range `[0, missed - 1]`; the `Some(seq)`
                        // branch reports `[seq + 1, seq + missed]`. The
                        // previous `unwrap_or(0)` conflated "no envelope yet"
                        // with "last received was seq 0" and produced an
                        // off-by-one range in the initial-receiver case.
                        stream.report_lagged(last_seq, missed);
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                        stream.close();
                        break;
                    }
                },
            }
        }
    })
}

/// A built driver session. Owns the harness, its observer tasks, the
/// event stream, and (in TUI mode) the offscreen runtime.
///
/// Callers must project onto a typed view before calling mode-specific
/// methods:
///
/// ```ignore
/// let built: BuiltSession = DriverSession::builder(Harness::builder())
///     .try_build()?;
/// // `built.stream()` and `built.shutdown()` are shared surface.
/// // `built.step()` would be a compile error.
/// let mut tui = built.into_tui()?;
/// tui.step()?; // OK -- TuiSession has step, returns Result.
/// // `tui.into_harness()` is not exposed; the typed views do not
/// // // cross-convert.
/// ```
///
/// The sum type makes the harness-only vs. TUI-mode contract a
/// **compile-time** fact rather than a runtime check. The negative
/// cases below are proven by `compile_fail` doctests that `cargo test
/// --doc` runs at compile time.
///
/// `BuiltSession` has no TUI-loop methods:
///
/// ```compile_fail
/// # use harness_driver::BuiltSession;
/// # fn misuse(s: BuiltSession) {
/// let _ = s.step();
/// # }
/// ```
///
/// `BuiltSession` has no `render` / `open_panel` / `inject_*` either:
///
/// ```compile_fail
/// # use harness_driver::BuiltSession;
/// # fn misuse(s: BuiltSession) {
/// let _ = s.render();
/// let _ = s.open_panel(Box::new(NoopPanel));
/// # }
/// # struct NoopPanel;
/// # impl frontend_tui::Panel for NoopPanel {
/// #     fn placement(&self) -> frontend_tui::Placement { frontend_tui::Placement::Main }
/// #     fn update(&mut self, _: &frontend_tui::Event, _: &mut frontend_tui::PanelContext<'_>) -> frontend_tui::Handled { frontend_tui::Handled::Ignored }
/// #     fn draw(&mut self, _: &mut ratatui::Frame, _: ratatui::layout::Rect, _: bool) {}
/// #     fn as_any(&self) -> &dyn std::any::Any { self }
/// # }
/// ```
///
/// The harness-only view also lacks the TUI surface:
///
/// ```compile_fail
/// # use harness_driver::BuiltSession;
/// # fn misuse(s: BuiltSession) -> Result<(), harness_driver::StepError> {
/// let harness = s.into_harness()?;
/// let _ = harness.step();
/// # Ok(())
/// # }
/// ```
///
/// The TUI view's `step` compiles and returns `Result<StepOutcome,
/// StepError>`. Callers that discard the terminal-draw failure use
/// `let _ = ...`; callers that propagate use `?`:
///
/// ```no_run
/// # use harness_core::Harness;
/// # use harness_driver::{BuiltSession, DriverSession, StepOutcome};
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let built: BuiltSession = DriverSession::builder(Harness::builder()).try_build()?;
/// let mut tui = built.into_tui()?;
/// let outcome: StepOutcome = tui.step()?;
/// # let _ = outcome;
/// # Ok(())
/// # }
/// ```
///
/// # Public API conventions
///
/// Every public method on [`BuiltSession`] and its typed views
/// ([`HarnessSession`], [`TuiSession`]) follows three rules that the
/// rustdoc spells out per method:
///
/// - **Async vs. sync.** `wait_for_*`, `send`, `send_text`, `assert_no_errors_since`, and
///   `shutdown` are `async`. `step`, `drain_until_quiescent`, `request_cancel`, `inject_*`,
///   `render`, `open_panel`, `set_step_cap`, all the read-only accessors (`harness`, `mode`,
///   `stream`, `sink_errors`), and the projection accessors (`into_harness`, `into_tui`,
///   `as_harness`, `as_tui`) are synchronous. `stream` blocks for the duration of a `wait_for_*`
///   call but never across `.await` points.
/// - **Self ownership.** Reader-style methods (`stream`, `mode`, `harness`, `sink_errors`,
///   `drain_sink_errors`, `as_harness`, `as_tui`, `request_cancel`, the test-only accessors) borrow
///   `&self`. Mutator-style TUI methods (`step`, `drain_until_quiescent`, `inject_*`, `open_panel`,
///   `set_step_cap`) borrow `&mut self`. Resource-consuming methods (`shutdown`, `into_harness`,
///   `into_tui`) take `self` by value.
/// - **Projection rules.** `into_harness` and `into_tui` consume the sum type and yield the
///   matching typed view; the wrong variant yields [`StepError::NoPanel`]. `as_harness` / `as_tui`
///   borrow the matching view without consuming; the wrong variant yields `None`. `BuiltSession`
///   itself exposes the shared (`stream`, `wait_for_*`, `send`, `send_text`, `request_cancel`,
///   `assert_no_errors_since`, `shutdown`, `sink_errors`, `drain_sink_errors`) surface;
///   mode-specific methods (`step`, `inject_*`, `open_panel`, `render`, `set_step_cap`) live only
///   on the typed view.
///
/// Builder for an `AttachedSession`. This is the non-owning
/// attach path introduced in Round 2 fix #3.
///
/// Construct via `DriverSessionBuilder::attach`.
pub struct AttachedSessionBuilder {
    harness: Arc<Harness>,
    retention: RetentionPolicy,
    event_destination: Option<LogDestination>,
}

impl AttachedSessionBuilder {
    /// Set the session's event retention policy. Defaults to
    /// [`RetentionPolicy::Bounded`] with a capacity of 256.
    pub fn event_retention(mut self, retention: RetentionPolicy) -> Self {
        self.retention = retention;
        self
    }

    /// Override the event destination for the attached session.
    pub fn with_event_destination(mut self, dest: LogDestination) -> Self {
        self.event_destination = Some(dest);
        self
    }

    /// Build the [`AttachedSession`].
    pub fn try_build(self) -> Result<AttachedSession, ConfigError> {
        let sink_errors = SinkErrorSink::new();
        // The observer is output-only: it writes each event to the
        // configured destination (or discards it) and records a
        // `SinkError` on write failure. No in-memory retention.
        let event_log = Arc::new(EventLog::new(
            self.event_destination.clone().unwrap_or(LogDestination::Capture),
            sink_errors.clone(),
        ));

        let harness = self.harness;
        let rx = harness.subscribe();
        let stream = match self.retention {
            RetentionPolicy::Bounded(cap) => EventStream::new(cap),
            #[allow(deprecated)]
            RetentionPolicy::Unbounded => EventStream::unbounded(),
        };
        let consumer_cancel: Arc<AtomicBool> = Arc::new(AtomicBool::new(false));
        let cancel_notify: Arc<tokio::sync::Notify> = Arc::new(tokio::sync::Notify::new());
        // No finished-agent set on the attached path: the attached
        // session never participates in `request_cancel` because it
        // does not own the harness and never sends through it. The
        // session's `request_cancel` method calls `harness.agent()`
        // directly, which is the only state the harness carries.
        let consumer = spawn_consumer(
            rx,
            stream.clone(),
            Arc::new(Mutex::new(HashSet::new())),
            consumer_cancel.clone(),
            cancel_notify.clone(),
        );

        Ok(AttachedSession {
            harness,
            #[allow(dead_code)]
            event_log,
            sink_errors,
            consumer: Some(consumer),
            stream,
            consumer_cancel,
            cancel_notify,
        })
    }
}

/// A non-owning session attached to a caller-owned `Arc<Harness>`.
///
/// Round 2 fix #3: the previous `attach(harness)` returned a
/// `BuiltSession` whose `shutdown(self)` cancelled the shared
/// harness's `cancel_root`, terminating unrelated owners and peer
/// sessions. [`AttachedSession`] is a distinct type that exposes
/// [`Self::close`] (cancels only the consumer + stream, NOT the
/// caller's harness) and [`Self::shutdown`] (which on the attached
/// path is equivalent to `close`). The harness's
/// `Harness::shutdown_observers` is NOT called from this type; the
/// caller's harness outlives any number of attached sessions.
///
/// [`AttachedSession::close`] and [`AttachedSession::shutdown`] cancel
/// only the consumer task and close the stream; they do
/// not touch the harness's `cancel_root`.
pub struct AttachedSession {
    harness: Arc<Harness>,
    /// See the same field on [`HarnessSession`].
    #[allow(dead_code)]
    event_log: Arc<EventLog>,
    sink_errors: SinkErrorSink,
    consumer: Option<JoinHandle<()>>,
    stream: EventStream,
    consumer_cancel: Arc<AtomicBool>,
    cancel_notify: Arc<tokio::sync::Notify>,
}

impl AttachedSession {
    /// Borrow the caller's harness. The caller can clone the
    /// `Arc<Harness>` and retain ownership outside the session.
    pub fn harness(&self) -> &Arc<Harness> {
        &self.harness
    }

    /// The session's sequenced event stream.
    pub fn stream(&self) -> &EventStream {
        &self.stream
    }

    /// Sink failures recorded during the run.
    pub fn sink_errors(&self) -> Vec<SinkError> {
        self.sink_errors.snapshot()
    }

    /// Drain sink failures recorded during the run, leaving the
    /// internal buffer empty.
    pub fn drain_sink_errors(&self) -> Vec<SinkError> {
        self.sink_errors.drain()
    }

    /// Wait until an `AgentFinished` event for `agent` is observed.
    pub async fn wait_for_finished(
        &self,
        agent: AgentId,
        deadline: Duration,
    ) -> WaitOutcome<EventStreamOutcome> {
        self.stream.wait_for_finished(agent, deadline).await
    }

    /// Wait until a `TurnStarted` event for `agent` is observed.
    pub async fn wait_for_turn(
        &self,
        agent: AgentId,
        deadline: Duration,
    ) -> WaitOutcome<EventStreamOutcome> {
        self.stream.wait_for_turn(agent, deadline).await
    }

    /// Wait until an event of the supplied kind is observed.
    pub async fn wait_for_event_of_kind(
        &self,
        kind: &str,
        deadline: Duration,
    ) -> WaitOutcome<EventStreamOutcome> {
        self.stream.wait_for_event_of_kind(kind, deadline).await
    }

    /// Awaited delivery of `content` to `agent`'s inbox. Identical
    /// semantics to [`HarnessSession::send`].
    pub async fn send(
        &self,
        agent: AgentId,
        content: Content,
    ) -> Result<DeliveryOutcome, ActionError> {
        if self.harness.agent(agent).is_none() {
            return Ok(DeliveryOutcome::UnknownAgent);
        }
        let Some(a) = self.harness.agent(agent) else {
            return Ok(DeliveryOutcome::UnknownAgent);
        };
        let delivery = harness_core::mailbox::Delivery {
            from: agent,
            content,
            correlation: None,
            reply_to: None,
        };
        let addr = a.address();
        match addr.send(harness_core::mailbox::Signal::Deliver(delivery)).await {
            Ok(()) => Ok(DeliveryOutcome::Accepted),
            Err(_) => Ok(DeliveryOutcome::MailboxClosed),
        }
    }

    /// Convenience: await delivery of a single text block to `agent`.
    pub async fn send_text(
        &self,
        agent: AgentId,
        text: &str,
    ) -> Result<DeliveryOutcome, ActionError> {
        let content: Content = vec![Box::new(harness_core::Text { text: text.to_string() })];
        self.send(agent, content).await
    }

    /// Synchronously cancel `agent`.
    pub fn request_cancel(&self, agent: AgentId) -> CancelOutcome {
        if let Some(a) = self.harness.agent(agent) {
            a.cancel_with(CancelReason::UserRequested);
            return CancelOutcome::Requested;
        }
        CancelOutcome::UnknownAgent
    }

    /// Assert that no error-tagged event was observed since
    /// `checkpoint`. Same fail-closed semantics as
    /// [`HarnessSession::assert_no_errors_since`].
    pub async fn assert_no_errors_since(
        &self,
        checkpoint: harness_core::Sequence,
    ) -> Result<(), DriverError> {
        let events = match self.stream.events_since(checkpoint) {
            crate::stream::EventsSinceOutcome::Events(events) => events,
            crate::stream::EventsSinceOutcome::CursorExpired { oldest_alive } => {
                return Err(DriverError::IncompleteHistory {
                    reason: IncompleteHistoryReason::CursorExpired {
                        oldest_alive,
                        requested: checkpoint,
                    },
                });
            }
        };
        // Round 3 fix #1: see HarnessSession::assert_no_errors_since
        // for the rationale. `events_since(0)` is the lenient
        // "from beginning of alive events" sentinel; for the
        // attached-session path the strict semantic demands
        // CursorExpired when bounded retention has dropped
        // everything at and after seq=0.
        if checkpoint == 0 {
            let oldest_alive = self.stream.oldest_alive();
            if oldest_alive > 0 {
                return Err(DriverError::IncompleteHistory {
                    reason: IncompleteHistoryReason::CursorExpired {
                        oldest_alive,
                        requested: checkpoint,
                    },
                });
            }
        }
        let mut observed = Vec::new();
        for oe in events {
            if is_error_event(&oe) {
                observed.push(Arc::new(oe));
            }
        }
        if let Some((from, to)) = self.stream.pending_lag_range(checkpoint) {
            return Err(DriverError::IncompleteHistory {
                reason: IncompleteHistoryReason::Lagged { from, to },
            });
        }
        if observed.is_empty() {
            Ok(())
        } else {
            Err(DriverError::ErrorsObserved { events: observed })
        }
    }

    /// Cancel only the consumer + stream (NOT the caller's
    /// harness). The harness survives; any other attached sessions
    /// remain operational.
    pub async fn close(mut self) -> ShutdownReport {
        self.consumer_cancel.store(true, std::sync::atomic::Ordering::Release);
        self.cancel_notify.notify_waiters();
        self.stream.close();
        drop(self.harness);
        let consumer = self.consumer.take();
        if let Some(h) = consumer {
            let _ = tokio::time::timeout(Duration::from_secs(1), h).await;
        }
        ShutdownReport {
            observers_joined_within_deadline: true,
            cancel_root_was_set: false,
            event_stream_closed: true,
            shutting_down_was_set: true,
        }
    }

    /// On the attached path, `shutdown(self)` is equivalent to
    /// [`Self::close`] — it does NOT call `Harness::shutdown_observers`
    /// because the harness outlives the session.
    pub async fn shutdown(self) -> ShutdownReport {
        self.close().await
    }

    /// Return the harness back to the caller.
    pub fn into_harness(self) -> Arc<Harness> {
        let consumer = self.consumer;
        let cancel = self.consumer_cancel;
        let notify = self.cancel_notify;
        // Detach: cancel and notify the consumer so it stops reading
        // from the broadcast channel, then drop our Arc clone. The
        // caller's Arc clone (still held by them) keeps the harness
        // alive across the detach.
        cancel.store(true, std::sync::atomic::Ordering::Release);
        notify.notify_waiters();
        if let Some(h) = consumer {
            // Detached: don't await; the consumer will exit on its
            // own when the broadcast sender eventually drops.
            drop(h);
        }
        self.harness
    }
}

pub enum BuiltSession {
    /// Harness-only session: no TUI runtime is mounted.
    HarnessOnly(HarnessSession),
    /// TUI session: owns the offscreen [`DriverTui`] runtime.
    /// Boxed to keep the variant sizes within the
    /// [`clippy::large_enum_variant`](https://rust-lang.github.io/rust-clippy/master/index.html#large_enum_variant)
    /// threshold (the TUI runtime is intrinsically much larger
    /// than the harness-only state).
    WithTui(Box<TuiSession>),
}

impl BuiltSession {
    /// Borrow the session's harness.
    ///
    /// **Sync**, **borrows `&self`**. Returns `&Arc<Harness>`; the
    /// caller can clone the `Arc` to retain ownership outside the
    /// session. The harness survives the session — only the
    /// [`Self::shutdown`] path releases the session's `Arc<Harness>`
    /// clone so the broadcast sender can close.
    pub fn harness(&self) -> &Arc<Harness> {
        match self {
            Self::HarnessOnly(s) => s.harness(),
            Self::WithTui(s) => s.harness(),
        }
    }

    /// The session's mode (set at build time).
    ///
    /// **Sync**, **borrows `&self`**. Returns an [`EventMode`] the
    /// caller pattern-matches on to discover which typed-view surface
    /// is reachable.
    pub fn mode(&self) -> EventMode {
        match self {
            Self::HarnessOnly(_) => EventMode::HarnessOnly,
            Self::WithTui(s) => s.mode(),
        }
    }

    /// The session's sequenced event stream.
    ///
    /// **Sync**, **borrows `&self`**. Returns `&EventStream` — the
    /// same stream the [`HarnessSession`] and [`TuiSession`] views
    /// expose. Callers reach [`crate::stream::EventStream::events_since`],
    /// the deadline-aware waits, and the cursor diagnostics through
    /// this accessor without consuming the session.
    ///
    /// The stream's event sequence is harness-global: every event
    /// for any agent lands in one ordered stream keyed by the
    /// harness's broadcast sequence number. Per-agent filtering is
    /// the caller's job.
    pub fn stream(&self) -> &EventStream {
        match self {
            Self::HarnessOnly(s) => s.stream(),
            Self::WithTui(s) => s.stream(),
        }
    }

    /// Sink failures recorded during the run. Phase 3 surfaces every
    /// `io::Error` from `LogDestination::write_line` here in addition
    /// to logging `tracing::warn!`.
    ///
    /// **Sync**, **borrows `&self`**. Returns a snapshot `Vec<SinkError>`
    /// of every failure recorded since the session was built; the
    /// internal buffer is not cleared (use [`Self::drain_sink_errors`]
    /// for that).
    pub fn sink_errors(&self) -> Vec<SinkError> {
        match self {
            Self::HarnessOnly(s) => s.sink_errors(),
            Self::WithTui(s) => s.sink_errors(),
        }
    }

    /// Drain sink failures recorded during the run, leaving the
    /// buffer empty. Equivalent to [`Self::sink_errors`] followed by
    /// clearing the buffer.
    ///
    /// **Sync**, **borrows `&self`**. Returns the failures observed
    /// so far and clears the internal buffer atomically so the next
    /// `drain_sink_errors` returns only failures observed after this
    /// call.
    pub fn drain_sink_errors(&self) -> Vec<SinkError> {
        match self {
            Self::HarnessOnly(s) => s.drain_sink_errors(),
            Self::WithTui(s) => s.drain_sink_errors(),
        }
    }

    /// Wait until an [`AgentFinished`](harness_core::AgentFinished)
    /// event for `agent` is observed, or the deadline elapses.
    /// Matching events never time out. Phase 4 replaces the bespoke
    /// `wait_for_finished` helpers that the Phase 2.6 test files
    /// introduced.
    ///
    /// **Async**, **borrows `&self`**. Returns
    /// `WaitOutcome<EventStreamOutcome>`:
    /// `Satisfied(EventStreamOutcome::Event(_))` carries the
    /// matched `AgentFinished`; `Timeout` means the deadline
    /// elapsed without a match; `Closed` means the stream was
    /// closed (e.g. by [`Self::shutdown`]).
    pub async fn wait_for_finished(
        &self,
        agent: AgentId,
        deadline: Duration,
    ) -> WaitOutcome<EventStreamOutcome> {
        self.stream().wait_for_finished(agent, deadline).await
    }

    /// Wait until a [`TurnStarted`](harness_core::TurnStarted) event
    /// for `agent` is observed, or the deadline elapses. Matching
    /// events never time out.
    ///
    /// **Async**, **borrows `&self`**. Returns
    /// `WaitOutcome<EventStreamOutcome>`; the `Satisfied` arm carries
    /// the matched `TurnStarted`.
    pub async fn wait_for_turn(
        &self,
        agent: AgentId,
        deadline: Duration,
    ) -> WaitOutcome<EventStreamOutcome> {
        self.stream().wait_for_turn(agent, deadline).await
    }

    /// Wait until an event of the supplied kind is observed, or the
    /// deadline elapses. The kind is matched against the stable name
    /// produced by the harness event variant (`agent_spawned`,
    /// `turn_started`, `message_appended`, ...). Matching events
    /// never time out.
    ///
    /// **Async**, **borrows `&self`**. Returns
    /// `WaitOutcome<EventStreamOutcome>`; the `Satisfied` arm carries
    /// either the matched event or a `Lagged { from, to }` gap if
    /// the stream observed a gap before the matched event.
    pub async fn wait_for_event_of_kind(
        &self,
        kind: &str,
        deadline: Duration,
    ) -> WaitOutcome<EventStreamOutcome> {
        self.stream().wait_for_event_of_kind(kind, deadline).await
    }

    /// Awaited delivery of `content` to `agent`'s inbox. The
    /// delivery path differs by mode: in harness-only mode `send`
    /// awaits `Address::send` directly and returns
    /// `DeliveryOutcome::Accepted` once the mailbox has accepted the
    /// signal. TUI mode awaits the same `Address::send` (Round 2 fix
    /// #2: the bridge was upgraded from fire-and-forget to awaited
    /// delivery) and returns the same `DeliveryOutcome::Accepted`.
    /// Both views share the same `Result<DeliveryOutcome, ActionError>`
    /// shape; the user's choice of view determines the runtime path.
    ///
    /// `UnknownAgent` and `MailboxClosed` outcomes are identical for
    /// both modes; the harness's live-map and inbox closures are
    /// observable independently of the bridge path.
    ///
    /// [`DeliveryOutcome::ShuttingDown`] is produced for any
    /// `send` call whose session has begun shutting down — the flag
    /// check at the top of each variant's `send` short-circuits
    /// before the live-map or mailbox is consulted.
    ///
    /// **Async**, **borrows `&self`**. Returns
    /// `Result<DeliveryOutcome, ActionError>` — `Ok(_)` is the
    /// normal path with typed outcomes; `Err(ActionError::StatePoisoned)`
    /// is reported only if the session's internal mutex is poisoned,
    /// which is treated as a logic bug.
    ///
    /// Delivery success is one [`DeliveryOutcome`] per call — nested
    /// outcomes are flattened so callers can pattern-match a single
    /// shape.
    pub async fn send(
        &self,
        agent: AgentId,
        content: Content,
    ) -> Result<DeliveryOutcome, ActionError> {
        match self {
            Self::HarnessOnly(s) => s.send(agent, content).await,
            Self::WithTui(s) => s.send(agent, content).await,
        }
    }

    /// Synchronously cancel `agent`. Returns
    /// `CancelOutcome::Requested` when the agent was live at the
    /// moment of the call; `CancelOutcome::AlreadyFinished` when
    /// the agent was once live but the session observed an
    /// `AgentFinished` event for it; `CancelOutcome::UnknownAgent`
    /// otherwise. Both views share the same `CancelOutcome` shape;
    /// the cancellation itself targets the agent's
    /// `CancellationToken` via the harness's `AgentRef::cancel`.
    ///
    /// **Sync**, **borrows `&self`**. Returns a `CancelOutcome`
    /// (one of `Requested`, `UnknownAgent`, `AlreadyFinished`) —
    /// callers do not need to handle a `Result`. Use
    /// [`Self::wait_for_finished`] separately if completion
    /// observability is needed.
    ///
    /// Synchronous: flips the live agent's `cancel` token and
    /// returns immediately. The agent observes the cancellation on
    /// its next `cx.cancel_token()` poll and exits through
    /// `Error::Cancelled(CancelReason::UserRequested)`.
    pub fn request_cancel(&self, agent: AgentId) -> CancelOutcome {
        match self {
            Self::HarnessOnly(s) => s.request_cancel(agent),
            Self::WithTui(s) => s.request_cancel(agent),
        }
    }

    /// Consume the session and shut everything down. Returns a
    /// [`ShutdownReport`] describing which shutdown steps completed
    /// within their budgets. See [`HarnessSession::shutdown`] and
    /// [`TuiSession::shutdown`] for the per-mode sequence; both
    /// views follow the same five-step protocol:
    ///
    /// 1. Flip the `shutting_down` flag so concurrent `send` calls resolve with
    ///    [`DeliveryOutcome::ShuttingDown`].
    /// 2. Drop the TUI runtime (TUI mode) — releases the bridge channel.
    /// 3. Call [`Harness::shutdown_observers`] with a deadline (cancels `cancel_root`, joins
    ///    observer tasks).
    /// 4. Close the event stream (wakes parked `wait_for` with `WaitOutcome::Closed`).
    /// 5. Drop the harness's `Arc<Harness>` (releases the broadcast sender, unblocks the session's
    ///    consumer task) and join the consumer task with a brief timeout.
    ///
    /// **Async**, **consumes `self`**. Returns a [`ShutdownReport`]
    /// — every field is independently observable so callers can
    /// distinguish "observer join missed the deadline" from
    /// "stream close ran" from "shutdown signal flipped".
    pub async fn shutdown(self) -> ShutdownReport {
        match self {
            Self::HarnessOnly(s) => s.shutdown().await,
            Self::WithTui(s) => s.shutdown().await,
        }
    }

    /// Test-only accessor: flip the session's `shutting_down` flag
    /// without consuming the session. Used by `tests/shutdown.rs`
    /// to verify the flag-check path of `send` deterministically;
    /// the parked-future race is hard to construct in a unit test
    /// because `Address::send` does not block on a healthy inbox.
    /// The accessor is hidden from rustdoc so it does not appear in
    /// the public API surface; integration tests reach it via the
    /// `pub` visibility.
    #[doc(hidden)]
    pub fn _test_set_shutting_down(&self) {
        match self {
            Self::HarnessOnly(s) => s.shutting_down.store(true, Ordering::Release),
            Self::WithTui(s) => s.shutting_down.store(true, Ordering::Release),
        }
    }

    /// Test-only accessor: read the current value of the session's
    /// `shutting_down` flag. Same rationale as
    /// [`Self::_test_set_shutting_down`].
    #[doc(hidden)]
    pub fn _test_shutting_down(&self) -> bool {
        match self {
            Self::HarnessOnly(s) => s.shutting_down.load(Ordering::Acquire),
            Self::WithTui(s) => s.shutting_down.load(Ordering::Acquire),
        }
    }

    /// Consume the session and yield the typed harness-only view.
    /// Returns `Err(StepError::NoPanel)` if the session was built in
    /// TUI mode (use [`Self::into_tui`] instead).
    ///
    /// **Sync**, **consumes `self`**. Returns
    /// `Result<HarnessSession, StepError>` — the typed view on
    /// success; `Err(StepError::NoPanel)` when the session was
    /// built in the other mode. The projection never panics.
    pub fn into_harness(self) -> Result<HarnessSession, StepError> {
        match self {
            Self::HarnessOnly(s) => Ok(s),
            Self::WithTui(_) => Err(StepError::NoPanel),
        }
    }

    /// Consume the session and yield the typed TUI view. Returns
    /// `Err(StepError::NoPanel)` if the session was built in
    /// harness-only mode (use [`Self::into_harness`] instead).
    ///
    /// **Sync**, **consumes `self`**. Returns
    /// `Result<TuiSession, StepError>` — the typed view on success;
    /// `Err(StepError::NoPanel)` when the session was built in
    /// the other mode.
    pub fn into_tui(self) -> Result<TuiSession, StepError> {
        match self {
            Self::HarnessOnly(_) => Err(StepError::NoPanel),
            Self::WithTui(s) => Ok(*s),
        }
    }

    /// Non-consuming borrow of the harness-only view.
    ///
    /// **Sync**, **borrows `&self`**. Returns `Option<&HarnessSession>`
    /// — `Some(_)` when the session was built in harness-only mode,
    /// `None` otherwise. The `Option` is the runtime mirror of the
    /// compile-time guarantee; both views expose the same shared
    /// surface.
    pub fn as_harness(&self) -> Option<&HarnessSession> {
        match self {
            Self::HarnessOnly(s) => Some(s),
            Self::WithTui(_) => None,
        }
    }

    /// Non-consuming borrow of the TUI view.
    ///
    /// **Sync**, **borrows `&self`**. Returns `Option<&TuiSession>`
    /// — `Some(_)` when the session was built in TUI mode,
    /// `None` otherwise.
    pub fn as_tui(&self) -> Option<&TuiSession> {
        match self {
            Self::HarnessOnly(_) => None,
            Self::WithTui(s) => Some(s),
        }
    }

    /// Convenience: await delivery of a single text block to `agent`.
    ///
    /// Constructs a one-block [`harness_core::Content`] containing
    /// exactly one [`harness_core::Text`] block and forwards to
    /// [`Self::send`]. Equivalent to
    /// ```ignore
    /// self.send(agent, vec![Box::new(Text { text: text.into() }) as Box<dyn Block>]).await
    /// ```
    /// — included as wishlist sugar so call sites that only carry a
    /// `&str` do not construct the `Box<dyn Block>` manually.
    ///
    /// **Async** (awaits mailbox acceptance in harness-only mode;
    /// synchronously enqueues through the bridge in TUI mode).
    /// **Borrows `&self`**. Returns the same
    /// `Result<DeliveryOutcome, ActionError>` as [`Self::send`].
    pub async fn send_text(
        &self,
        agent: AgentId,
        text: &str,
    ) -> Result<DeliveryOutcome, ActionError> {
        match self {
            Self::HarnessOnly(s) => s.send_text(agent, text).await,
            Self::WithTui(s) => s.send_text(agent, text).await,
        }
    }

    /// Convenience: assert that no error-tagged event was observed on
    /// the session's stream between `checkpoint` and the current cursor.
    ///
    /// Walks the stream's [`crate::stream::EventStream::events_since`]
    /// slice and classifies each event narrowly:
    ///
    /// - [`harness_core::AgentFinished`] events with `error: Some(_)`,
    /// - [`harness_core::ToolCallCompleted`] events with `is_error: true`,
    ///
    /// are considered error events. Every other event (including
    /// text-only `Unknown` events and `TextDelta` payloads that mention
    /// the word "Error") is **not** classified as an error event by
    /// this helper — stream consumers that need broader matching walk
    /// the events themselves.
    ///
    /// Returns `Ok(())` when no error event was observed between
    /// `checkpoint` and the current stream cursor, including the
    /// trivial "no events since the checkpoint" case. Returns
    /// `Err(DriverError::ErrorsObserved { events })` with every
    /// offending [`ObservedEvent`] otherwise; the events are in
    /// sequence order so callers can inspect them directly.
    ///
    /// **Async** (the read is over an `Arc<Mutex<_>>`-backed deque but
    /// the helper is `async` for shape symmetry with the rest of the
    /// session surface). **Borrows `&self`**.
    ///
    /// The returned `DriverError::EventsObserved` reflects the
    /// harness-global sequence: error events at sequence positions
    /// after the checkpoint are returned in arrival order, with
    /// each event's own sequence number visible for cross-reference
    /// with [`Self::stream`].
    pub async fn assert_no_errors_since(
        &self,
        checkpoint: harness_core::Sequence,
    ) -> Result<(), DriverError> {
        match self {
            Self::HarnessOnly(s) => s.assert_no_errors_since(checkpoint).await,
            Self::WithTui(s) => s.assert_no_errors_since(checkpoint).await,
        }
    }
}

/// A live driver session in harness-only mode.
///
/// `HarnessSession` exposes the shared session surface (`stream`,
/// `wait_for_*`, `sink_errors`, `shutdown`, `send`, `send_text`,
/// `request_cancel`, `assert_no_errors_since`) and **does not** carry
/// the TUI-loop methods (`step`, `drain_until_quiescent`, `inject_*`,
/// `render`, `open_panel`). Calling any of those is a **compile
/// error** — the type-state split makes the harness-only vs.
/// TUI-mode contract a static fact.
///
/// Phase 5 reshapes the action surface: `send` is async and awaits
/// the mailbox push (`DeliveryOutcome::Accepted`); `request_cancel`
/// is sync and reports whether a live agent was resolved
/// (`CancelOutcome::{Requested, UnknownAgent, AlreadyFinished}`).
/// The previous fire-and-forget bridge (`BridgeCommand` over an
/// unbounded `mpsc`) is deleted. Phase 9 adds wishlist sugar
/// (`send_text`, `assert_no_errors_since`) on top of the Phase 5
/// contracts.
pub struct HarnessSession {
    harness: Arc<Harness>,
    /// Retained only to keep the destination-writing observer
    /// installed — the bus holds the observer, which holds the
    /// `Arc<EventLog>` for its `destination` and `sink_errors`
    /// fields. Phase 4 already removed the in-memory buffer from
    /// `EventLog`; the field is preserved so `with_event_destination`
    /// (`Stdout` / `Stderr` / `File(...)`) keeps working without
    /// restarting the observer wiring.
    #[allow(dead_code)]
    event_log: Arc<EventLog>,
    sink_errors: SinkErrorSink,
    consumer: Option<JoinHandle<()>>,
    stream: EventStream,
    /// IDs the consumer task has observed an `AgentFinished` event
    /// for. `request_cancel` reads this set to distinguish
    /// "never spawned" (`UnknownAgent`) from "finished earlier"
    /// (`AlreadyFinished`). Phase 5 introduces the set; Phase 6
    /// reuses it to drive `DeliveryOutcome::ShuttingDown`.
    finished_agents: Arc<Mutex<HashSet<AgentId>>>,
    /// Set true when [`Self::shutdown`] runs. [`Self::send`] reads
    /// this flag first and returns [`DeliveryOutcome::ShuttingDown`]
    /// when it is set; an in-flight `send` future polled after the
    /// flag flips also resolves with `ShuttingDown` via the
    /// `tokio::select!` race inside `send`. Shared via `Arc` so the
    /// `BuiltSession` sum-type entry point and the inner view agree
    /// without each variant owning its own bool.
    shutting_down: Arc<AtomicBool>,
    /// Wall-clock start time captured at session build; used by
    /// [`Self::diagnose`] to populate the report's `elapsed` field.
    started_at: Instant,
    /// Round 2 fix #4: session-local consumer cancel flag. Set true
    /// by [`Self::shutdown`]; the consumer task checks this flag at
    /// the top of each loop iteration so it can exit even when an
    /// external `Arc<Harness>` clone keeps the broadcast sender
    /// alive indefinitely.
    consumer_cancel: Arc<AtomicBool>,
    /// Round 2 fix #4: notify paired with `consumer_cancel` so the
    /// consumer wakes from a parked `rx.recv()` immediately on
    /// shutdown. The consumer races the recv against this notify in
    /// a `tokio::select!`.
    cancel_notify: Arc<tokio::sync::Notify>,
}

impl HarnessSession {
    /// Borrow the session's harness.
    ///
    /// **Sync**, **borrows `&self`**. Returns `&Arc<Harness>` — the
    /// caller can clone the `Arc` to retain ownership outside the
    /// session.
    pub fn harness(&self) -> &Arc<Harness> {
        &self.harness
    }

    /// The session's mode. Harness sessions always report
    /// [`EventMode::HarnessOnly`].
    ///
    /// **Sync**, **borrows `&self`**. Returns [`EventMode::HarnessOnly`].
    pub fn mode(&self) -> EventMode {
        EventMode::HarnessOnly
    }

    /// The session's sequenced event stream.
    ///
    /// **Sync**, **borrows `&self`**. Returns `&EventStream`. The
    /// stream's event sequence is harness-global: every event for
    /// any agent lands in one ordered stream keyed by the
    /// harness's broadcast sequence number. Per-agent filtering is
    /// the caller's job.
    pub fn stream(&self) -> &EventStream {
        &self.stream
    }

    /// Sink failures recorded during the run. Returns a snapshot of
    /// every `SinkError` recorded since the session was built.
    ///
    /// **Sync**, **borrows `&self`**. Returns `Vec<SinkError>`.
    pub fn sink_errors(&self) -> Vec<SinkError> {
        self.sink_errors.snapshot()
    }

    /// Drain sink failures recorded during the run, leaving the
    /// internal buffer empty.
    ///
    /// **Sync**, **borrows `&self`**. Returns `Vec<SinkError>`
    /// containing every failure observed since the last drain (or
    /// since session build).
    pub fn drain_sink_errors(&self) -> Vec<SinkError> {
        self.sink_errors.drain()
    }

    /// Wait until an [`AgentFinished`](harness_core::AgentFinished)
    /// event for `agent` is observed, or `deadline` elapses.
    /// Matching events never time out.
    ///
    /// **Async**, **borrows `&self`**. Returns
    /// `WaitOutcome<EventStreamOutcome>`.
    pub async fn wait_for_finished(
        &self,
        agent: AgentId,
        deadline: Duration,
    ) -> WaitOutcome<EventStreamOutcome> {
        self.stream.wait_for_finished(agent, deadline).await
    }

    /// Wait until a [`TurnStarted`](harness_core::TurnStarted)
    /// event for `agent` is observed, or `deadline` elapses.
    /// Matching events never time out.
    ///
    /// **Async**, **borrows `&self`**. Returns
    /// `WaitOutcome<EventStreamOutcome>` — `Satisfied` carries the
    /// matched event, `Timeout` means the deadline elapsed without a
    /// match, `Closed` means the stream was closed.
    pub async fn wait_for_turn(
        &self,
        agent: AgentId,
        deadline: Duration,
    ) -> WaitOutcome<EventStreamOutcome> {
        self.stream.wait_for_turn(agent, deadline).await
    }

    /// Wait until an event of the supplied kind is observed, or
    /// `deadline` elapses. The kind is matched against the stable
    /// name produced by the harness event variant
    /// (`agent_spawned`, `turn_started`, `message_appended`, ...).
    /// Matching events never time out.
    ///
    /// **Async**, **borrows `&self`**. Returns
    /// `WaitOutcome<EventStreamOutcome>`.
    pub async fn wait_for_event_of_kind(
        &self,
        kind: &str,
        deadline: Duration,
    ) -> WaitOutcome<EventStreamOutcome> {
        self.stream.wait_for_event_of_kind(kind, deadline).await
    }

    /// Assemble a [`DriverDiagnosticReport`] for `agent`. Bundles
    /// `wait`, the agent join result reconstructed from the session's
    /// `AgentFinished` observation, a per-event-kind summary, sink
    /// errors, and elapsed wall-clock time. Useful for post-mortem
    /// debugging when a session reports a failure.
    ///
    /// **Sync**, **borrows `&self`**. Returns a
    /// [`DriverDiagnosticReport`] capturing the current session state.
    pub fn diagnose(
        &self,
        agent: AgentId,
        wait: WaitOutcome<EventStreamOutcome>,
    ) -> DriverDiagnosticReport {
        let elapsed = self.started_at.elapsed();
        let event_summary = collect_event_summary(&self.stream, agent);
        let agent_join = reconstruct_join(&self.stream, agent);
        let sink_errors = self.sink_errors.snapshot();
        DriverDiagnosticReport {
            wait_for_finished: wait,
            agent_join,
            event_summary,
            sink_errors,
            elapsed,
        }
    }

    /// Awaited, backpressured delivery of `content` to `agent`'s
    /// mailbox. The harness's `AgentRef::address` resolves to a
    /// fresh `Address`, which is `await`ed for the `Signal::Deliver`
    /// push. The future resolves once the mailbox has accepted the
    /// signal — no background queue, no fire-and-forget.
    ///
    /// Outcomes:
    /// - [`DeliveryOutcome::UnknownAgent`]: the agent is not in the live map. `Address::send` was
    ///   not called.
    /// - [`DeliveryOutcome::Accepted`]: the mailbox push resolved with `Ok(())`. Backpressure is
    ///   honoured.
    /// - [`DeliveryOutcome::MailboxClosed`]: the inbox returned `Err(Error::Closed)` — the owning
    ///   `AgentHandle` was dropped between the live-map lookup and the push.
    /// - [`DeliveryOutcome::ShuttingDown`]: the session has begun shutting down (see
    ///   [`Self::shutdown`]). Returned either when the flag is already set at call time or when the
    ///   flag flips while the awaited mailbox push is in flight. The latter is implemented via
    ///   `tokio::select!` so a parked future resolves within a yield of the shutdown call rather
    ///   than waiting on the mailbox push.
    ///
    /// **Async**, **borrows `&self`**. Returns
    /// `Result<DeliveryOutcome, ActionError>`; the `Err` arm carries
    /// only [`ActionError::StatePoisoned`] (a logic bug in caller
    /// code).
    ///
    /// Awaited mailbox acceptance in harness-only mode: the
    /// mailbox is enqueued synchronously on each send and the
    /// future resolves when the mailbox-acceptance token returns.
    /// A single `DeliveryOutcome` is returned per call — no nested
    /// outcomes.
    /// mailbox. The harness's `AgentRef::address` resolves to a
    /// fresh [`harness_core::mailbox::Address`], which is `await`ed for the
    /// `Signal::Deliver` push. The future resolves once the mailbox
    /// has accepted the signal — no background queue, no
    /// fire-and-forget.
    ///
    /// Outcomes:
    /// - [`DeliveryOutcome::UnknownAgent`]: the agent is not in the live map. `Address::send` was
    ///   not called.
    /// - [`DeliveryOutcome::Accepted`]: the mailbox push resolved with `Ok(())`. Backpressure is
    ///   honoured.
    /// - [`DeliveryOutcome::MailboxClosed`]: the inbox returned `Err(Error::Closed)` — the owning
    ///   `AgentHandle` was dropped between the live-map lookup and the push.
    /// - [`DeliveryOutcome::ShuttingDown`]: the session has begun shutting down (see
    ///   [`Self::shutdown`]). Returned either when the flag is already set at call time or when the
    ///   flag flips while the awaited mailbox push is in flight. The latter is implemented via
    ///   `tokio::select!` so a parked future resolves within a yield of the shutdown call rather
    ///   than waiting on the mailbox push.
    pub async fn send(
        &self,
        agent: AgentId,
        content: Content,
    ) -> Result<DeliveryOutcome, ActionError> {
        // The shutting_down check runs first so callers see the
        // most-specific outcome (ShuttingDown) before any
        // harness-side fallback (UnknownAgent, MailboxClosed).
        if self.shutting_down.load(Ordering::Acquire) {
            return Ok(DeliveryOutcome::ShuttingDown);
        }
        let Some(a) = self.harness.agent(agent) else {
            return Ok(DeliveryOutcome::UnknownAgent);
        };
        let delivery = harness_core::mailbox::Delivery {
            from: agent,
            content,
            correlation: None,
            reply_to: None,
        };
        let addr = a.address();
        let send_fut = addr.send(harness_core::mailbox::Signal::Deliver(delivery));
        // Race the awaited mailbox push against a poll loop on the
        // shutdown flag. If shutdown fires while the push is in
        // flight (e.g. the push is parked on inbox contention or a
        // future slow-consumer wiring), the select! short-circuits
        // to ShuttingDown without waiting on the push.
        let shutdown_check = async {
            while !self.shutting_down.load(Ordering::Acquire) {
                tokio::task::yield_now().await;
            }
        };
        tokio::pin!(send_fut);
        tokio::pin!(shutdown_check);
        tokio::select! {
            biased;
            result = &mut send_fut => match result {
                Ok(()) => Ok(DeliveryOutcome::Accepted),
                Err(_) => Ok(DeliveryOutcome::MailboxClosed),
            },
            _ = &mut shutdown_check => Ok(DeliveryOutcome::ShuttingDown),
        }
    }

    /// Convenience wrapper around [`Self::send`] for plain-text
    /// payloads.
    ///
    /// Constructs a one-block [`Content`] containing exactly one
    /// [`harness_core::Text`] block and forwards to [`Self::send`].
    /// Convenience over [`Self::send`] for call sites that only
    /// carry a `&str` — the text is wrapped in a
    /// `Box<dyn Block>` automatically.
    ///
    /// Returns the same `Result<DeliveryOutcome, ActionError>` as
    /// [`Self::send`]. See that method for the full outcome matrix.
    ///
    /// **Async**, **borrows `&self`**.
    pub async fn send_text(
        &self,
        agent: AgentId,
        text: &str,
    ) -> Result<DeliveryOutcome, ActionError> {
        let content: Content = vec![Box::new(harness_core::Text { text: text.to_string() })];
        self.send(agent, content).await
    }

    /// Assert that no error-tagged event was observed on the
    /// session's stream since `checkpoint`.
    ///
    /// Reads [`crate::stream::EventStream::events_since`] and
    /// classifies each event narrowly:
    ///
    /// - [`harness_core::AgentFinished`] events whose `error` field is `Some(_)` count as an error
    ///   event.
    /// - [`harness_core::ToolCallCompleted`] events whose `is_error` field is `true` count as an
    ///   error event.
    ///
    /// Every other event kind is **not** classified as an error
    /// event by this helper. The events are walked in the order
    /// [`crate::stream::EventStream::events_since`] returns them.
    ///
    /// **Fail-closed on incomplete history.** Round 2 fix #7: a
    /// stale cursor (one that references events that have been
    /// dropped from bounded retention) returns
    /// [`DriverError::IncompleteHistory`] with
    /// [`IncompleteHistoryReason::CursorExpired`] instead of `Ok(())`,
    /// because the requested range is not entirely alive and the
    /// helper cannot certify "no errors". Pending broadcast lag
    /// ranges also produce an `IncompleteHistory` error when they
    /// overlap the requested checkpoint range.
    ///
    /// **Async**, **borrows `&self`**. The `async` signature is for
    /// shape symmetry with the rest of the session surface; the
    /// body is a straight non-blocking read.
    ///
    /// The returned `DriverError::EventsObserved` reflects the
    /// harness-global sequence: error events at sequence positions
    /// after the checkpoint are returned in arrival order, with
    /// each event's own sequence number visible for cross-reference
    /// with [`Self::stream`].
    pub async fn assert_no_errors_since(
        &self,
        checkpoint: harness_core::Sequence,
    ) -> Result<(), DriverError> {
        // Round 2 fix #7: a stale cursor is NOT a non-failure.
        // Returning Ok(()) on CursorExpired was the fail-open defect;
        // the helper now propagates IncompleteHistory so callers
        // cannot accidentally certify "no errors" over a gapped
        // range.
        let events = match self.stream.events_since(checkpoint) {
            crate::stream::EventsSinceOutcome::Events(events) => events,
            crate::stream::EventsSinceOutcome::CursorExpired { oldest_alive } => {
                return Err(DriverError::IncompleteHistory {
                    reason: IncompleteHistoryReason::CursorExpired {
                        oldest_alive,
                        requested: checkpoint,
                    },
                });
            }
        };
        // Round 3 fix #1: `events_since(0)` uses the lenient
        // "from beginning of alive events" sentinel (cursor=0 is
        // a special-cased "give me everything alive"). With
        // bounded retention, an `assert_no_errors_since(0)` caller
        // expects the strict semantic: "the entire history since
        // seq=0 is alive." When bounded retention has dropped
        // every event at and after seq=0 (oldest_alive > 0), the
        // strict semantic demands `CursorExpired` even though
        // `events_since(0)` returned `Events`. Without this special
        // case the CursorExpired path is unreachable at
        // checkpoint=0 and the helper fail-closes only on the
        // Lagged branch.
        if checkpoint == 0 {
            let oldest_alive = self.stream.oldest_alive();
            if oldest_alive > 0 {
                return Err(DriverError::IncompleteHistory {
                    reason: IncompleteHistoryReason::CursorExpired {
                        oldest_alive,
                        requested: checkpoint,
                    },
                });
            }
        }
        // Drain any pending Lagged outcomes that overlap the
        // requested range. A lag whose range `[from, to]` is entirely
        // before `checkpoint` does not affect the range the caller
        // is asking about; a lag that overlaps or sits after
        // `checkpoint` produces an IncompleteHistory error because
        // the gapped events may have been error-tagged.
        let mut observed = Vec::new();
        for oe in events {
            if is_error_event(&oe) {
                observed.push(Arc::new(oe));
            }
        }
        if let Some((from, to)) = self.stream.pending_lag_range(checkpoint) {
            return Err(DriverError::IncompleteHistory {
                reason: IncompleteHistoryReason::Lagged { from, to },
            });
        }
        if observed.is_empty() {
            Ok(())
        } else {
            Err(DriverError::ErrorsObserved { events: observed })
        }
    }

    /// Synchronously cancel `agent`. Returns
    /// [`CancelOutcome::Requested`] when the agent was live at the
    /// moment of the call; [`CancelOutcome::AlreadyFinished`] when
    /// the agent was once live but the session observed an
    /// `AgentFinished` event for it; [`CancelOutcome::UnknownAgent`]
    /// otherwise.
    ///
    /// `request_cancel` is intentionally synchronous: cancelling is
    /// a signal flag flip on the agent's `CancellationToken`, and
    /// the caller does not wait for the agent's policy to actually
    /// exit (use [`Self::wait_for_finished`] for that).
    ///
    /// **Sync**, **borrows `&self`**. Returns a `CancelOutcome` —
    /// one of `Requested`, `UnknownAgent`, `AlreadyFinished`.
    ///
    /// Synchronous cancellation-token request acceptance: the
    /// live agent's `cancel` token is flipped and the method
    /// returns immediately. The agent observes the cancellation
    /// on its next `cx.cancel_token()` poll and exits through
    /// `Error::Cancelled(CancelReason::UserRequested)`.
    pub fn request_cancel(&self, agent: AgentId) -> CancelOutcome {
        if let Some(a) = self.harness.agent(agent) {
            a.cancel_with(CancelReason::UserRequested);
            return CancelOutcome::Requested;
        }
        let Ok(set) = self.finished_agents.lock() else {
            // Poisoned: surface as UnknownAgent so the caller does
            // not have to handle the error path for a no-op cancel.
            // The error itself is logged for post-mortem.
            tracing::error!(agent = agent.as_u64(), "request_cancel: finished_agents poisoned");
            return CancelOutcome::UnknownAgent;
        };
        if set.contains(&agent) {
            CancelOutcome::AlreadyFinished
        } else {
            CancelOutcome::UnknownAgent
        }
    }

    /// Consume the session and run the session-owned shutdown
    /// sequence.
    ///
    /// Follows the four-step protocol:
    ///
    /// 1. Flip the `shutting_down` flag so any concurrent `send` short-circuits to
    ///    [`DeliveryOutcome::ShuttingDown`].
    /// 2. Call [`Harness::shutdown_observers`] with [`SHUTDOWN_OBSERVERS_DEADLINE`] (cancels
    ///    `cancel_root`, joins observer tasks).
    /// 3. Close the session's [`EventStream`] (wakes parked `wait_for` with `WaitOutcome::Closed`).
    /// 4. Drop the session's `Arc<Harness>` (releases the broadcast sender, unblocks the consumer
    ///    task) and join the consumer task with a one-second timeout.
    ///
    /// **Async**, **consumes `self`**. Returns a [`ShutdownReport`]
    /// that surfaces every flag-bool independently so callers can
    /// distinguish "observer join missed the deadline" from
    /// "stream close ran" from "shutdown signal flipped".
    ///
    /// The session owns its own lifecycle: dropping the session
    /// cancels in-flight work and tears down the consumer task,
    /// but does NOT cancel the harness's `cancel_root`. Callers
    /// wanting a full harness shutdown should use
    /// `harness.shutdown_observers(...)` directly.
    pub async fn shutdown(mut self) -> ShutdownReport {
        // Step 1: flip the flag so any concurrent `send` short-circuits
        // to ShuttingDown via the select! race.
        self.shutting_down.store(true, Ordering::Release);

        let mut report = ShutdownReport {
            observers_joined_within_deadline: false,
            cancel_root_was_set: false,
            event_stream_closed: false,
            shutting_down_was_set: true,
        };

        // Step 2: cancel `cancel_root` and join observer tasks within
        // the deadline. `shutdown_observers` cancels as its first
        // action; the dispatch task is awaited for half the deadline
        // and any still-pending observer queues are closed before the
        // observer join starts.
        let observer_result = self.harness.shutdown_observers(SHUTDOWN_OBSERVERS_DEADLINE).await;
        report.cancel_root_was_set = true; // shutdown_observers always cancels
        report.observers_joined_within_deadline = observer_result.remaining == 0;

        // Step 3: close the event stream so any parked `wait_for`
        // wakes with WaitOutcome::Closed.
        self.stream.close();
        report.event_stream_closed = true;

        // Step 4: cancel the session-local consumer flag and notify.
        // Round 2 fix #4: this guarantees the consumer exits even
        // when an external `Arc<Harness>` clone keeps the broadcast
        // sender alive. The flag-check + notify-race inside
        // `spawn_consumer` wakes the consumer from a parked
        // `rx.recv()` so the join below completes promptly.
        self.consumer_cancel.store(true, std::sync::atomic::Ordering::Release);
        self.cancel_notify.notify_waiters();

        // Step 5: drop the session's `Arc<Harness>` so the broadcast
        // sender inside RuntimeShared drops. The consumer task's
        // `rx.recv()` then returns Closed on its next poll and the
        // task exits its loop.
        drop(self.harness);

        // Step 6: join the consumer task. With the Round 2 fix, the
        // consumer exits via the local flag (no longer via the
        // broadcast sender's drop), so the join completes within
        // a few ms even when an external `Arc<Harness>` clone is
        // still alive.
        let consumer = self.consumer.take();
        if let Some(h) = consumer {
            let _ = tokio::time::timeout(Duration::from_secs(1), h).await;
        }

        report
    }
}

/// A live driver session in TUI mode.
///
/// `TuiSession` owns the offscreen TUI runtime and exposes the full
/// TUI surface (`step`, `drain_until_quiescent`, `inject_*`, `render`,
/// `open_panel`) in addition to the shared session surface
/// (`stream`, `wait_for_*`, `sink_errors`, `shutdown`, `send`,
/// `send_text`, `request_cancel`, `assert_no_errors_since`).
///
/// Phase 5: `send` is awaited. The TUI bridge awaits the mailbox
/// directly, so TUI mode returns `DeliveryOutcome::Accepted`
/// (the previous `Bridged` fallback was removed in Round 2).
pub struct TuiSession {
    harness: Arc<Harness>,
    /// See the same field on [`HarnessSession`].
    #[allow(dead_code)]
    event_log: Arc<EventLog>,
    sink_errors: SinkErrorSink,
    consumer: Option<JoinHandle<()>>,
    stream: EventStream,
    tui: DriverTui,
    /// IDs the consumer task has observed an `AgentFinished` event
    /// for. Same purpose as on [`HarnessSession`].
    finished_agents: Arc<Mutex<HashSet<AgentId>>>,
    /// Set true when [`Self::shutdown`] runs. Same rationale and
    /// shared-Arc design as on [`HarnessSession`].
    shutting_down: Arc<AtomicBool>,
    /// Wall-clock start time captured at session build; used by
    /// [`Self::diagnose`] to populate the report's `elapsed` field.
    started_at: Instant,
    /// Layout dimensions captured at build time so [`Self::mode`]
    /// can report them without mutably borrowing the terminal.
    mode: EventMode,
    /// Round 2 fix #4: session-local consumer cancel flag and notify.
    /// See [`HarnessSession`] for the rationale.
    consumer_cancel: Arc<AtomicBool>,
    cancel_notify: Arc<tokio::sync::Notify>,
}

impl TuiSession {
    /// Borrow the session's harness.
    ///
    /// **Sync**, **borrows `&self`**. Returns `&Arc<Harness>`.
    pub fn harness(&self) -> &Arc<Harness> {
        &self.harness
    }

    /// The session's mode. TUI sessions always report the
    /// [`EventMode::WithTui`] shape they were built with.
    ///
    /// **Sync**, **borrows `&self`**. Returns the captured
    /// `EventMode` (always `WithTui { width, height }`).
    pub fn mode(&self) -> EventMode {
        self.mode
    }

    /// The session's sequenced event stream.
    ///
    /// **Sync**, **borrows `&self`**. Returns `&EventStream`. The
    /// stream's event sequence is harness-global: every event for
    /// any agent lands in one ordered stream keyed by the
    /// harness's broadcast sequence number. Per-agent filtering
    /// is the caller's job.
    pub fn stream(&self) -> &EventStream {
        &self.stream
    }

    /// Sink failures recorded during the run.
    ///
    /// **Sync**, **borrows `&self`**. Returns `Vec<SinkError>`.
    pub fn sink_errors(&self) -> Vec<SinkError> {
        self.sink_errors.snapshot()
    }

    /// Drain sink failures recorded during the run, leaving the
    /// internal buffer empty.
    ///
    /// **Sync**, **borrows `&self`**. Returns `Vec<SinkError>`
    /// containing every failure observed since the last drain.
    pub fn drain_sink_errors(&self) -> Vec<SinkError> {
        self.sink_errors.drain()
    }

    /// Wait until an [`AgentFinished`](harness_core::AgentFinished)
    /// event for `agent` is observed, or `deadline` elapses.
    /// Matching events never time out.
    ///
    /// **Async**, **borrows `&self`**. Returns
    /// `WaitOutcome<EventStreamOutcome>`.
    pub async fn wait_for_finished(
        &self,
        agent: AgentId,
        deadline: Duration,
    ) -> WaitOutcome<EventStreamOutcome> {
        self.stream.wait_for_finished(agent, deadline).await
    }

    /// Assemble a [`DriverDiagnosticReport`] for `agent`. Mirrors
    /// [`HarnessSession::diagnose`] — see that method's doc for the
    /// field semantics.
    ///
    /// **Sync**, **borrows `&self`**. Returns a
    /// [`DriverDiagnosticReport`] capturing the current session state.
    pub fn diagnose(
        &self,
        agent: AgentId,
        wait: WaitOutcome<EventStreamOutcome>,
    ) -> DriverDiagnosticReport {
        let elapsed = self.started_at.elapsed();
        let event_summary = collect_event_summary(&self.stream, agent);
        let agent_join = reconstruct_join(&self.stream, agent);
        let sink_errors = self.sink_errors.snapshot();
        DriverDiagnosticReport {
            wait_for_finished: wait,
            agent_join,
            event_summary,
            sink_errors,
            elapsed,
        }
    }

    /// Wait until a [`TurnStarted`](harness_core::TurnStarted)
    /// event for `agent` is observed, or `deadline` elapses.
    /// Matching events never time out.
    ///
    /// **Async**, **borrows `&self`**. Returns
    /// `WaitOutcome<EventStreamOutcome>`.
    pub async fn wait_for_turn(
        &self,
        agent: AgentId,
        deadline: Duration,
    ) -> WaitOutcome<EventStreamOutcome> {
        self.stream.wait_for_turn(agent, deadline).await
    }

    /// Wait until an event of the supplied kind is observed, or
    /// `deadline` elapses.
    ///
    /// **Async**, **borrows `&self`**. Returns
    /// `WaitOutcome<EventStreamOutcome>`.
    pub async fn wait_for_event_of_kind(
        &self,
        kind: &str,
        deadline: Duration,
    ) -> WaitOutcome<EventStreamOutcome> {
        self.stream.wait_for_event_of_kind(kind, deadline).await
    }

    /// Awaited delivery of `content` to `agent`'s inbox.
    ///
    /// Round 2 fix #2: TUI mode awaits the mailbox directly via
    /// `frontend_tui::HarnessBridge::send_awaited` and returns
    /// `DeliveryOutcome::Accepted` on success. The previous Phase 5
    /// `Bridged` fallback has been removed; both modes now satisfy
    /// the locked mailbox-acceptance contract.
    ///
    /// `UnknownAgent`, `MailboxClosed`, and `ShuttingDown` outcomes
    /// are identical for both modes; the harness's live-map and
    /// inbox closures are observable independently of the bridge
    /// path.
    ///
    /// **Async**, **borrows `&self`**. Returns
    /// `Result<DeliveryOutcome, ActionError>`.
    ///
    /// Awaited mailbox acceptance across both modes: TUI awaits
    /// the mailbox directly via
    /// `frontend_tui::HarnessBridge::send_awaited` and returns
    /// `DeliveryOutcome::Accepted` on success; the previous
    /// `Bridged` fallback has been removed. Both modes now satisfy
    /// the awaited-mailbox-acceptance contract.
    /// typed `Bridged` outcome documents that the call handed off to
    /// the bridge and stopped waiting. A future phase may upgrade the
    /// bridge so this method returns [`DeliveryOutcome::Accepted`]
    /// instead.
    ///
    /// `UnknownAgent` is identical to the harness-only view; the
    /// harness's live-map closure is observable independently of the
    /// bridge path. `MailboxClosed` is unreachable on the TUI path
    /// today because the bridge enqueue is synchronous and does not
    /// surface inbox state.
    ///
    /// [`DeliveryOutcome::ShuttingDown`] is returned when the
    /// session has begun shutting down — same precedence rule as
    /// [`HarnessSession::send`]. The TUI bridge enqueue is
    /// synchronous so no `tokio::select!` race is needed; the flag
    /// check at the top is sufficient.
    pub async fn send(
        &self,
        agent: AgentId,
        content: Content,
    ) -> Result<DeliveryOutcome, ActionError> {
        if self.shutting_down.load(Ordering::Acquire) {
            return Ok(DeliveryOutcome::ShuttingDown);
        }
        if self.harness.agent(agent).is_none() {
            return Ok(DeliveryOutcome::UnknownAgent);
        }
        // Round 2 fix #2: the TUI bridge now awaits the mailbox
        // directly via [`frontend_tui::HarnessBridge::send_awaited`].
        // The typed outcome is identical to the harness-only view
        // (Accepted on mailbox push, MailboxClosed on inbox
        // closure), so the locked mailbox-acceptance contract is
        // uniform across both modes.
        match self.tui.runtime.bridge().send_awaited(agent, content).await {
            Ok(()) => Ok(DeliveryOutcome::Accepted),
            Err(_) => Ok(DeliveryOutcome::MailboxClosed),
        }
    }

    /// Convenience wrapper around [`Self::send`] for plain-text
    /// payloads.
    ///
    /// Constructs a one-block [`Content`] containing exactly one
    /// [`harness_core::Text`] block and forwards to [`Self::send`].
    /// In TUI mode the resulting `send` returns
    /// `DeliveryOutcome::Accepted` once the awaited mailbox push
    /// completes (Round 2 fix #2).
    ///
    /// **Async**, **borrows `&self`**.
    pub async fn send_text(
        &self,
        agent: AgentId,
        text: &str,
    ) -> Result<DeliveryOutcome, ActionError> {
        let content: Content = vec![Box::new(harness_core::Text { text: text.to_string() })];
        self.send(agent, content).await
    }

    /// Assert that no error-tagged event was observed on the
    /// session's stream since `checkpoint`.
    ///
    /// Identical to [`HarnessSession::assert_no_errors_since`];
    /// TUI-mode `assert_no_errors_since` reads the same stream and
    /// classifies the same narrow event set.
    ///
    /// **Fail-closed on incomplete history.** See
    /// [`HarnessSession::assert_no_errors_since`] for the full
    /// contract; the TUI view shares the same `IncompleteHistory`
    /// error path under Round 2 fix #7.
    ///
    /// **Async**, **borrows `&self`**.
    pub async fn assert_no_errors_since(
        &self,
        checkpoint: harness_core::Sequence,
    ) -> Result<(), DriverError> {
        let events = match self.stream.events_since(checkpoint) {
            crate::stream::EventsSinceOutcome::Events(events) => events,
            crate::stream::EventsSinceOutcome::CursorExpired { oldest_alive } => {
                return Err(DriverError::IncompleteHistory {
                    reason: IncompleteHistoryReason::CursorExpired {
                        oldest_alive,
                        requested: checkpoint,
                    },
                });
            }
        };
        // Round 3 fix #1: see HarnessSession::assert_no_errors_since
        // for the rationale. The TUI view must match the
        // harness-only view's fail-closed behavior so callers can
        // use either projection interchangeably.
        if checkpoint == 0 {
            let oldest_alive = self.stream.oldest_alive();
            if oldest_alive > 0 {
                return Err(DriverError::IncompleteHistory {
                    reason: IncompleteHistoryReason::CursorExpired {
                        oldest_alive,
                        requested: checkpoint,
                    },
                });
            }
        }
        let mut observed = Vec::new();
        for oe in events {
            if is_error_event(&oe) {
                observed.push(Arc::new(oe));
            }
        }
        if let Some((from, to)) = self.stream.pending_lag_range(checkpoint) {
            return Err(DriverError::IncompleteHistory {
                reason: IncompleteHistoryReason::Lagged { from, to },
            });
        }
        if observed.is_empty() {
            Ok(())
        } else {
            Err(DriverError::ErrorsObserved { events: observed })
        }
    }

    /// Synchronously cancel `agent`. Same contract as
    /// [`HarnessSession::request_cancel`]. TUI mode routes the
    /// cancel through the bridge's `HarnessBridge::cancel` rather
    /// than the harness's [`harness_core::AgentRef::cancel`] directly; the typed
    /// outcome is identical because the bridge drain eventually calls
    /// `AgentRef::cancel` on the live agent.
    ///
    /// **Sync**, **borrows `&self`**. Returns a `CancelOutcome` —
    /// one of `Requested`, `UnknownAgent`, `AlreadyFinished`.
    ///
    /// Synchronous cancellation-token request acceptance: the
    /// live agent's `cancel` token is flipped and the method
    /// returns immediately. The agent observes the cancellation
    /// on its next `cx.cancel_token()` poll and exits through
    /// `Error::Cancelled(CancelReason::UserRequested)`.
    pub fn request_cancel(&self, agent: AgentId) -> CancelOutcome {
        if let Some(a) = self.harness.agent(agent) {
            a.cancel_with(CancelReason::UserRequested);
            return CancelOutcome::Requested;
        }
        let Ok(set) = self.finished_agents.lock() else {
            tracing::error!(agent = agent.as_u64(), "request_cancel: finished_agents poisoned");
            return CancelOutcome::UnknownAgent;
        };
        if set.contains(&agent) {
            CancelOutcome::AlreadyFinished
        } else {
            CancelOutcome::UnknownAgent
        }
    }

    /// Drive the TUI runtime one step. The harness broadcast is
    /// drained into `pending_harness` first; the runtime's
    /// `step_one` processes one event; commands are committed; a
    /// draw fires when the runtime reports a change.
    ///
    /// Returns `Result<StepOutcome, StepError>` for shape symmetry
    /// with [`Self::drain_until_quiescent`]. The only failure path is the
    /// terminal draw: a [`StepError::Io`] surfaces when
    /// `tui.terminal.draw(...)` fails (production terminals can
    /// report I/O errors in pathological cases; the offscreen
    /// `TestBackend` used in tests does not).
    ///
    /// **TUI broadcast lag (Round 2 fix #5).** The TUI receiver is
    /// polled only by [`Self::step`], so when it overflows the
    /// previous implementation dropped the gap with
    /// `while let Ok(observed) = ...` — silently swallowing the
    /// `Lagged(_)` error and presenting an inconsistent UI view.
    /// The fix detects `Lagged(n)` explicitly and surfaces it as a
    /// `Lagged { from, to }` outcome that callers can observe.
    /// The session's consumer task on `EventStream` is a separate
    /// receiver; the TUI receiver's lag is independent of it.
    ///
    /// **Sync**, **borrows `&mut self`**. Returns
    /// `Result<StepOutcome, StepError>` — `Err` is reserved for
    /// `StepError::Io` (terminal draw failure) under real-backend
    /// configuration; the test backend is infallible.
    pub fn step(&mut self) -> Result<StepOutcome, StepError> {
        use frontend_tui::test_seam;
        let tui = &mut self.tui;
        // Round 2 fix #5: drain the TUI receiver and explicitly
        // match `Lagged(_)` instead of swallowing it via
        // `while let Ok(...)`. The anchor for the lag range is
        // tracked in `tui_rx_last_seq` (initialised to `None` so
        // the first lag reports the bus's first skipped seq).
        let mut lag: Option<(harness_core::Sequence, harness_core::Sequence)> = None;
        loop {
            match tui.harness_rx.try_recv() {
                Ok(observed) => {
                    let seq = observed.sequence;
                    tui.runtime.inject_harness(observed.event.clone());
                    tui.tui_rx_last_seq = Some(seq);
                }
                Err(tokio::sync::broadcast::error::TryRecvError::Lagged(missed)) => {
                    // Round 3 fix #2: `tui_rx_last_seq` is
                    // `Option<Sequence>` so we can distinguish
                    // "no envelope yet" from "last received was
                    // seq 0". The `None` branch reports the
                    // bus-origin range `[0, missed - 1]`; the
                    // `Some(seq)` branch reports `[seq + 1,
                    // seq + missed]`. The previous `unwrap_or(0)`
                    // conflated those cases and was off by one
                    // in the initial-receiver case.
                    let (from, to) = match tui.tui_rx_last_seq {
                        Some(anchor) => (anchor.saturating_add(1), anchor.saturating_add(missed)),
                        None => (0, missed.saturating_sub(1)),
                    };
                    lag = Some((from, to));
                }
                Err(tokio::sync::broadcast::error::TryRecvError::Empty)
                | Err(tokio::sync::broadcast::error::TryRecvError::Closed) => break,
            }
        }
        if let Some((from, to)) = lag {
            tui.tui_lagged_observation = Some((from, to));
        }

        let inner = tui.runtime.step_one();
        tui.runtime.commit_commands();

        if inner == test_seam::StepOutcome::Drew || tui.runtime.dirty() {
            let area = tui.terminal.get_frame().area();
            let placed = test_seam::compute_layout(&tui.runtime, area);
            let runtime_ref = &mut tui.runtime;
            tui.terminal.draw(|f| {
                for p in &placed {
                    if let Some(entry) = runtime_ref.panels_mut().get_mut(&p.id) {
                        entry.panel.draw(f, p.area, p.focused);
                    }
                }
            })?;
            runtime_ref.clear_dirty();
        }

        Ok(match inner {
            test_seam::StepOutcome::Quit => StepOutcome::Quit,
            test_seam::StepOutcome::Drew => StepOutcome::Drew,
            test_seam::StepOutcome::NoOp => StepOutcome::NoOp,
        })
    }

    /// Drain until the runtime reaches a quiescent state. Returns
    /// `Ok(StepOutcome)` when the runtime reports `NoOp` within
    /// `step_cap` iterations. Returns
    /// `Err(StepError::CapExceeded { cap })` when the cap is
    /// exceeded; the runtime is still running in that case (callers
    /// may shut it down or set a larger cap and resume). I/O
    /// failures from [`Self::step`] propagate as `Err(StepError::Io)`.
    ///
    /// **Async**, **borrows `&mut self`**. Returns
    /// `Result<StepOutcome, StepError>` — the `Err` arm carries
    /// `StepError::CapExceeded { cap }` or `StepError::Io`. The
    /// async signature lets the runtime yield between iterations
    /// without monopolising the executor.
    pub async fn drain_until_quiescent(&mut self) -> Result<StepOutcome, StepError> {
        let cap = self.tui.step_cap;
        let mut count: usize = 0;
        loop {
            if count >= cap {
                return Err(StepError::CapExceeded { cap });
            }
            tokio::task::yield_now().await;
            let outcome = self.step()?;
            count += 1;
            if outcome == StepOutcome::NoOp {
                return Ok(outcome);
            }
        }
    }

    /// Queue a synthetic input event for the next [`Self::step`].
    ///
    /// **Sync**, **borrows `&mut self`**. The event drains during
    /// the next [`Self::step`] call.
    pub fn inject_input(&mut self, ev: InputEvent) {
        self.tui.runtime.inject_input(ev);
    }

    /// Queue a synthetic key event for the next [`Self::step`].
    /// Modifier bits are `KeyModifiers::NONE`.
    ///
    /// **Sync**, **borrows `&mut self`**.
    pub fn inject_key(&mut self, code: KeyCode) {
        self.inject_input(InputEvent::Key(KeyEvent::new(code, KeyModifiers::NONE)));
    }

    /// Queue a synthetic paste event for the next [`Self::step`].
    ///
    /// **Sync**, **borrows `&mut self`**.
    pub fn inject_text(&mut self, s: String) {
        self.inject_input(InputEvent::Paste(s));
    }

    /// Inject a synthetic harness event for the next [`Self::step`].
    /// Mirrors the `test_seam::Runtime::inject_harness` extension
    /// point but is reachable through the public [`TuiSession`]
    /// surface so external integration tests (in
    /// `harness-driver/tests/`) do not need to fish through
    /// `cx.runtime` from inside a panel.
    ///
    /// **Sync**, **borrows `&mut self`**.
    pub fn inject_harness(&mut self, ev: Arc<dyn harness_core::Event>) {
        self.tui.runtime.inject_harness(ev);
    }

    /// Open a panel on the TUI runtime and return its id.
    ///
    /// **Sync**, **borrows `&mut self`**. Returns a `PanelId` the
    /// caller can use to focus, close, or inspect the panel.
    pub fn open_panel(&mut self, panel: Box<dyn Panel>) -> PanelId {
        self.tui.runtime.open_panel(panel)
    }

    /// Snapshot the offscreen `TestBackend` buffer and serialize to
    /// text. Each row is one line, cells are joined with no
    /// separator, trailing whitespace rows are trimmed.
    ///
    /// **Sync**, **borrows `&self`**. Returns a `String` containing
    /// the serialised framebuffer; trailing empty rows are dropped
    /// so the output is suitable for inclusion in test
    /// assertions.
    pub fn render(&self) -> String {
        let buffer = self.tui.terminal.backend().buffer().clone();
        let area = buffer.area;
        let mut lines: Vec<String> = Vec::with_capacity(area.height as usize);
        for y in area.y..area.y + area.height {
            let mut line = String::with_capacity(area.width as usize);
            for x in area.x..area.x + area.width {
                let cell = &buffer[(x, y)];
                line.push_str(cell.symbol());
            }
            lines.push(line);
        }
        while lines.last().is_some_and(|s| s.trim().is_empty()) {
            lines.pop();
        }
        lines.join("\n")
    }

    /// Override the cap used by [`Self::drain_until_quiescent`]. Tests
    /// that exercise the [`StepError::CapExceeded`] branch pass a
    /// tight cap; production callers leave the default in place.
    ///
    /// **Sync**, **borrows `&mut self`**.
    pub fn set_step_cap(&mut self, cap: usize) {
        self.tui.step_cap = cap;
    }

    /// Read the current cap used by [`Self::drain_until_quiescent`].
    ///
    /// **Sync**, **borrows `&self`**. Returns the configured `usize`.
    pub fn step_cap(&self) -> usize {
        self.tui.step_cap
    }

    /// Return a cloneable handle that can stop the TUI event loop
    /// from outside the session.
    ///
    /// Mirrors [`frontend_tui::Tui::quit_handle`]: the returned
    /// [`frontend_tui::QuitHandle`] can be passed to another task or
    /// stored for later shutdown. Calling its
    /// [`frontend_tui::QuitHandle::quit`] is idempotent; the next
    /// [`Self::step`] observes the cancellation and returns
    /// [`StepOutcome::Quit`].
    ///
    /// **Sync**, **borrows `&self`**. Returns
    /// [`frontend_tui::QuitHandle`].
    pub fn quit_handle(&self) -> QuitHandle {
        self.tui.runtime.quit_handle()
    }

    /// Take the most recent TUI receiver `Lagged { from, to }`
    /// observation surfaced by [`Self::step`], clearing the field.
    ///
    /// Round 2 fix #5: the TUI receiver is polled only by
    /// [`Self::step`] and is independent of the canonical session
    /// `EventStream`. When the TUI receiver overflows (the harness's
    /// broadcast channel has capacity 1024; the TUI receiver lags
    /// when a burst of harness events fills the gap while
    /// `step()` is not running), the gap is now surfaced here so
    /// callers can observe TUI-side losses that the canonical
    /// stream did not see.
    ///
    /// **Sync**, **borrows `&mut self`**. Returns `Some((from, to))`
    /// if the most recent `step()` observed a lag; `None` otherwise.
    pub fn take_tui_lag_observation(
        &mut self,
    ) -> Option<(harness_core::Sequence, harness_core::Sequence)> {
        self.tui.tui_lagged_observation.take()
    }

    /// Consume the session and run the session-owned shutdown
    /// sequence.
    ///
    /// Follows the six-step protocol:
    ///
    /// 1. Flip the `shutting_down` flag so concurrent `send` calls resolve with
    ///    [`DeliveryOutcome::ShuttingDown`].
    /// 2. Drop the TUI runtime (releases the bridge channel; the TUI tasks exit on their own).
    /// 3. Call [`Harness::shutdown_observers`] with [`SHUTDOWN_OBSERVERS_DEADLINE`] (cancels
    ///    `cancel_root`, joins observer tasks).
    /// 4. Close the session's [`EventStream`] (wakes parked `wait_for` with `WaitOutcome::Closed`).
    /// 5. Drop the session's `Arc<Harness>` (releases the broadcast sender, unblocks the consumer
    ///    task) and join the consumer task with a one-second timeout.
    ///
    /// **Async**, **consumes `self`**. Returns a [`ShutdownReport`]
    /// that surfaces every flag-bool independently so callers can
    /// distinguish "observer join missed the deadline" from
    /// "stream close ran" from "shutdown signal flipped".
    ///
    /// The session owns its own lifecycle: dropping the session
    /// cancels in-flight work and tears down the consumer task,
    /// but does NOT cancel the harness's `cancel_root`. Callers
    /// wanting a full harness shutdown should use
    /// `harness.shutdown_observers(...)` directly.
    pub async fn shutdown(mut self) -> ShutdownReport {
        // Step 1: flip the flag so concurrent `send` short-circuits
        // to ShuttingDown.
        self.shutting_down.store(true, Ordering::Release);

        let mut report = ShutdownReport {
            observers_joined_within_deadline: false,
            cancel_root_was_set: false,
            event_stream_closed: false,
            shutting_down_was_set: true,
        };

        // Step 2: drop the TUI runtime. The bridge drain inside the
        // runtime closes when the runtime drops; the TUI tasks
        // exit on their own.
        drop(self.tui);

        // Step 3: cancel `cancel_root` and join observer tasks. Same
        // rationale as on [`HarnessSession::shutdown`].
        let observer_result = self.harness.shutdown_observers(SHUTDOWN_OBSERVERS_DEADLINE).await;
        report.cancel_root_was_set = true;
        report.observers_joined_within_deadline = observer_result.remaining == 0;

        // Step 4: close the event stream.
        self.stream.close();
        report.event_stream_closed = true;

        // Step 5: cancel the session-local consumer flag and notify.
        // Round 2 fix #4: this guarantees the consumer exits even
        // when an external `Arc<Harness>` clone keeps the broadcast
        // sender alive.
        self.consumer_cancel.store(true, std::sync::atomic::Ordering::Release);
        self.cancel_notify.notify_waiters();

        // Step 6: drop the harness so the broadcast sender drops,
        // unblocking the consumer task.
        drop(self.harness);

        // Step 7: join the consumer task with a brief timeout. With
        // the Round 2 fix the consumer exits via the local flag
        // (no longer via the broadcast sender's drop), so the join
        // completes within a few ms even when an external
        // `Arc<Harness>` clone is still alive.
        let consumer = self.consumer.take();
        if let Some(h) = consumer {
            let _ = tokio::time::timeout(Duration::from_secs(1), h).await;
        }

        report
    }
}

/// Driver namespace entry points. The returned [`DriverSessionBuilder`]
/// produces a [`BuiltSession`] via [`DriverSessionBuilder::try_build`].
pub struct DriverSession;

impl DriverSession {
    /// Begin a session builder from a [`HarnessBuilder`].
    ///
    /// **Sync**, **consumes `harness_builder`**. Returns a
    /// [`DriverSessionBuilder`] with default mode (harness-only),
    /// default retention (bounded, capacity 256), and environment
    /// lookup disabled. The builder can be configured with chained
    /// `mode(...)` / `with_event_destination(...)` calls before
    /// `try_build()`.
    pub fn builder(harness_builder: HarnessBuilder) -> DriverSessionBuilder {
        DriverSessionBuilder::new(harness_builder)
    }

    /// Begin a session builder from a pre-built harness.
    ///
    /// Round 2 fix #3: this now returns an [`AttachedSessionBuilder`]
    /// (the non-owning attach type) instead of a
    /// `DriverSessionBuilder`. The returned builder produces an
    /// [`AttachedSession`] whose `close(self)` cancels only the
    /// consumer + stream, NOT the shared harness.
    ///
    /// **Sync**, **consumes `harness` (wrapped in `Arc`)**.
    pub fn from_harness(harness: Arc<Harness>) -> AttachedSessionBuilder {
        DriverSessionBuilder::attach(harness)
    }
}

#[cfg(doc)]
#[allow(unused_imports)]
use crate as _neg_compile_imports;
