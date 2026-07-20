//! The driver session owns the harness, observer tasks, event stream,
//! and shutdown lifecycle.
//!
//! Construction goes through [`DriverSession::builder`], which returns
//! a [`DriverSessionBuilder`]. The builder consumes a [`HarnessBuilder`]
//! (or accepts a pre-built [`Arc<Harness>`] via
//! [`DriverSessionBuilder::attach`]) and installs an internal
//! [`EventLogObserver`] into the harness before calling
//! `try_build`. Callers cannot mismatch an observer and a log because
//! they never construct either.
//!
//! Configuration is validated at build time:
//!
//! - `mode(HarnessOnly)` + `with_panel(...)` is rejected with
//!   [`ConfigError::IncompatibleConfig`].
//! - An env-var value that is set but unrecognised is rejected with
//!   [`ConfigError::InvalidValue`] from `build()` / `try_build()`
//!   when [`EnvironmentSource::Enabled`] is in effect. There is no
//!   silent fallback to a default.
//!
//! # Phase 4.5 type-state surface
//!
//! `DriverSessionBuilder::try_build` returns a [`BuiltSession`] sum
//! type. Callers project onto a typed view:
//!
//! - [`BuiltSession::into_harness`] -> [`HarnessSession`]
//!   for harness-only mode.
//! - [`BuiltSession::into_tui`] -> [`TuiSession`] for TUI mode.
//!
//! Each typed view exposes only the methods that make sense for its
//! mode. Calling a TUI-only method (`step`, `step_until_idle`,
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

use anyhow::Context;
use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use crossterm::event::KeyModifiers;
use frontend_tui::InputEvent;
use frontend_tui::Panel;
use frontend_tui::PanelId;
use harness_core::AgentId;
use harness_core::Content;
use harness_core::Harness;
use harness_core::HarnessBuilder;
use harness_core::ObservedEvent;
use harness_core::event_envelope::EventStreamOutcome;
use harness_core::event_bus::Observer;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use tokio::task::JoinHandle;
use tracing::Level;

use crate::actions::ActionError;
use crate::actions::CancelOutcome;
use crate::actions::DeliveryOutcome;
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
use crate::tracing_capture::LogRecord;
use crate::tracing_capture::TracingCapture;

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
/// `HARNESS_DRIVER_EVENTS` or `HARNESS_DRIVER_LOG`. `Enabled` reads
/// them; an env-var value that is set but unrecognised is surfaced as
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
    tracing_destination: Option<LogDestination>,
    tracing_level: Option<Level>,
    plugins: Vec<Box<dyn frontend_tui::Plugin>>,
    panels: Vec<Box<dyn frontend_tui::Panel>>,
}

impl DriverSessionBuilder {
    /// Begin building a session. `harness_builder` is consumed; the
    /// session installs its internal observer into the builder before
    /// constructing the harness so the harness's broadcast and the
    /// session's event stream are wired up together.
    pub fn new(harness_builder: HarnessBuilder) -> Self {
        Self {
            harness_builder: Some(harness_builder),
            harness: None,
            mode: EventMode::HarnessOnly,
            retention: RetentionPolicy::default(),
            environment_source: EnvironmentSource::default(),
            event_destination: None,
            tracing_destination: None,
            tracing_level: None,
            plugins: Vec::new(),
            panels: Vec::new(),
        }
    }

    /// Advanced: attach the session to an already-built harness. The
    /// caller is responsible for any observers attached to that
    /// harness -- this session installs its own internal observer on
    /// top of whatever the harness already has, so duplicate observer
    /// entries are the caller's concern. The session's
    /// [`EventLog`](crate::events::EventLog) is private to this
    /// session; harness events flow into the session's
    /// [`EventStream`] via the broadcast subscription.
    pub fn attach(harness: Arc<Harness>) -> Self {
        Self {
            harness_builder: None,
            harness: Some(harness),
            mode: EventMode::HarnessOnly,
            retention: RetentionPolicy::default(),
            environment_source: EnvironmentSource::default(),
            event_destination: None,
            tracing_destination: None,
            tracing_level: None,
            plugins: Vec::new(),
            panels: Vec::new(),
        }
    }

    pub fn mode(mut self, mode: EventMode) -> Self {
        self.mode = mode;
        self
    }

    pub fn event_retention(mut self, retention: RetentionPolicy) -> Self {
        self.retention = retention;
        self
    }

    pub fn environment_source(mut self, source: EnvironmentSource) -> Self {
        self.environment_source = source;
        self
    }

    /// Override the event destination for the session. Disables env
    /// lookup regardless of [`Self::environment_source`].
    pub fn with_event_destination(mut self, dest: LogDestination) -> Self {
        self.event_destination = Some(dest);
        self
    }

    pub fn with_tracing_destination(mut self, dest: LogDestination) -> Self {
        self.tracing_destination = Some(dest);
        self
    }

    pub fn with_tracing(mut self, level: Level) -> Self {
        self.tracing_level = Some(level);
        self
    }

    pub fn with_plugin(mut self, p: Box<dyn frontend_tui::Plugin>) -> Self {
        self.plugins.push(p);
        self
    }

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

    fn resolve_tracing_destination(&self) -> Result<LogDestination, ConfigError> {
        if let Some(d) = &self.tracing_destination {
            return Ok(d.clone());
        }
        if matches!(self.environment_source, EnvironmentSource::Enabled) {
            if let Some(d) = LogDestination::from_env("HARNESS_DRIVER_LOG")? {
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
    pub fn build(self) -> BuiltSession {
        match self.try_build() {
            Ok(s) => s,
            Err(e) => panic!(
                "DriverSessionBuilder::build: {e}. Use try_build for typed error handling."
            ),
        }
    }

    /// Build the session, surfacing any configuration error as a
    /// typed [`ConfigError`]. Returns a [`BuiltSession`] sum type;
    /// callers project onto a typed view via [`BuiltSession::into_harness`]
    /// or [`BuiltSession::into_tui`].
    pub fn try_build(self) -> Result<BuiltSession, ConfigError> {
        self.validate()?;
        let event_dest = self.resolve_event_destination()?;
        let tracing_dest = self.resolve_tracing_destination()?;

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
        // 1. HarnessBuilder was supplied: install our internal
        //    observer into the builder so events flow into the
        //    session's log destination; then call `try_build`.
        // 2. Pre-built harness via `attach`: caller-owned harness; we
        //    do not mutate it. The session's stream still subscribes
        //    to the broadcast but the session's log is a private
        //    observer that nothing feeds.
        let harness = if let Some(hb) = self.harness_builder {
            let observer: Arc<dyn Observer> = Arc::new(EventLogObserver::new(event_log.clone()));
            let built = hb.observer(observer).try_build().map_err(|e| ConfigError::HarnessBuild(e.to_string()))?;
            Arc::new(built)
        } else {
            self.harness
                .expect("DriverSessionBuilder requires either a HarnessBuilder or an attached Arc<Harness>")
        };

        // Subscribe BEFORE spawning the consumer task. This narrows
        // the window where the bus could dispatch events without a
        // subscriber; in practice no events are dispatched until
        // `harness.spawn(...)` is called explicitly.
        let rx = harness.subscribe();
        let stream = match self.retention {
            RetentionPolicy::Bounded(cap) => EventStream::new(cap),
            RetentionPolicy::Unbounded => EventStream::unbounded(),
        };
        // The finished-agent set powers `request_cancel`'s
        // `AlreadyFinished` distinction. The consumer task appends
        // every observed `AgentFinished` id; `request_cancel` reads
        // the set to distinguish "never spawned" from "finished
        // earlier in this session". Phase 5 introduces the set; Phase
        // 6 (session-owned shutdown) reuses it to decide whether an
        // in-flight `send` should resolve with `ShuttingDown`.
        let finished_agents: Arc<Mutex<HashSet<AgentId>>> =
            Arc::new(Mutex::new(HashSet::new()));
        let consumer = spawn_consumer(rx, stream.clone(), finished_agents.clone());

        let tracing_capture = match self.tracing_level {
            Some(level) => {
                let capture = TracingCapture::install(level, tracing_dest)
                    .map_err(|e| ConfigError::HarnessBuild(e.to_string()))?;
                Some(capture)
            }
            None => None,
        };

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
                    tracing_capture,
                    consumer: Some(consumer),
                    stream,
                    finished_agents,
                    shutting_down,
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
                    tracing_capture,
                    consumer: Some(consumer),
                    stream,
                    tui,
                    finished_agents,
                    shutting_down,
                    mode: EventMode::WithTui { width, height },
                };
                Ok(BuiltSession::WithTui(Box::new(session)))
            }
        }
    }
}

fn spawn_consumer(
    mut rx: tokio::sync::broadcast::Receiver<Arc<ObservedEvent>>,
    stream: EventStream,
    finished_agents: Arc<Mutex<HashSet<AgentId>>>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut last_seq: harness_core::Sequence = 0;
        loop {
            match rx.recv().await {
                Ok(observed) => {
                    last_seq = observed.sequence;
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
                    stream.push(observed);
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(missed)) => {
                    stream.report_lagged(last_seq, missed);
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                    stream.close();
                    break;
                }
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
/// let built: BuiltSession = DriverSession::builder(Harness::builder())
///     .try_build()?;
/// let mut tui = built.into_tui()?;
/// let outcome: StepOutcome = tui.step()?;
/// # let _ = outcome;
/// # Ok(())
/// # }
/// ```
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
    pub fn harness(&self) -> &Arc<Harness> {
        match self {
            Self::HarnessOnly(s) => s.harness(),
            Self::WithTui(s) => s.harness(),
        }
    }

    /// The session's mode (set at build time).
    pub fn mode(&self) -> EventMode {
        match self {
            Self::HarnessOnly(_) => EventMode::HarnessOnly,
            Self::WithTui(s) => s.mode(),
        }
    }

    /// The session's sequenced event stream.
    pub fn stream(&self) -> &EventStream {
        match self {
            Self::HarnessOnly(s) => s.stream(),
            Self::WithTui(s) => s.stream(),
        }
    }

    /// Sink failures recorded during the run. Phase 3 surfaces every
    /// `io::Error` from `LogDestination::write_line` here in addition
    /// to logging `tracing::warn!`.
    pub fn sink_errors(&self) -> Vec<SinkError> {
        match self {
            Self::HarnessOnly(s) => s.sink_errors(),
            Self::WithTui(s) => s.sink_errors(),
        }
    }

    /// Drain sink failures recorded during the run, leaving the
    /// buffer empty. Equivalent to [`Self::sink_errors`] followed by
    /// clearing the buffer.
    pub fn drain_sink_errors(&self) -> Vec<SinkError> {
        match self {
            Self::HarnessOnly(s) => s.drain_sink_errors(),
            Self::WithTui(s) => s.drain_sink_errors(),
        }
    }

    /// Snapshot of captured tracing records.
    pub fn tracing_logs(&self) -> Vec<LogRecord> {
        match self {
            Self::HarnessOnly(s) => s.tracing_logs(),
            Self::WithTui(s) => s.tracing_logs(),
        }
    }

    /// Wait until an [`AgentFinished`](harness_core::AgentFinished)
    /// event for `agent` is observed, or the deadline elapses.
    /// Matching events never time out. Phase 4 replaces the bespoke
    /// `wait_for_finished` helpers that the Phase 2.6 test files
    /// introduced.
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
    /// [`DeliveryOutcome::Accepted`] once the mailbox has accepted
    /// the signal; in TUI mode `send` routes through the existing
    /// fire-and-forget TUI bridge and returns
    /// [`DeliveryOutcome::Bridged`]. Both views share the same
    /// `Result<DeliveryOutcome, ActionError>` shape; the user's
    /// choice of view determines the runtime path.
    ///
    /// `UnknownAgent` and `MailboxClosed` outcomes are identical for
    /// both modes; the harness's live-map and inbox closures are
    /// observable independently of the bridge path.
    ///
    /// [`DeliveryOutcome::ShuttingDown`] is produced for any
    /// `send` call whose session has begun shutting down — the flag
    /// check at the top of each variant's `send` short-circuits
    /// before the live-map or mailbox is consulted.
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
    /// [`CancelOutcome::Requested`] when the agent was live at the
    /// moment of the call; [`CancelOutcome::AlreadyFinished`] when
    /// the agent was once live but the session observed an
    /// `AgentFinished` event for it; [`CancelOutcome::UnknownAgent`]
    /// otherwise. Both views share the same `CancelOutcome` shape;
    /// the cancellation itself targets the agent's
    /// [`CancellationToken`] via the harness's [`AgentRef::cancel`].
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
    /// 1. Flip the `shutting_down` flag so concurrent `send` calls
    ///    resolve with [`DeliveryOutcome::ShuttingDown`].
    /// 2. Drop the TUI runtime (TUI mode) — releases the bridge
    ///    channel.
    /// 3. Call [`Harness::shutdown_observers`] with a deadline
    ///    (cancels `cancel_root`, joins observer tasks).
    /// 4. Close the event stream (wakes parked `wait_for` with
    ///    `WaitOutcome::Closed`).
    /// 5. Drop the harness's `Arc<Harness>` (releases the broadcast
    ///    sender, unblocks the session's consumer task) and join the
    ///    consumer task with a brief timeout.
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
    pub fn into_harness(self) -> Result<HarnessSession, StepError> {
        match self {
            Self::HarnessOnly(s) => Ok(s),
            Self::WithTui(_) => Err(StepError::NoPanel),
        }
    }

    /// Consume the session and yield the typed TUI view. Returns
    /// `Err(StepError::NoPanel)` if the session was built in
    /// harness-only mode (use [`Self::into_harness`] instead).
    pub fn into_tui(self) -> Result<TuiSession, StepError> {
        match self {
            Self::HarnessOnly(_) => Err(StepError::NoPanel),
            Self::WithTui(s) => Ok(*s),
        }
    }

    /// Non-consuming borrow of the harness-only view.
    pub fn as_harness(&self) -> Option<&HarnessSession> {
        match self {
            Self::HarnessOnly(s) => Some(s),
            Self::WithTui(_) => None,
        }
    }

    /// Non-consuming borrow of the TUI view.
    pub fn as_tui(&self) -> Option<&TuiSession> {
        match self {
            Self::HarnessOnly(_) => None,
            Self::WithTui(s) => Some(s),
        }
    }
}

/// A live driver session in harness-only mode.
///
/// `HarnessSession` exposes the shared session surface (`stream`,
/// `wait_for_*`, `sink_errors`, `shutdown`, `send`,
/// `request_cancel`) and **does not** carry the TUI-loop methods
/// (`step`, `step_until_idle`, `inject_*`, `render`, `open_panel`).
/// Calling any of those is a **compile error** — the type-state split
/// makes the harness-only vs. TUI-mode contract a static fact.
///
/// Phase 5 reshapes the action surface: `send` is async and awaits
/// the mailbox push (`DeliveryOutcome::Accepted`); `request_cancel`
/// is sync and reports whether a live agent was resolved
/// (`CancelOutcome::{Requested, UnknownAgent, AlreadyFinished}`).
/// The previous fire-and-forget bridge (`BridgeCommand` over an
/// unbounded `mpsc`) is deleted.
pub struct HarnessSession {
    harness: Arc<Harness>,
    /// Retained only to keep the destination-writing observer
    /// installed. Phase 4 removed the `events()` accessor that
    /// drained the in-memory buffer; the field is preserved so the
    /// `SinkError` reporting for `with_event_destination(Stdout /
    /// Stderr | File(...))` continues to function. A follow-up phase
    /// may remove the in-memory deque from `EventLog` entirely.
    #[allow(dead_code)]
    event_log: Arc<EventLog>,
    sink_errors: SinkErrorSink,
    tracing_capture: Option<TracingCapture>,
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
}

impl HarnessSession {
    pub fn harness(&self) -> &Arc<Harness> {
        &self.harness
    }

    pub fn mode(&self) -> EventMode {
        EventMode::HarnessOnly
    }

    pub fn stream(&self) -> &EventStream {
        &self.stream
    }

    pub fn sink_errors(&self) -> Vec<SinkError> {
        self.sink_errors.snapshot()
    }

    pub fn drain_sink_errors(&self) -> Vec<SinkError> {
        self.sink_errors.drain()
    }

    pub fn tracing_logs(&self) -> Vec<LogRecord> {
        self.tracing_capture.as_ref().map(|c| c.records()).unwrap_or_default()
    }

    pub async fn wait_for_finished(
        &self,
        agent: AgentId,
        deadline: Duration,
    ) -> WaitOutcome<EventStreamOutcome> {
        self.stream.wait_for_finished(agent, deadline).await
    }

    pub async fn wait_for_turn(
        &self,
        agent: AgentId,
        deadline: Duration,
    ) -> WaitOutcome<EventStreamOutcome> {
        self.stream.wait_for_turn(agent, deadline).await
    }

    pub async fn wait_for_event_of_kind(
        &self,
        kind: &str,
        deadline: Duration,
    ) -> WaitOutcome<EventStreamOutcome> {
        self.stream.wait_for_event_of_kind(kind, deadline).await
    }

    /// Awaited, backpressured delivery of `content` to `agent`'s
    /// mailbox. The harness's [`AgentRef::address`] resolves to a
    /// fresh [`Address`], which is `await`ed for the
    /// `Signal::Deliver` push. The future resolves once the mailbox
    /// has accepted the signal — no background queue, no
    /// fire-and-forget.
    ///
    /// Outcomes:
    /// - [`DeliveryOutcome::UnknownAgent`]: the agent is not in the
    ///   live map. `Address::send` was not called.
    /// - [`DeliveryOutcome::Accepted`]: the mailbox push resolved
    ///   with `Ok(())`. Backpressure is honoured.
    /// - [`DeliveryOutcome::MailboxClosed`]: the inbox returned
    ///   `Err(Error::Closed)` — the owning `AgentHandle` was dropped
    ///   between the live-map lookup and the push.
    /// - [`DeliveryOutcome::ShuttingDown`]: the session has begun
    ///   shutting down (see [`Self::shutdown`]). Returned either
    ///   when the flag is already set at call time or when the flag
    ///   flips while the awaited mailbox push is in flight. The
    ///   latter is implemented via `tokio::select!` so a parked
    ///   future resolves within a yield of the shutdown call rather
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

    /// Synchronously cancel `agent`. Returns
    /// [`CancelOutcome::Requested`] when the agent was live at the
    /// moment of the call; [`CancelOutcome::AlreadyFinished`] when
    /// the agent was once live but the session observed an
    /// `AgentFinished` event for it; [`CancelOutcome::UnknownAgent`]
    /// otherwise.
    ///
    /// `request_cancel` is intentionally synchronous: cancelling is
    /// a signal flag flip on the agent's [`CancellationToken`], and
    /// the caller does not wait for the agent's policy to actually
    /// exit (use [`Self::wait_for_finished`] for that).
    pub fn request_cancel(&self, agent: AgentId) -> CancelOutcome {
        if let Some(a) = self.harness.agent(agent) {
            a.cancel();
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

        // Step 4: drop the session's `Arc<Harness>` so the broadcast
        // sender inside RuntimeShared drops. The consumer task's
        // `rx.recv()` then returns Closed on its next poll and the
        // task exits its loop.
        drop(self.harness);

        // Step 5: join the consumer task. The brief timeout covers
        // the case where some other code holds an additional
        // `Arc<Harness>` clone that keeps the broadcast sender
        // alive; the consumer's recv() never returns Closed in that
        // case and we abandon the join rather than block the
        // shutdown caller.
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
/// TUI surface (`step`, `step_until_idle`, `inject_*`, `render`,
/// `open_panel`) in addition to the shared session surface.
///
/// Phase 5: `send` is awaited but, per the TUI-bridge fallback
/// decision recorded in `build-status.md`, TUI mode routes the
/// delivery through the existing fire-and-forget bridge and returns
/// [`DeliveryOutcome::Bridged`]. A future phase may upgrade the TUI
/// bridge to await the mailbox directly, at which point TUI-mode
/// `send` returns [`DeliveryOutcome::Accepted`] instead.
pub struct TuiSession {
    harness: Arc<Harness>,
    /// Retained only to keep the destination-writing observer
    /// installed. Same rationale as on [`HarnessSession`].
    #[allow(dead_code)]
    event_log: Arc<EventLog>,
    sink_errors: SinkErrorSink,
    tracing_capture: Option<TracingCapture>,
    consumer: Option<JoinHandle<()>>,
    stream: EventStream,
    tui: DriverTui,
    /// IDs the consumer task has observed an `AgentFinished` event
    /// for. Same purpose as on [`HarnessSession`].
    finished_agents: Arc<Mutex<HashSet<AgentId>>>,
    /// Set true when [`Self::shutdown`] runs. Same rationale and
    /// shared-Arc design as on [`HarnessSession`].
    shutting_down: Arc<AtomicBool>,
    /// Layout dimensions captured at build time so [`Self::mode`]
    /// can report them without mutably borrowing the terminal.
    mode: EventMode,
}

impl TuiSession {
    pub fn harness(&self) -> &Arc<Harness> {
        &self.harness
    }

    pub fn mode(&self) -> EventMode {
        self.mode
    }

    pub fn stream(&self) -> &EventStream {
        &self.stream
    }

    pub fn sink_errors(&self) -> Vec<SinkError> {
        self.sink_errors.snapshot()
    }

    pub fn drain_sink_errors(&self) -> Vec<SinkError> {
        self.sink_errors.drain()
    }

    pub fn tracing_logs(&self) -> Vec<LogRecord> {
        self.tracing_capture.as_ref().map(|c| c.records()).unwrap_or_default()
    }

    pub async fn wait_for_finished(
        &self,
        agent: AgentId,
        deadline: Duration,
    ) -> WaitOutcome<EventStreamOutcome> {
        self.stream.wait_for_finished(agent, deadline).await
    }

    pub async fn wait_for_turn(
        &self,
        agent: AgentId,
        deadline: Duration,
    ) -> WaitOutcome<EventStreamOutcome> {
        self.stream.wait_for_turn(agent, deadline).await
    }

    pub async fn wait_for_event_of_kind(
        &self,
        kind: &str,
        deadline: Duration,
    ) -> WaitOutcome<EventStreamOutcome> {
        self.stream.wait_for_event_of_kind(kind, deadline).await
    }

    /// Awaited delivery of `content` to `agent`'s inbox.
    ///
    /// TUI-bridge fallback (Phase 5, per `build-status.md`): TUI-mode
    /// `send` returns [`DeliveryOutcome::Bridged`] after the
    /// synchronous bridge enqueue; it does NOT upgrade the TUI
    /// bridge to await the mailbox directly. The harness-driver's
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
        self.tui.runtime.bridge().send(agent, content);
        Ok(DeliveryOutcome::Bridged)
    }

    /// Synchronously cancel `agent`. Same contract as
    /// [`HarnessSession::request_cancel`]. TUI mode routes the
    /// cancel through the bridge's `HarnessBridge::cancel` rather
    /// than the harness's [`AgentRef::cancel`] directly; the typed
    /// outcome is identical because the bridge drain eventually calls
    /// `AgentRef::cancel` on the live agent.
    pub fn request_cancel(&self, agent: AgentId) -> CancelOutcome {
        if let Some(a) = self.harness.agent(agent) {
            a.cancel();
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
    /// with [`Self::step_until_idle`]. The only failure path is the
    /// terminal draw: a [`StepError::Io`] surfaces when
    /// `tui.terminal.draw(...)` fails (production terminals can
    /// report I/O errors in pathological cases; the offscreen
    /// `TestBackend` used in tests does not).
    pub fn step(&mut self) -> Result<StepOutcome, StepError> {
        use frontend_tui::test_seam;
        let tui = &mut self.tui;
        while let Ok(observed) = tui.harness_rx.try_recv() {
            tui.runtime.inject_harness(observed.event.clone());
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
    pub async fn step_until_idle(&mut self) -> Result<StepOutcome, StepError> {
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
    pub fn inject_input(&mut self, ev: InputEvent) {
        self.tui.runtime.inject_input(ev);
    }

    /// Queue a synthetic key event for the next [`Self::step`].
    /// Modifier bits are `KeyModifiers::NONE`.
    pub fn inject_key(&mut self, code: KeyCode) {
        self.inject_input(InputEvent::Key(KeyEvent::new(code, KeyModifiers::NONE)));
    }

    /// Queue a synthetic paste event for the next [`Self::step`].
    pub fn inject_text(&mut self, s: String) {
        self.inject_input(InputEvent::Paste(s));
    }

    /// Inject a synthetic harness event for the next [`Self::step`].
    /// Mirrors the `test_seam::Runtime::inject_harness` extension
    /// point but is reachable through the public [`TuiSession`]
    /// surface so external integration tests (in
    /// `harness-driver/tests/`) do not need to fish through
    /// `cx.runtime` from inside a panel.
    pub fn inject_harness(&mut self, ev: Arc<dyn harness_core::Event>) {
        self.tui.runtime.inject_harness(ev);
    }

    /// Open a panel on the TUI runtime and return its id.
    pub fn open_panel(&mut self, panel: Box<dyn Panel>) -> PanelId {
        self.tui.runtime.open_panel(panel)
    }

    /// Snapshot the offscreen `TestBackend` buffer and serialize to
    /// text. Each row is one line, cells are joined with no
    /// separator, trailing whitespace rows are trimmed.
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

    /// Override the cap used by [`Self::step_until_idle`]. Tests
    /// that exercise the [`StepError::CapExceeded`] branch pass a
    /// tight cap; production callers leave the default in place.
    pub fn set_step_cap(&mut self, cap: usize) {
        self.tui.step_cap = cap;
    }

    /// Read the current cap used by [`Self::step_until_idle`].
    pub fn step_cap(&self) -> usize {
        self.tui.step_cap
    }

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

        // Step 5: drop the harness so the broadcast sender drops,
        // unblocking the consumer task.
        drop(self.harness);

        // Step 6: join the consumer task with a brief timeout. Same
        // rationale as on [`HarnessSession::shutdown`].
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
    pub fn builder(harness_builder: HarnessBuilder) -> DriverSessionBuilder {
        DriverSessionBuilder::new(harness_builder)
    }

    /// Begin a session builder from a pre-built harness.
    pub fn from_harness(harness: Arc<Harness>) -> DriverSessionBuilder {
        DriverSessionBuilder::attach(harness)
    }
}

#[cfg(doc)]
#[allow(unused_imports)]
use crate as _neg_compile_imports;
