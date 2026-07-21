//! TUI-mode runtime storage owned by the driver in `Mode::WithTui`.
//!
//! Holds the `frontend_tui::Runtime`, an offscreen `ratatui::Terminal`
//! over a `TestBackend`, and a `Harness` event receiver so the
//! typed-view `step` loop can pump harness broadcasts into the
//! runtime's `pending_harness` queue. The `TestBackend` is the
//! standard ratatui offscreen renderer; the `Buffer::content`
//! snapshot serializes to the `String` returned by the typed-view
//! `render` method.
//!
//! Phase 4.5 moves the public TUI-loop entry points (`step`,
//! `drain_until_quiescent`, `inject_*`, `render`, `open_panel`, `set_step_cap`,
//! `step_cap`, `inject_harness`) from `DriverTui` onto the typed
//! view in `session.rs`. `DriverTui` is now an internal struct owned
//! by the typed view; callers reach the TUI surface through the
//! typed view returned by `BuiltSession::into_tui`.

use std::sync::Arc;

use frontend_tui::runtime::Runtime;
use harness_core::ObservedEvent;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use tokio::sync::broadcast::Receiver;

/// Default cap for the typed-view `drain_until_quiescent` method.
/// The cap protects the driver from never-quiescing runtimes (e.g. a
/// panel that re-injects every event it receives). Tests that
/// exercise the `CapExceeded` branch tighten the cap via
/// [`crate::session::TuiSession::set_step_cap`].
pub const DRAIN_UNTIL_QUIESCENT_CAP: usize = 100_000;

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
/// Both the typed-view `step` and `drain_until_quiescent` methods return
/// `Result<StepOutcome, StepError>` so callers program against a
/// single shape across both stepping methods.
#[derive(Debug)]
pub enum StepError {
    /// `drain_until_quiescent` exceeded the configured cap before the
    /// runtime quiesced. The runtime is still running; callers may
    /// continue stepping, drain more aggressively, or shut down.
    CapExceeded { cap: usize },
    /// Operation requires a TUI runtime, but the call was made
    /// through a [`crate::session::HarnessSession`] (or through
    /// [`crate::session::BuiltSession`] after projecting the wrong
    /// way). The variant is also produced by
    /// [`crate::session::BuiltSession::into_tui`] when the session
    /// was built in harness-only mode.
    NoPanel,
    /// Operation requires the TUI runtime to be live, but it has
    /// already been dropped (e.g. `shutdown()` was called).
    RuntimeMissing,
    /// I/O failure surfaced from a real terminal draw. Production
    /// terminals (`Crossterm`, `Termion`, `Termwiz`) report I/O
    /// errors in pathological cases; the offscreen `TestBackend`
    /// used in tests is **infallible** at the type level (its
    /// associated `Error` is [`core::convert::Infallible`]), so
    /// this variant is unobserved in the current test suite but
    /// kept on the enum for symmetry with a future real-backend
    /// build configuration.
    Io(std::io::Error),
}

impl std::fmt::Display for StepError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::CapExceeded { cap } => {
                write!(f, "drain_until_quiescent exceeded cap of {cap} iterations")
            }
            Self::NoPanel => write!(f, "no TUI runtime mounted on this session"),
            Self::RuntimeMissing => {
                write!(f, "TUI runtime was dropped before the call completed")
            }
            Self::Io(err) => write!(f, "terminal draw I/O error: {err}"),
        }
    }
}

impl std::error::Error for StepError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<std::io::Error> for StepError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

/// The `Terminal<B>::draw` call on a `TestBackend`-backed terminal
/// returns `Result<CompletedFrame, Infallible>`. The `?` operator in
/// The typed-view `step` method needs a `From<Infallible>`
/// impl to bridge that into `StepError`. The impl is unreachable at
/// runtime because `Infallible` has no inhabitants; it exists purely
/// to make the type system happy and is documented accordingly. A
/// future real-backend configuration would replace this with
/// `From<std::io::Error>` via the `Io` variant above.
impl From<std::convert::Infallible> for StepError {
    fn from(e: std::convert::Infallible) -> Self {
        match e {}
    }
}

/// Inner TUI runtime owned by [`crate::session::TuiSession`].
///
/// `DriverTui` is private to the harness-driver crate. External
/// callers reach the TUI surface through the typed view returned by
/// [`crate::session::BuiltSession::into_tui`] (or, for the shared
/// read surface, through the [`crate::session::BuiltSession`] enum
/// directly).
pub struct DriverTui {
    pub runtime: Runtime,
    pub terminal: Terminal<TestBackend>,
    pub harness_rx: Receiver<Arc<ObservedEvent>>,
    /// Cap used by the typed-view `drain_until_quiescent` method to
    /// detect non-quiescing runtimes. Defaults to
    /// [`DRAIN_UNTIL_QUIESCENT_CAP`]; overridable via the typed-view
    /// `set_step_cap` method for tests that need a tight cap.
    pub step_cap: usize,
    /// Round 2 fix #5 + Round 3 fix #2: anchor for the TUI
    /// receiver's lag range. `None` until the first envelope is
    /// successfully received; the first `Lagged(n)` observation
    /// reports the bus-origin range `[0, n - 1]`. After the first
    /// envelope, `Some(seq)` reports `[seq + 1, seq + missed]`.
    pub tui_rx_last_seq: Option<u64>,
    /// Round 2 fix #5: the most recent `Lagged { from, to }`
    /// observation the TUI receiver surfaced during a typed-view
    /// `step()` call. The next `step()` clears and re-records.
    /// External callers can read this via the typed-view
    /// `take_tui_lag_observation` method to observe TUI-side gaps the
    /// canonical session stream did not see.
    pub tui_lagged_observation: Option<(u64, u64)>,
}

impl DriverTui {
    pub(crate) fn new(
        runtime: Runtime,
        terminal: Terminal<TestBackend>,
        harness_rx: Receiver<Arc<ObservedEvent>>,
    ) -> Self {
        Self {
            runtime,
            terminal,
            harness_rx,
            step_cap: DRAIN_UNTIL_QUIESCENT_CAP,
            tui_rx_last_seq: None,
            tui_lagged_observation: None,
        }
    }
}
