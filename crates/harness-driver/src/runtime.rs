//! TUI-mode runtime storage owned by the driver in `Mode::WithTui`.
//!
//! Holds the `frontend_tui::Runtime`, an offscreen `ratatui::Terminal` over a
//! `TestBackend`, and a `Harness` event receiver so `Driver::step` can pump
//! harness broadcasts into the runtime's `pending_harness` queue. The
//! `TestBackend` is the standard ratatui offscreen renderer; the
//! `Buffer::content` snapshot serializes to the `String` returned by
//! `Driver::render`.
//!
//! Phase 4 moves the TUI-loop entry points (`step`, `step_until_idle`,
//! `inject_*`, `render`, `open_panel`) from
//! [`crate::session::DriverSession`] onto [`DriverTui`] itself.
//! `DriverSession` in `EventMode::HarnessOnly` therefore no longer
//! exposes those methods at all -- calling them is only possible
//! through [`DriverSession::tui_mut`], which yields `None` in
//! harness-only mode.

use std::sync::Arc;

use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use crossterm::event::KeyModifiers;
use frontend_tui::runtime::Runtime;
use frontend_tui::test_seam;
use frontend_tui::InputEvent;
use frontend_tui::Panel;
use frontend_tui::PanelId;
use harness_core::ObservedEvent;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use tokio::sync::broadcast::Receiver;

/// Default cap for [`DriverTui::step_until_idle`]. The cap protects
/// the driver from never-quiescing runtimes (e.g. a panel that
/// re-injects every event it receives). Tests that exercise the
/// `CapExceeded` branch tighten the cap via
/// [`DriverTui::set_step_cap`].
pub const STEP_UNTIL_IDLE_CAP: usize = 100_000;

/// Outcome of a single `step()` call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepOutcome {
    /// A draw should be issued (state changed or dirty).
    Drew,
    /// No state change; the renderer can skip this iteration.
    NoOp,
    /// The global `q` / Esc / Ctrl-C binding fired; the loop should
    /// exit.
    Quit,
}

/// Typed error variant for stepping operations.
///
/// `step` does not return this enum -- its witness type is
/// [`StepOutcome`]. Only [`DriverTui::step_until_idle`] returns
/// `Result<StepOutcome, StepError>` (because it is the one TUI-stepping
/// operation that can fail: hitting the cap).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StepError {
    /// `step_until_idle` exceeded the configured cap before the
    /// runtime quiesced. The runtime is still running; callers may
    /// continue stepping, drain more aggressively, or shut down.
    CapExceeded { cap: usize },
    /// Operation requires a TUI runtime, but the call was made
    /// through [`crate::session::DriverSession::tui_mut`] which
    /// returned `None` (the session was built in harness-only mode).
    NoPanel,
    /// Operation requires the TUI runtime to be live, but it has
    /// already been dropped (e.g. `shutdown()` was called).
    RuntimeMissing,
}

impl std::fmt::Display for StepError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::CapExceeded { cap } => {
                write!(f, "step_until_idle exceeded cap of {cap} iterations")
            }
            Self::NoPanel => write!(f, "no TUI runtime mounted on this session"),
            Self::RuntimeMissing => {
                write!(f, "TUI runtime was dropped before the call completed")
            }
        }
    }
}

impl std::error::Error for StepError {}

/// Offscreen TUI runtime owned by the driver.
pub struct DriverTui {
    pub runtime: Runtime,
    pub terminal: Terminal<TestBackend>,
    pub harness_rx: Receiver<Arc<ObservedEvent>>,
    /// Cap used by [`Self::step_until_idle`] to detect non-quiescing
    /// runtimes. Defaults to [`STEP_UNTIL_IDLE_CAP`]; overridable via
    /// [`Self::set_step_cap`] for tests that need a tight cap.
    pub step_cap: usize,
}

impl DriverTui {
    pub fn new(
        runtime: Runtime,
        terminal: Terminal<TestBackend>,
        harness_rx: Receiver<Arc<ObservedEvent>>,
    ) -> Self {
        Self { runtime, terminal, harness_rx, step_cap: STEP_UNTIL_IDLE_CAP }
    }

    /// Override the cap used by [`Self::step_until_idle`]. Tests
    /// that exercise the [`StepError::CapExceeded`] branch pass a
    /// tight cap; production callers leave the default in place.
    pub fn set_step_cap(&mut self, cap: usize) {
        self.step_cap = cap;
    }

    /// Read the current cap used by [`Self::step_until_idle`].
    pub fn step_cap(&self) -> usize {
        self.step_cap
    }

    /// Snapshot the offscreen `TestBackend` buffer and serialize to
    /// text. Each row is one line, cells are joined with no
    /// separator, trailing whitespace rows are trimmed.
    pub fn render_to_string(&self) -> String {
        let buffer = self.terminal.backend().buffer().clone();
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

    /// Convenience alias for [`Self::render_to_string`]. Matches
    /// the Phase 3 `DriverSession::render` method that the tests
    /// invoke after `step()`.
    pub fn render(&self) -> String {
        self.render_to_string()
    }

    /// Queue a synthetic input event for the next `step()`.
    pub fn inject_input(&mut self, ev: InputEvent) {
        self.runtime.inject_input(ev);
    }

    /// Queue a synthetic key event for the next `step()`. Modifier
    /// bits are `KeyModifiers::NONE`.
    pub fn inject_key(&mut self, code: KeyCode) {
        self.inject_input(InputEvent::Key(KeyEvent::new(code, KeyModifiers::NONE)));
    }

    /// Queue a synthetic paste event for the next `step()`.
    pub fn inject_text(&mut self, s: String) {
        self.inject_input(InputEvent::Paste(s));
    }

    /// Open a panel on the TUI runtime and return its id.
    pub fn open_panel(&mut self, panel: Box<dyn Panel>) -> PanelId {
        self.runtime.open_panel(panel)
    }

    /// Inject a synthetic harness event for the next `step()`.
    /// Mirrors the `test_seam::Runtime::inject_harness` extension
    /// point but is reachable through the public [`DriverTui`]
    /// surface so external integration tests (in
    /// `harness-driver/tests/`) do not need to fish through
    /// `cx.runtime` from inside a panel.
    pub fn inject_harness(&mut self, ev: Arc<dyn harness_core::Event>) {
        self.runtime.inject_harness(ev);
    }

    /// Borrow the inner runtime mutably. Test-only entry point for
    /// the harness-driver integration tests that need to drive the
    /// runtime directly. Production callers should use the typed
    /// `step` / `step_until_idle` / `inject_*` accessors on
    /// [`Self`].
    #[doc(hidden)]
    pub fn runtime_mut(&mut self) -> &mut Runtime {
        &mut self.runtime
    }

    /// Drive the TUI runtime one step. The harness broadcast is
    /// drained into `pending_harness` first; the runtime's
    /// `step_one` processes one event; commands are committed; a
    /// draw fires when the runtime reports a change.
    ///
    /// The harness-only path that Phase 3 implemented as a hidden
    /// `last_seen_harness_len` poll is **gone** -- this method is
    /// only callable on a TUI-mode session, and the harness-only
    /// surface no longer exposes any step method.
    pub fn step(&mut self) -> StepOutcome {
        while let Ok(observed) = self.harness_rx.try_recv() {
            self.runtime.inject_harness(observed.event.clone());
        }

        let inner = self.runtime.step_one();
        self.runtime.commit_commands();

        if inner == test_seam::StepOutcome::Drew || self.runtime.dirty() {
            let area = self.terminal.get_frame().area();
            let placed = test_seam::compute_layout(&self.runtime, area);
            let runtime_ref = &mut self.runtime;
            let _ = self.terminal.draw(|f| {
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

    /// Drain until the runtime reaches a quiescent state. Returns
    /// `Ok(StepOutcome)` when the runtime reports `NoOp` within
    /// `step_cap` iterations. Returns
    /// `Err(StepError::CapExceeded { cap })` when the cap is
    /// exceeded; the runtime is still running in that case (callers
    /// may shut it down or set a larger cap and resume).
    ///
    /// `step` itself is infallible -- the loop just calls `step`
    /// until it observes [`StepOutcome::NoOp`]. The Result type
    /// captures the only failure mode (hitting the cap) without
    /// leaking internal types.
    pub async fn step_until_idle(&mut self) -> Result<StepOutcome, StepError> {
        let cap = self.step_cap;
        let mut count: usize = 0;
        loop {
            if count >= cap {
                return Err(StepError::CapExceeded { cap });
            }
            tokio::task::yield_now().await;
            let outcome = self.step();
            count += 1;
            if outcome == StepOutcome::NoOp {
                return Ok(outcome);
            }
        }
    }
}
