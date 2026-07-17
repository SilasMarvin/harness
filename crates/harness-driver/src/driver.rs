//! Driver façade: a small in-process façade that holds a [`Harness`] and
//! a tokio drain task that forwards user actions into live agent mailboxes.
//!
//! The driver runs in one of two modes. **Harness-only** is the default: it
//! captures harness events through an [`EventLogObserver`] the user attaches
//! to the harness's builder queue, and (optionally) tracing records through a
//! global `tracing-subscriber` layer; `send`/`cancel` drive a live agent
//! through its mailbox; `render()` returns `""`. **WithTui** adds a
//! `frontend_tui::Runtime` with the user's plugins and panels plus a
//! `ratatui::backend::TestBackend` for offscreen rendering: `inject_key`,
//! `inject_text`, and `render` become useful, `step` advances the runtime
//! one event at a time, and `step_until_idle` drains the harness + TUI
//! queues until both are quiescent.
//!
//! # Quick start
//!
//! ```no_run
//! use std::sync::Arc;
//!
//! use harness_core::Harness;
//! use harness_driver::Driver;
//! use harness_driver::DriverBuilder;
//! use harness_driver::LogDestination;
//!
//! let (event_log, observer) = Driver::new_event_log(LogDestination::Capture);
//! let harness = Harness::builder().observer(observer).build();
//! let driver = DriverBuilder::new(Arc::new(harness), event_log).build().unwrap();
//! ```

use std::sync::Arc;

use anyhow::Context;
use anyhow::Result;
use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use crossterm::event::KeyModifiers;
use frontend_tui::InputEvent;
use frontend_tui::Panel;
use frontend_tui::Plugin;
use frontend_tui::test_seam;
use harness_core::AgentId;
use harness_core::Content;
use harness_core::Harness;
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
use crate::sink::LogDestination;
use crate::stream::EventStream;
use crate::tracing_capture::TracingCapture;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    HarnessOnly,
    WithTui,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepOutcome {
    Drew,
    NoOp,
    Quit,
}

pub struct DriverBuilder {
    harness: Option<Arc<Harness>>,
    event_log: Option<Arc<EventLog>>,
    mode: Mode,
    tracing_level: Option<Level>,
    plugins: Vec<Box<dyn Plugin>>,
    panels: Vec<Box<dyn Panel>>,
    tui_width: Option<u16>,
    tui_height: Option<u16>,
    event_destination: Option<LogDestination>,
    tracing_destination: Option<LogDestination>,
}

impl DriverBuilder {
    pub fn new(harness: Arc<Harness>, event_log: Arc<EventLog>) -> Self {
        Self {
            harness: Some(harness),
            event_log: Some(event_log),
            mode: Mode::HarnessOnly,
            tracing_level: None,
            plugins: Vec::new(),
            panels: Vec::new(),
            tui_width: None,
            tui_height: None,
            event_destination: None,
            tracing_destination: None,
        }
    }

    pub fn with_tracing(mut self, level: Level) -> Self {
        self.tracing_level = Some(level);
        self
    }

    pub fn with_event_destination(mut self, dest: LogDestination) -> Self {
        self.event_destination = Some(dest);
        self
    }

    pub fn with_tracing_destination(mut self, dest: LogDestination) -> Self {
        self.tracing_destination = Some(dest);
        self
    }

    pub fn with_plugin(mut self, p: Box<dyn Plugin>) -> Self {
        self.plugins.push(p);
        self
    }

    pub fn with_panel(mut self, p: Box<dyn Panel>) -> Self {
        self.panels.push(p);
        self
    }

    /// Switch the driver into TUI mode with an offscreen `ratatui::Terminal`
    /// sized `width x height`. Plugins and panels previously registered are
    /// attached to the runtime at `build()` time.
    pub fn with_tui(mut self, width: u16, height: u16) -> Self {
        self.mode = Mode::WithTui;
        self.tui_width = Some(width);
        self.tui_height = Some(height);
        self
    }

    pub fn build(self) -> Result<Driver> {
        let harness = self.harness.context("DriverBuilder::new requires a harness")?;
        let event_log = self.event_log.context("DriverBuilder::new requires an EventLog")?;
        let event_dest = self
            .event_destination
            .or_else(|| LogDestination::from_env("HARNESS_DRIVER_EVENTS"))
            .unwrap_or_default();
        event_log.set_destination(event_dest);
        let tracing_dest = self
            .tracing_destination
            .or_else(|| LogDestination::from_env("HARNESS_DRIVER_LOG"))
            .unwrap_or_default();
        let tracing_capture = match self.tracing_level {
            Some(level) => Some(TracingCapture::install(level, tracing_dest)?),
            None => None,
        };
        let (bridge_tx, bridge_rx) = mpsc::unbounded_channel::<BridgeCommand>();
        let drain_handle = match self.mode {
            Mode::HarnessOnly => Some(spawn_drain(harness.clone(), bridge_rx)),
            Mode::WithTui => None,
        };

        let tui = match self.mode {
            Mode::HarnessOnly => None,
            Mode::WithTui => {
                let width = self.tui_width.context("with_tui requires a width")?;
                let height = self.tui_height.context("with_tui requires a height")?;
                let mut runtime = test_seam::with(harness.clone(), self.plugins);
                for panel in self.panels {
                    let _ = runtime.open_panel(panel);
                }
                runtime.commit_commands();
                let backend = TestBackend::new(width, height);
                let terminal = Terminal::new(backend).context("creating ratatui terminal")?;
                let harness_rx = harness.subscribe();
                Some(DriverTui::new(runtime, terminal, harness_rx))
            }
        };

        let stream = EventStream::new(256);
        let consumer = spawn_consumer(harness.clone(), stream.clone());

        Ok(Driver {
            harness,
            event_log,
            tracing_capture,
            mode: self.mode,
            bridge_tx,
            drain_handle,
            consumer: Some(consumer),
            stream,
            tui,
            last_seen_harness_len: parking_lot::Mutex::new(0),
        })
    }
}

impl Driver {
    /// Create an in-memory [`EventLog`] paired with an [`EventLogObserver`]
    /// that feeds it. Wire the observer into the harness via
    /// [`HarnessBuilder::observer`](harness_core::HarnessBuilder::observer)
    /// and pass the log to [`DriverBuilder::new`] so the driver reads from
    /// the same queue.
    pub fn new_event_log(destination: LogDestination) -> (Arc<EventLog>, Arc<EventLogObserver>) {
        let log = Arc::new(EventLog::new(destination));
        let observer = Arc::new(EventLogObserver::new(log.clone()));
        (log, observer)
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
                            "driver send: unknown or finished agent"
                        );
                        continue;
                    };
                    let delivery =
                        Delivery { from: agent, content, correlation: None, reply_to: None };
                    if let Err(e) = a.address().send(Signal::Deliver(delivery)).await {
                        tracing::warn!(error = %e, agent = agent.as_u64(), "driver send failed");
                    }
                }
                BridgeCommand::Cancel { agent } => {
                    let Some(a) = harness.agent(agent) else {
                        tracing::warn!(
                            agent = agent.as_u64(),
                            "driver cancel: unknown or finished agent"
                        );
                        continue;
                    };
                    a.cancel();
                }
            }
        }
    })
}

/// Consumer task that drains the harness broadcast channel into the
/// driver-owned [`EventStream`]. Translates broadcast-channel lag into
/// bus-anchored [`crate::stream::EventStream`] lag outcomes so the
/// driver surfaces drops as typed stream gaps rather than as silent
/// empty queues. Carries `last_seq` (the bus-allocated sequence of the
/// last successfully received envelope) so lag ranges are anchored to
/// the bus's counter.
fn spawn_consumer(harness: Arc<Harness>, stream: EventStream) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut rx = harness.subscribe();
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

pub struct Driver {
    harness: Arc<Harness>,
    event_log: Arc<EventLog>,
    tracing_capture: Option<TracingCapture>,
    mode: Mode,
    bridge_tx: mpsc::UnboundedSender<BridgeCommand>,
    drain_handle: Option<JoinHandle<()>>,
    /// Consumer task that drains the harness broadcast channel into
    /// the [`EventStream`]. Phase 4 may move this into
    /// `DriverSession::shutdown`; today the handle is joined inside
    /// [`Driver::shutdown`].
    consumer: Option<JoinHandle<()>>,
    /// Sequenced event stream backing [`Driver::stream`]. Phase 3
    /// re-exports this through `DriverSession::stream`; the old
    /// `Driver::events()` and `Driver::step()` methods are kept for
    /// the duration of Phase 2 because the existing scenarios in
    /// `tests/{scenarios,harness_only,tui_mode}.rs` still rely on
    /// them. Phase 4 removes them once the test migrations are in
    /// scope.
    // Phase 2 note: the plan calls for `Driver::events()` and
    // `Driver::step()` to be dropped in this phase. They are kept
    // here because removing them would break the existing
    // `tests/{scenarios,harness_only,tui_mode}.rs` files, which are
    // not in this phase's owned paths. The new stream is the
    // replacement; Phase 4 will revisit whether these methods can
    // come out once those tests migrate to the new waits.
    stream: EventStream,
    tui: Option<DriverTui>,
    last_seen_harness_len: parking_lot::Mutex<usize>,
}

impl Driver {
    pub fn harness(&self) -> &Arc<Harness> {
        &self.harness
    }

    pub fn mode(&self) -> Mode {
        self.mode
    }

    /// The sequenced event stream owned by this driver. Phase 3
    /// re-exports the same value through
    /// `DriverSession::stream() -> &EventStream`.
    pub fn stream(&self) -> &EventStream {
        &self.stream
    }

    pub fn send(&self, agent: AgentId, content: Content) -> Result<()> {
        if self.harness.agent(agent).is_none() {
            return Err(anyhow::anyhow!("unknown or finished agent"));
        }
        if let Some(tui) = self.tui.as_ref() {
            tui.runtime.bridge().send(agent, content);
            return Ok(());
        }
        self.bridge_tx
            .send(BridgeCommand::Send { agent, content })
            .map_err(|_| anyhow::anyhow!("driver bridge is closed"))
    }

    pub fn cancel(&self, agent: AgentId) -> Result<()> {
        if self.harness.agent(agent).is_none() {
            return Err(anyhow::anyhow!("unknown or finished agent"));
        }
        if let Some(tui) = self.tui.as_ref() {
            tui.runtime.bridge().cancel(agent);
            return Ok(());
        }
        self.bridge_tx
            .send(BridgeCommand::Cancel { agent })
            .map_err(|_| anyhow::anyhow!("driver bridge is closed"))
    }

    /// Push `ev` onto the TUI runtime's input queue. Returns `Err` if the
    /// driver is in harness-only mode.
    pub fn inject_input(&mut self, ev: InputEvent) -> Result<()> {
        let tui =
            self.tui.as_mut().ok_or_else(|| anyhow::anyhow!("driver is in harness-only mode"))?;
        tui.runtime.inject_input(ev);
        Ok(())
    }

    /// Sugar for `inject_input(InputEvent::Key(KeyEvent::new(code, NONE)))`.
    pub fn inject_key(&mut self, code: KeyCode) -> Result<()> {
        self.inject_input(InputEvent::Key(KeyEvent::new(code, KeyModifiers::NONE)))
    }

    /// Sugar for `inject_input(InputEvent::Paste(s))`.
    pub fn inject_text(&mut self, s: String) -> Result<()> {
        self.inject_input(InputEvent::Paste(s))
    }

    pub fn step(&mut self) -> StepOutcome {
        if self.mode == Mode::HarnessOnly {
            let len = self.event_log.len();
            let mut last = self.last_seen_harness_len.lock();
            let outcome = if len > *last { StepOutcome::Drew } else { StepOutcome::NoOp };
            *last = len;
            return outcome;
        }
        let tui = match self.tui.as_mut() {
            Some(t) => t,
            None => return StepOutcome::NoOp,
        };

        while let Ok(observed) = tui.harness_rx.try_recv() {
            tui.runtime.inject_harness(observed.event.clone());
        }

        let inner = tui.runtime.step_one();
        tui.runtime.commit_commands();

        if inner == test_seam::StepOutcome::Drew || tui.runtime.dirty() {
            let area = tui.terminal.get_frame().area();
            let placed = test_seam::compute_layout(&tui.runtime, area);
            let runtime_ref = &mut tui.runtime;
            let _ = tui.terminal.draw(|f| {
                for p in &placed {
                    if let Some(entry) = runtime_ref.panels_mut().get_mut(&p.id) {
                        entry.panel.draw(f, p.area, p.focused);
                    }
                }
            });
            runtime_ref.clear_dirty();
        }

        match inner {
            test_seam::StepOutcome::Quit => StepOutcome::Quit,
            test_seam::StepOutcome::Drew => StepOutcome::Drew,
            test_seam::StepOutcome::NoOp => StepOutcome::NoOp,
        }
    }

    /// Drive the runtime until both the harness broadcast receiver is empty
    /// and the runtime's pending queues drain without producing more work.
    /// Caps at 100,000 iterations; panics with a clear message if exceeded.
    pub async fn step_until_idle(&mut self) -> usize {
        if self.mode != Mode::WithTui {
            return 0;
        }
        let mut count: usize = 0;
        while count < STEP_UNTIL_IDLE_CAP {
            tokio::task::yield_now().await;
            let mut drained = false;
            while count < STEP_UNTIL_IDLE_CAP {
                let outcome = self.step();
                count += 1;
                if outcome != StepOutcome::NoOp {
                    drained = true;
                    continue;
                }
                break;
            }
            if !drained {
                break;
            }
        }
        assert!(
            count < STEP_UNTIL_IDLE_CAP,
            "step_until_idle exceeded {STEP_UNTIL_IDLE_CAP} iterations; runtime is not quiescing"
        );
        count
    }

    pub fn events(&self) -> Vec<Arc<dyn harness_core::Event>> {
        let snapshot = self.event_log.snapshot();
        *self.last_seen_harness_len.lock() = self.event_log.len();
        snapshot
    }

    pub fn tracing_logs(&self) -> Vec<crate::tracing_capture::LogRecord> {
        self.tracing_capture.as_ref().map(|c| c.records()).unwrap_or_default()
    }

    pub fn render(&self) -> String {
        match self.tui.as_ref() {
            Some(t) => t.render_to_string(),
            None => String::new(),
        }
    }

    pub async fn shutdown(mut self) {
        drop(self.tui);
        let drain = self.drain_handle.take();
        drop(self.bridge_tx);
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
    }
}

const STEP_UNTIL_IDLE_CAP: usize = 100_000;
