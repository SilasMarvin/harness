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
//! The session owns:
//!
//! - an [`EventStream`] backed by the harness broadcast (via
//!   [`crate::stream::EventStream`]);
//! - an internal [`EventLog`] retained only for the
//!   destination-writing side-effect (writing events to a `file:` /
//!   `stdout` / `stderr` destination and recording `SinkError`s);
//! - an optional [`DriverTui`] for TUI mode;
//! - an optional [`TracingCapture`] for `tracing` integration.
//!
//! # Phase 4 surface
//!
//! `session.events()` is gone -- events are observed through
//! [`crate::stream::EventStream`] via [`DriverSession::stream`] and the
//! deadline-aware [`DriverSession::wait_for_finished`] /
//! [`DriverSession::wait_for_turn`] /
//! [`DriverSession::wait_for_event_of_kind`] helpers (which delegate to
//! [`crate::stream::EventStream::wait_for_finished`] etc.). The hidden
//! `last_seen_harness_len` field that the previous `step()` and
//! `events()` accessors used to track new events is deleted -- there
//! is no longer any per-call state mutation in the stream.
//!
//! TUI-mode accessors (`step`, `step_until_idle`, `inject_*`,
//! `render`, `open_panel`) live on [`crate::runtime::DriverTui`],
//! reachable through [`DriverSession::tui_mut`]. The harness-only
//! session has no `step` / `step_until_idle` methods at all -- calling
//! them is a compile error.

use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use harness_core::AgentId;
use harness_core::Content;
use harness_core::Harness;
use harness_core::HarnessBuilder;
use harness_core::ObservedEvent;
use harness_core::event_envelope::EventStreamOutcome;
use harness_core::event_bus::Observer;
use harness_core::mailbox::Delivery;
use harness_core::mailbox::Signal;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::Level;

use crate::events::EventLog;
use crate::events::EventLogObserver;
use crate::runtime::DriverTui;
use crate::runtime::StepError;
use crate::sink::LogDestination;
use crate::sink::SinkError;
use crate::sink::SinkErrorSink;
use crate::stream::EventStream;
use crate::stream::WaitOutcome;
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

/// Builder for [`DriverSession`].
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
    pub fn build(self) -> DriverSession {
        match self.try_build() {
            Ok(s) => s,
            Err(e) => panic!(
                "DriverSessionBuilder::build: {e}. Use try_build for typed error handling."
            ),
        }
    }

    /// Build the session, surfacing any configuration error as a
    /// typed [`ConfigError`].
    pub fn try_build(self) -> Result<DriverSession, ConfigError> {
        self.validate()?;
        let event_dest = self.resolve_event_destination()?;
        let tracing_dest = self.resolve_tracing_destination()?;

        let sink_errors = SinkErrorSink::new();
        // Keep the EventLog observer alive so destination writing
        // (`with_event_destination(Stdout|Stderr|File(...))`) and
        // the associated `SinkError` recording still work. The
        // legacy `events()` accessor is gone (Phase 4) so the log
        // is no longer read directly; the field is retained here to
        // keep the observer installed on the harness builder.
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
        let consumer = spawn_consumer(rx, stream.clone());

        let tracing_capture = match self.tracing_level {
            Some(level) => {
                let capture = TracingCapture::install(level, tracing_dest)
                    .map_err(|e| ConfigError::HarnessBuild(e.to_string()))?;
                Some(capture)
            }
            None => None,
        };

        let tui = match self.mode {
            EventMode::HarnessOnly => None,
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
                Some(DriverTui::new(runtime, terminal, harness_rx))
            }
        };

        let (bridge_tx, drain_handle) = match self.mode {
            EventMode::HarnessOnly => {
                let (tx, rx) = mpsc::unbounded_channel::<BridgeCommand>();
                let handle = spawn_drain(harness.clone(), rx);
                (Some(tx), Some(handle))
            }
            EventMode::WithTui { .. } => (None, None),
        };

        Ok(DriverSession {
            harness,
            #[allow(dead_code)]
            event_log,
            tracing_capture,
            mode: self.mode,
            bridge_tx,
            drain_handle,
            consumer: Some(consumer),
            stream,
            tui,
            sink_errors,
        })
    }
}

enum BridgeCommand {
    Send { agent: AgentId, content: Content },
    Cancel { agent: AgentId },
}

fn spawn_drain(
    harness: Arc<Harness>,
    mut rx: mpsc::UnboundedReceiver<BridgeCommand>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        while let Some(cmd) = rx.recv().await {
            match cmd {
                BridgeCommand::Send { agent, content } => {
                    let Some(a) = harness.agent(agent) else {
                        tracing::warn!(
                            agent = agent.as_u64(),
                            "session send: unknown or finished agent"
                        );
                        continue;
                    };
                    let delivery = Delivery {
                        from: agent,
                        content,
                        correlation: None,
                        reply_to: None,
                    };
                    if let Err(e) = a.address().send(Signal::Deliver(delivery)).await {
                        tracing::warn!(error = %e, agent = agent.as_u64(), "session send failed");
                    }
                }
                BridgeCommand::Cancel { agent } => {
                    let Some(a) = harness.agent(agent) else {
                        tracing::warn!(
                            agent = agent.as_u64(),
                            "session cancel: unknown or finished agent"
                        );
                        continue;
                    };
                    a.cancel();
                }
            }
        }
    })
}

fn spawn_consumer(
    mut rx: tokio::sync::broadcast::Receiver<Arc<ObservedEvent>>,
    stream: EventStream,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut last_seq: harness_core::Sequence = 0;
        loop {
            match rx.recv().await {
                Ok(observed) => {
                    last_seq = observed.sequence;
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

/// A live driver session. Owns the harness, its observer tasks, the
/// event stream, and (in TUI mode) the offscreen runtime.
///
/// ## Phase 4 surface
///
/// All event-stream consumers should go through [`Self::stream`] and
/// the typed [`Self::wait_for_finished`] / [`Self::wait_for_turn`] /
/// [`Self::wait_for_event_of_kind`] helpers -- there is no longer a
/// `session.events()` legacy accessor, and no hidden state mutation
/// happens on read.
///
/// TUI-only accessors (`step`, `step_until_idle`, `inject_input`,
/// `inject_key`, `inject_text`, `render`, `open_panel`) live on
/// [`crate::runtime::DriverTui`] and are reached through
/// [`Self::tui_mut`]. In harness-only mode the returned `Option` is
/// `None`, so calling those methods is a runtime error rather than a
/// silent no-op.
pub struct DriverSession {
    harness: Arc<Harness>,
    /// Retained only to keep the destination-writing observer
    /// installed. Phase 4 removed the `events()` accessor that
    /// drained the in-memory buffer; the field is preserved so the
    /// `SinkError` reporting for `with_event_destination(Stdout /
    /// Stderr | File(...))` continues to function. A follow-up phase
    /// may remove the in-memory deque from `EventLog` entirely.
    #[allow(dead_code)]
    event_log: Arc<EventLog>,
    tracing_capture: Option<TracingCapture>,
    mode: EventMode,
    bridge_tx: Option<mpsc::UnboundedSender<BridgeCommand>>,
    drain_handle: Option<JoinHandle<()>>,
    consumer: Option<JoinHandle<()>>,
    stream: EventStream,
    tui: Option<DriverTui>,
    sink_errors: SinkErrorSink,
}

impl DriverSession {
    /// Begin a session builder from a [`HarnessBuilder`].
    pub fn builder(harness_builder: HarnessBuilder) -> DriverSessionBuilder {
        DriverSessionBuilder::new(harness_builder)
    }

    /// Begin a session builder from a pre-built harness.
    pub fn from_harness(harness: Arc<Harness>) -> DriverSessionBuilder {
        DriverSessionBuilder::attach(harness)
    }

    pub fn harness(&self) -> &Arc<Harness> {
        &self.harness
    }

    pub fn mode(&self) -> EventMode {
        self.mode
    }

    /// The session's sequenced event stream.
    pub fn stream(&self) -> &EventStream {
        &self.stream
    }

    /// Sink failures recorded during the run. Phase 3 surfaces every
    /// `io::Error` from `LogDestination::write_line` here in addition
    /// to logging `tracing::warn!`.
    pub fn sink_errors(&self) -> Vec<SinkError> {
        self.sink_errors.snapshot()
    }

    /// Drain sink failures recorded during the run, leaving the
    /// buffer empty. Equivalent to [`Self::sink_errors`] followed by
    /// clearing the buffer.
    pub fn drain_sink_errors(&self) -> Vec<SinkError> {
        self.sink_errors.drain()
    }

    /// Snapshot of captured tracing records.
    pub fn tracing_logs(&self) -> Vec<crate::tracing_capture::LogRecord> {
        self.tracing_capture.as_ref().map(|c| c.records()).unwrap_or_default()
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
        self.stream.wait_for_finished(agent, deadline).await
    }

    /// Wait until a [`TurnStarted`](harness_core::TurnStarted) event
    /// for `agent` is observed, or the deadline elapses. Matching
    /// events never time out.
    pub async fn wait_for_turn(
        &self,
        agent: AgentId,
        deadline: Duration,
    ) -> WaitOutcome<EventStreamOutcome> {
        self.stream.wait_for_turn(agent, deadline).await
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
        self.stream.wait_for_event_of_kind(kind, deadline).await
    }

    /// Borrow the TUI-mode runtime if the session was built with
    /// `EventMode::WithTui`. Returns `None` in harness-only mode.
    /// The TUI-only methods (`step`, `step_until_idle`, `inject_*`,
    /// `render`, `open_panel`) live on [`crate::runtime::DriverTui`]
    /// and are reachable through this accessor.
    pub fn tui_mut(&mut self) -> Option<&mut DriverTui> {
        self.tui.as_mut()
    }

    /// Convenience: report [`StepError::NoPanel`] if the session is
    /// in harness-only mode, otherwise yield the [`DriverTui`].
    /// Use the `?` operator to propagate the error:
    /// `let tui = session.tui()?;`.
    pub fn tui(&mut self) -> Result<&mut DriverTui, StepError> {
        self.tui.as_mut().ok_or(StepError::NoPanel)
    }

    pub fn send(&self, agent: AgentId, content: Content) -> anyhow::Result<()> {
        if self.harness.agent(agent).is_none() {
            return Err(anyhow::anyhow!("unknown or finished agent"));
        }
        if let Some(tui) = self.tui.as_ref() {
            tui.runtime.bridge().send(agent, content);
            return Ok(());
        }
        let tx = self
            .bridge_tx
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("session bridge is closed"))?;
        tx.send(BridgeCommand::Send { agent, content })
            .map_err(|_| anyhow::anyhow!("session bridge is closed"))
    }

    pub fn cancel(&self, agent: AgentId) -> anyhow::Result<()> {
        if self.harness.agent(agent).is_none() {
            return Err(anyhow::anyhow!("unknown or finished agent"));
        }
        if let Some(tui) = self.tui.as_ref() {
            tui.runtime.bridge().cancel(agent);
            return Ok(());
        }
        let tx = self
            .bridge_tx
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("session bridge is closed"))?;
        tx.send(BridgeCommand::Cancel { agent })
            .map_err(|_| anyhow::anyhow!("session bridge is closed"))
    }

    /// Consume the session and shut everything down. Drops the TUI
    /// runtime, closes the bridge channel, joins the harness-only
    /// drain, closes the event stream, joins the consumer task, and
    /// cancels + joins the harness's observer tasks with a deadline.
    ///
    /// Phase 6 will tighten the contract (e.g. define how shutdown
    /// interacts with parked `wait_for` callers and partial observer
    /// task completion). Phase 4's `shutdown` is the conservative
    /// stop-the-line: it cancels, drains, and joins everything in
    /// order so a caller that drops the session without explicit
    /// `shutdown` still gets a quiet harness teardown via the
    /// `Harness` `Drop` impl (which cancels the cancellation token
    /// without awaiting).
    pub async fn shutdown(mut self) {
        drop(self.tui);
        let drain = self.drain_handle.take();
        drop(self.bridge_tx.take());
        if let Some(h) = drain {
            let _ = h.await;
        }
        // Closing the stream wakes the consumer task's recv(); the
        // consumer then exits and joins here.
        self.stream.close();
        let consumer = self.consumer.take();
        if let Some(h) = consumer {
            let _ = h.await;
        }
        let _ = self.harness.shutdown_observers(Duration::from_secs(5)).await;
    }
}
