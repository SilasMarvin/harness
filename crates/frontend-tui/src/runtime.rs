//! Frontend runtime: the Tui/TuiBuilder entry point, the `Runtime` struct that
//! owns the panel/plugin set and the command queue, and the spec §4 event loop.

use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use anyhow::Context;
use anyhow::Result;
use crossterm::event::Event as CtEvent;
use crossterm::event::EventStream;
use futures::StreamExt;
use harness_core::Event as HarnessEvent;
use harness_core::Harness;
use harness_core::ObservedEvent;
use ratatui::Frame;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use tokio_util::sync::CancellationToken;
use tracing::warn;

use crate::bridge::HarnessBridge;
use crate::bridge::spawn_drain;
use crate::event::Event;
use crate::event::InputEvent;
use crate::event::Message;
use crate::event::TuiEvent;
use crate::layout::compute as compute_layout;
use crate::panel::Handled;
use crate::panel::Panel;
use crate::panel::PanelContext;
use crate::panel::PanelId;
use crate::panel::Placement;
use crate::panel::Plugin;
use crate::panel::PluginContext;

/// A command queued by a panel or plugin. Applied at the next frame boundary.
pub enum Command {
    Open(PanelId, Box<dyn Panel>),
    Close(PanelId),
    Focus(PanelId),
    Emit(Box<dyn Message>),
}

pub struct PanelEntry {
    pub panel: Box<dyn Panel>,
    pub placement: Placement,
}

/// Per-loop state. The runtime loop holds one of these; the [`TuiBuilder`]
/// constructs it on `build` and transfers ownership to [`Tui::run`].
pub struct Runtime {
    pub(super) bridge: HarnessBridge,
    pub(super) pending: Vec<Command>,
    pub(super) owned_by: HashMap<PanelId, HashSet<PanelId>>,
    pub(super) panels: HashMap<PanelId, PanelEntry>,
    pub(super) focus: Option<PanelId>,
    pub(super) modal_stack: Vec<PanelId>,
    pub(super) plugins: Vec<Box<dyn Plugin>>,
    pub(super) dirty: bool,
    /// Test-only: events pushed here are processed by `step()`.
    pub(super) pending_harness: VecDeque<Arc<dyn HarnessEvent>>,
    pub(super) pending_input: VecDeque<InputEvent>,
    pub(super) pending_tui: VecDeque<TuiEvent>,
    /// Set by the Ctrl+C double-press gesture, the
    /// [`Self::quit_handle`], or a closed harness stream; surfaces
    /// through `step`. The `q` and `Esc` keys do not set this flag.
    pub(super) quit_requested: bool,
    pub(super) quit_token: CancellationToken,
    /// Two-Ctrl+C-within-`DOUBLE_PRESS_WINDOW` double-press tracking.
    /// A single press (separated from the prior press by at least the
    /// window) does not quit; a second press within the window does.
    /// The field is reset (re-armed) on every press, so a slow press
    /// pattern re-starts the window.
    pub(super) last_ctrl_c_at: Option<Instant>,
}

/// Maximum gap between two Ctrl+C presses for the second to count as
/// the double-press quit gesture. Outside this window, the next press
/// re-arms [`Runtime::last_ctrl_c_at`] and the user has to press twice
/// again within the new window.
const DOUBLE_PRESS_WINDOW: Duration = Duration::from_millis(1500);

impl Runtime {
    pub fn new(bridge: HarnessBridge, plugins: Vec<Box<dyn Plugin>>) -> Self {
        Self {
            bridge,
            pending: Vec::new(),
            owned_by: HashMap::new(),
            panels: HashMap::new(),
            focus: None,
            modal_stack: Vec::new(),
            plugins,
            dirty: true,
            pending_harness: VecDeque::new(),
            pending_input: VecDeque::new(),
            pending_tui: VecDeque::new(),
            quit_requested: false,
            quit_token: CancellationToken::new(),
            last_ctrl_c_at: None,
        }
    }

    pub fn quit_handle(&self) -> QuitHandle {
        QuitHandle { token: self.quit_token.clone() }
    }

    fn request_quit(&mut self) {
        self.quit_requested = true;
        self.quit_token.cancel();
        self.dirty = true;
    }

    fn observe_quit(&mut self) -> bool {
        if self.quit_token.is_cancelled() {
            self.request_quit();
            true
        } else {
            false
        }
    }

    pub(super) fn queue_close_checked(&mut self, owner: PanelId, target: PanelId) {
        if target == owner || self.owned_by.get(&owner).is_some_and(|s| s.contains(&target)) {
            self.pending.push(Command::Close(target));
        } else {
            warn!(
                owner = owner.as_u64(),
                target = target.as_u64(),
                "close of non-owned id rejected"
            );
        }
    }

    /// Walk plugins then panels, dispatching `event` to each. Broadcast
    /// return values are ignored. Uses `mem::take` to break the borrow
    /// conflict between `&mut self.plugins[i]` and `&mut self` (the context).
    fn dispatch_broadcast(&mut self, event: &Event) {
        let mut plugins = std::mem::take(&mut self.plugins);
        for plugin in &mut plugins {
            let mut cx = PluginContext { runtime: self };
            plugin.update(event, &mut cx);
        }
        self.plugins = plugins;

        let mut panels = std::mem::take(&mut self.panels);
        let ids: Vec<PanelId> = panels.keys().copied().collect();
        for id in ids {
            if let Some(entry) = panels.get_mut(&id) {
                let mut cx = PanelContext { id, bound: None, runtime: self };
                let _ = entry.panel.update(event, &mut cx);
            }
        }
        self.panels = panels;
        self.dirty = true;
    }

    /// Direct dispatch for `Event::Input`. Returns whether the input was
    /// consumed (by a panel, a modal, or a global binding).
    fn direct(&mut self, event: &Event) -> Handled {
        // 1. Top modal (if any) captures input.
        if let Some(id) = self.modal_stack.last().copied() {
            let mut panels = std::mem::take(&mut self.panels);
            let outcome = if let Some(entry) = panels.get_mut(&id) {
                let mut cx = PanelContext { id, bound: None, runtime: self };
                entry.panel.update(event, &mut cx)
            } else {
                Handled::Ignored
            };
            self.panels = panels;
            if outcome == Handled::Consumed {
                self.dirty = true;
                return Handled::Consumed;
            }
        }
        // 2. Shell-level key pre-emption. `Char+Ctrl` is never text input — it's a shell gesture
        //    (Ctrl+C = interrupt, etc.) and routing it to a focused panel's input box would type
        //    the letter into the chat instead of triggering the shell gesture. `q` and `Esc` are
        //    intentionally NOT pre-empted here so a user typing them into a focused input panel
        //    gets the literal character.
        if let Event::Input(InputEvent::Key(k)) = event {
            if k.modifiers.contains(crossterm::event::KeyModifiers::CONTROL)
                && matches!(k.code, crossterm::event::KeyCode::Char('c'))
            {
                self.handle_ctrl_char();
                return Handled::Consumed;
            }
        }
        // 3. Focused panel (if not a modal — modals already tried above).
        if let Some(id) = self.focus {
            if !self.modal_stack.contains(&id) {
                let mut panels = std::mem::take(&mut self.panels);
                let outcome = if let Some(entry) = panels.get_mut(&id) {
                    let mut cx = PanelContext { id, bound: None, runtime: self };
                    entry.panel.update(event, &mut cx)
                } else {
                    Handled::Ignored
                };
                self.panels = panels;
                if outcome == Handled::Consumed {
                    self.dirty = true;
                    return Handled::Consumed;
                }
            }
        }
        // 4. Global key bindings. The runtime does not have global quit-on-q or quit-on-Esc
        //    bindings; only the Ctrl+C double-press quits (see step 2 above). `Tab` cycles focus.
        if let Event::Input(InputEvent::Key(k)) = event {
            if matches!(k.code, crossterm::event::KeyCode::Tab) {
                self.cycle_focus();
                self.dirty = true;
                return Handled::Consumed;
            }
        }
        Handled::Ignored
    }

    /// Handle a `Ctrl+C` event at the shell layer. Caller has already
    /// verified that the key is `Ctrl+C`; this only implements the
    /// double-press quit gesture.
    fn handle_ctrl_char(&mut self) {
        let now = Instant::now();
        let in_window =
            self.last_ctrl_c_at.is_some_and(|prev| now.duration_since(prev) < DOUBLE_PRESS_WINDOW);
        self.last_ctrl_c_at = Some(now);
        if in_window {
            self.request_quit();
        }
    }

    fn cycle_focus(&mut self) {
        let focusable: Vec<PanelId> = self
            .panels
            .iter()
            .filter(|(_, e)| !matches!(e.placement, Placement::Modal))
            .map(|(id, _)| *id)
            .collect();
        if focusable.is_empty() {
            return;
        }
        let next = match self.focus {
            Some(cur) => focusable
                .iter()
                .position(|id| *id == cur)
                .map(|i| focusable[(i + 1) % focusable.len()])
                .unwrap_or(focusable[0]),
            None => focusable[0],
        };
        let prev = self.focus;
        self.focus = Some(next);
        self.dirty = true;
        if prev != Some(next) {
            self.pending_tui.push_back(TuiEvent::FocusChanged { from: prev, to: Some(next) });
        }
    }

    /// Drain queued commands, applying them to runtime state and emitting the
    /// resulting `TuiEvent`s (PanelOpened / PanelClosed / FocusChanged).
    fn apply_commands(&mut self) {
        let cmds = std::mem::take(&mut self.pending);
        for cmd in cmds {
            match cmd {
                Command::Open(id, panel) => {
                    let placement = panel.placement();
                    self.panels.insert(id, PanelEntry { panel, placement });
                    self.dirty = true;
                    if matches!(placement, Placement::Main) && self.focus.is_none() {
                        self.focus = Some(id);
                    }
                    if matches!(placement, Placement::Modal) {
                        self.modal_stack.push(id);
                        let prev = self.focus;
                        self.focus = Some(id);
                        if prev != Some(id) {
                            self.pending_tui
                                .push_back(TuiEvent::FocusChanged { from: prev, to: Some(id) });
                        }
                    }
                    self.pending_tui.push_back(TuiEvent::PanelOpened(id));
                }
                Command::Close(id) => {
                    if self.panels.remove(&id).is_some() {
                        self.dirty = true;
                        self.owned_by.remove(&id);
                        for owned in self.owned_by.values_mut() {
                            owned.remove(&id);
                        }
                        if self.focus == Some(id) {
                            self.focus = None;
                        }
                        if let Some(pos) = self.modal_stack.iter().position(|m| *m == id) {
                            self.modal_stack.remove(pos);
                            let new_focus = self.modal_stack.last().copied().or_else(|| {
                                self.panels
                                    .iter()
                                    .find(|(_, e)| matches!(e.placement, Placement::Main))
                                    .map(|(id, _)| *id)
                            });
                            if new_focus != self.focus {
                                self.pending_tui.push_back(TuiEvent::FocusChanged {
                                    from: Some(id),
                                    to: new_focus,
                                });
                                self.focus = new_focus;
                            }
                        }
                        self.pending_tui.push_back(TuiEvent::PanelClosed(id));
                    }
                }
                Command::Focus(id) => {
                    if self.panels.contains_key(&id) && self.focus != Some(id) {
                        let prev = self.focus;
                        self.focus = Some(id);
                        self.dirty = true;
                        self.pending_tui
                            .push_back(TuiEvent::FocusChanged { from: prev, to: Some(id) });
                    }
                }
                Command::Emit(message) => {
                    self.pending_tui.push_back(TuiEvent::Message(message));
                }
            }
        }
    }
}

/// A cloneable handle that requests a [`Tui`] to quit.
///
/// Calling [`Self::quit`] is idempotent and can be done from any task or
/// thread. The next runtime step observes the cancellation and returns
/// [`StepOutcome::Quit`].
#[derive(Clone)]
pub struct QuitHandle {
    token: CancellationToken,
}

impl QuitHandle {
    /// Request that the associated TUI stop its event loop.
    pub fn quit(&self) {
        self.token.cancel();
    }

    /// Return whether a quit request has been signalled.
    pub fn is_quit_requested(&self) -> bool {
        self.token.is_cancelled()
    }
}

/// Outcome of one `Runtime::step` call. Used by both the live loop and tests.
#[derive(Debug, Default, PartialEq, Eq)]
pub enum StepOutcome {
    /// A draw should be issued (state changed or dirty).
    #[default]
    Drew,
    /// No state change; the renderer can skip this iteration.
    NoOp,
    /// A quit was requested via the Ctrl+C double-press gesture, the
    /// quit handle, or a closed harness stream; the loop should exit.
    Quit,
}

/// Public entry point. Construct via [`Tui::builder`], then `build(&harness).run().await`.
pub struct Tui {
    runtime: Runtime,
    panels_to_register: Vec<Box<dyn Panel>>,
}

impl Tui {
    pub fn builder() -> TuiBuilder {
        TuiBuilder::new()
    }

    /// Return a cloneable handle that can stop this TUI from outside its
    /// event loop.
    pub fn quit_handle(&self) -> QuitHandle {
        self.runtime.quit_handle()
    }

    /// Borrow the [`HarnessBridge`] that this TUI was built against.
    /// Mirrors [`Self::quit_handle`]: a small accessor for callers that
    /// hold a `Tui` (e.g. integration tests) and need to drive the
    /// bridge's `send` / `cancel` / `snapshot` API without re-walking
    /// the builder plumbing.
    pub fn bridge(&self) -> &HarnessBridge {
        &self.runtime.bridge
    }

    /// Run the TUI. Sets up the terminal, runs the event loop, restores the
    /// terminal on exit (RAII guard).
    pub async fn run(mut self) -> Result<()> {
        if self.runtime.observe_quit() {
            return Ok(());
        }
        let _guard = TerminalGuard::new().context("entering raw mode")?;

        let mut terminal = Terminal::new(CrosstermBackend::new(std::io::stdout()))
            .context("creating ratatui terminal")?;
        terminal.clear().ok();

        for panel in self.panels_to_register.drain(..) {
            let id = PanelId::alloc();
            self.runtime.pending.push(Command::Open(id, panel));
        }
        self.runtime.apply_commands();

        let mut harness_rx = self.runtime.bridge.harness.subscribe();
        let mut input = EventStream::new();
        let mut tick = tokio::time::interval(Duration::from_millis(100));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            let outcome = self.runtime.step(&mut harness_rx, &mut input, &mut tick).await;
            self.runtime.apply_commands();
            if matches!(outcome, StepOutcome::Quit) {
                break;
            }
            if matches!(outcome, StepOutcome::Drew) {
                terminal
                    .draw(|f| {
                        self.runtime.render(f);
                    })
                    .context("drawing frame")?;
            }
        }

        Ok(())
    }
}

impl Runtime {
    /// Drain one event (harness / input / tui / tick) and dispatch it.
    /// The caller is responsible for calling `apply_commands()` afterwards.
    pub(super) async fn step(
        &mut self,
        harness_rx: &mut tokio::sync::broadcast::Receiver<Arc<ObservedEvent>>,
        input: &mut EventStream,
        tick: &mut tokio::time::Interval,
    ) -> StepOutcome {
        if self.observe_quit() {
            return StepOutcome::Quit;
        }

        // Test seams first: drain any events the test injected.
        if let Some(ev) = self.pending_harness.pop_front() {
            self.dispatch_broadcast(&Event::Harness(ev));
            return if self.dirty { StepOutcome::Drew } else { StepOutcome::NoOp };
        }
        if let Some(ev) = self.pending_tui.pop_front() {
            self.dispatch_broadcast(&Event::Tui(ev));
            return if self.dirty { StepOutcome::Drew } else { StepOutcome::NoOp };
        }
        if let Some(ev) = self.pending_input.pop_front() {
            let ev = Event::Input(ev);
            if self.direct(&ev) == Handled::Consumed {
                if self.quit_requested {
                    return StepOutcome::Quit;
                }
                return if self.dirty { StepOutcome::Drew } else { StepOutcome::NoOp };
            }
            return StepOutcome::NoOp;
        }

        enum Source {
            Harness(Option<Arc<ObservedEvent>>),
            Input(Option<CtEvent>),
            Tick,
            Quit,
        }
        let cr = tokio::select! {
            biased;
            _ = self.quit_token.cancelled() => Source::Quit,
            res = harness_rx.recv() => Source::Harness(res.ok()),
            ce = input.next() => Source::Input(ce.and_then(|r| r.ok())),
            _ = tick.tick() => Source::Tick,
        };
        match cr {
            Source::Harness(Some(he)) => {
                // The TUI broadcast path is event-only: only the inner
                // trait object reaches plugins and panels. Bus-allocated
                // sequences belong to the harness-driver stream
                // (see `harness-driver::stream::EventStream`), not to
                // panels. Plugins needing cursor-aware behavior should
                // construct their own `harness.subscribe()`.
                self.dispatch_broadcast(&Event::Harness(he.event.clone()));
                if self.dirty { StepOutcome::Drew } else { StepOutcome::NoOp }
            }
            Source::Harness(None) => {
                self.request_quit();
                StepOutcome::Quit
            }
            Source::Quit => {
                self.request_quit();
                StepOutcome::Quit
            }
            Source::Input(Some(ct)) => {
                match ct {
                    CtEvent::Key(k) => {
                        if self.direct(&Event::Input(InputEvent::Key(k))) == Handled::Consumed
                            && self.quit_requested
                        {
                            return StepOutcome::Quit;
                        }
                    }
                    CtEvent::Mouse(m) => {
                        let _ = self.direct(&Event::Input(InputEvent::Mouse(m)));
                    }
                    CtEvent::Paste(s) => {
                        let _ = self.direct(&Event::Input(InputEvent::Paste(s)));
                    }
                    CtEvent::Resize(_, _) => self.dirty = true,
                    CtEvent::FocusGained | CtEvent::FocusLost => {}
                }
                if self.quit_requested {
                    StepOutcome::Quit
                } else if self.dirty {
                    StepOutcome::Drew
                } else {
                    StepOutcome::NoOp
                }
            }
            Source::Input(None) => StepOutcome::NoOp,
            Source::Tick => {
                self.dispatch_broadcast(&Event::Tui(TuiEvent::Tick));
                if self.dirty { StepOutcome::Drew } else { StepOutcome::NoOp }
            }
        }
    }
}

/// RAII guard: restore terminal on drop (including panic).
struct TerminalGuard {
    active: bool,
}

impl TerminalGuard {
    fn new() -> Result<Self> {
        crossterm::terminal::enable_raw_mode().context("enable_raw_mode")?;
        let mut stdout = std::io::stdout();
        crossterm::execute!(
            stdout,
            crossterm::event::EnableMouseCapture,
            crossterm::terminal::EnterAlternateScreen,
        )
        .context("entering alternate screen")?;
        Ok(Self { active: true })
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        let mut stdout = std::io::stdout();
        let _ = crossterm::execute!(
            stdout,
            crossterm::event::DisableMouseCapture,
            crossterm::terminal::LeaveAlternateScreen,
        );
        let _ = crossterm::terminal::disable_raw_mode();
    }
}

/// Builder for [`Tui`]. Collects panels and plugins, then `build` borrows the
/// harness to wire up the bridge and drain task.
pub struct TuiBuilder {
    plugins: Vec<Box<dyn Plugin>>,
    panels: Vec<Box<dyn Panel>>,
}

impl Default for TuiBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl TuiBuilder {
    pub fn new() -> Self {
        Self { plugins: Vec::new(), panels: Vec::new() }
    }

    pub fn plugin(&mut self, p: Box<dyn Plugin>) -> &mut Self {
        self.plugins.push(p);
        self
    }

    pub fn panel(&mut self, p: Box<dyn Panel>) -> &mut Self {
        self.panels.push(p);
        self
    }

    pub fn build(self, harness: &Harness) -> Tui {
        let harness = Arc::new(harness.clone());
        let (bridge, rx) = HarnessBridge::new(harness.clone());
        drop(spawn_drain(harness.clone(), rx));
        let runtime = Runtime::new(bridge, self.plugins);
        Tui { runtime, panels_to_register: self.panels }
    }
}

/// Production embedding surface for non-terminal TUI hosts.
///
/// Always available. Mirrors the runtime setup the live
/// [`Tui`] event loop uses (`TuiBuilder::build`), but lets a caller
/// drive [`Runtime`] directly without going through the ratatui
/// event loop.
pub mod embedded {
    use std::sync::Arc;

    use harness_core::Harness;

    use super::HarnessBridge;
    use super::Plugin;
    use super::Runtime;
    pub use super::StepOutcome;
    use super::spawn_drain;
    pub use crate::layout::Placed;

    /// Build a runtime wired to `harness` with `plugins` installed,
    /// and spawn the bridge drain task so any panel whose `update`
    /// calls `cx.harness().enqueue_delivery(...)` actually delivers.
    ///
    /// The drain's `JoinHandle` is dropped via [`drop`] (rather than
    /// `let _ =`) to satisfy `clippy::let_underscore_future`; the
    /// harness outlives any caller that holds the runtime, and the
    /// channel closes when the runtime drops, ending the task.
    pub fn with(harness: Arc<Harness>, plugins: Vec<Box<dyn Plugin>>) -> Runtime {
        let (bridge, rx) = HarnessBridge::new(harness.clone());
        drop(spawn_drain(harness, rx));
        Runtime::new(bridge, plugins)
    }
}

/// Always-public methods on [`Runtime`].
///
/// These are reachable without the `test-utils` feature. Reachable
/// from both the live [`crate::runtime::Tui`] event loop and any
/// external embedder that drives [`Runtime`] directly.
impl Runtime {
    /// Inject a harness event to be processed on the next `step_one`.
    pub fn inject_harness(&mut self, ev: Arc<dyn HarnessEvent>) {
        self.pending_harness.push_back(ev);
    }
    /// Inject an input event to be processed on the next `step_one`.
    pub fn inject_input(&mut self, ev: InputEvent) {
        self.pending_input.push_back(ev);
    }
    /// Process one injected event (or return `NoOp` if none pending).
    /// Returns the step outcome. Use [`commit_commands`] afterwards.
    pub fn step_one(&mut self) -> StepOutcome {
        if self.observe_quit() {
            return StepOutcome::Quit;
        }
        if let Some(ev) = self.pending_harness.pop_front() {
            self.dispatch_broadcast(&Event::Harness(ev));
        } else if let Some(ev) = self.pending_tui.pop_front() {
            self.dispatch_broadcast(&Event::Tui(ev));
        } else if let Some(ev) = self.pending_input.pop_front() {
            let ev = Event::Input(ev);
            if self.direct(&ev) == Handled::Consumed && self.quit_requested {
                Runtime::apply_commands(self);
                return StepOutcome::Quit;
            }
        } else {
            return StepOutcome::NoOp;
        }
        if self.dirty { StepOutcome::Drew } else { StepOutcome::NoOp }
    }
    /// Apply pending commands and dispatch the auto-generated TuiEvents
    /// (PanelOpened, PanelClosed, FocusChanged) to plugins/panels,
    /// draining the TuiEvent queue.
    ///
    /// Callers typically invoke this once per
    /// [`step_one`](Self::step_one) to keep panel state and TuiEvent
    /// consumers in sync after dispatching any injected events.
    /// Calling it again without new work is a no-op.
    pub fn commit_commands(&mut self) {
        Runtime::apply_commands(self);
        while let Some(ev) = self.pending_tui.pop_front() {
            self.dispatch_broadcast(&Event::Tui(ev));
        }
    }
    pub fn open_panel(&mut self, panel: Box<dyn Panel>) -> PanelId {
        let id = PanelId::alloc();
        self.pending.push(Command::Open(id, panel));
        id
    }
    /// True when the runtime has dirty state that [`Self::render`] would
    /// draw. Read-only predicate; embedded hosts use this to decide
    /// whether to issue a terminal draw call at all (TestBackend
    /// clears the framebuffer on every draw).
    pub fn should_redraw(&self) -> bool {
        self.dirty
    }

    /// Render the current panel set into `f`. Iterates the placed
    /// panels, calls each panel's `draw`, then clears the dirty flag.
    /// Returns whether anything was drawn so callers can skip the
    /// terminal draw entirely when not dirty.
    pub fn render(&mut self, f: &mut Frame) -> bool {
        if !self.dirty {
            return false;
        }
        let placed = compute_layout(self, f.area());
        for p in &placed {
            if let Some(entry) = self.panels.get_mut(&p.id) {
                entry.panel.draw(f, p.area, p.focused);
            }
        }
        self.dirty = false;
        true
    }
    /// Single-step body fused with a render: `step_one` →
    /// `commit_commands` → `render(f)`. Returns the [`StepOutcome`]
    /// from `step_one` so callers can detect `Quit`; render is
    /// internal to the runtime.
    pub fn step_and_render(&mut self, f: &mut Frame) -> StepOutcome {
        let outcome = self.step_one();
        self.commit_commands();
        let _ = self.render(f);
        outcome
    }
    pub fn bridge(&self) -> &crate::bridge::HarnessBridge {
        &self.bridge
    }
}

/// Test injection API. Lets integration tests construct a runtime,
/// inject events, and step the dispatch loop without a real terminal
/// or harness. Gated behind `feature = "test-utils"` (always available
/// in-crate under `cargo test`).
#[doc(hidden)]
#[cfg(any(test, feature = "test-utils"))]
pub mod test_seam {
    pub use super::StepOutcome;
    use super::*;
    use crate::event::Message;
    pub use crate::layout::Placed;

    /// Build a runtime wired to a fresh empty harness with no plugins.
    /// Used by the in-crate unit tests; consumers outside the crate
    /// should use [`super::embedded::with`] to attach their own harness
    /// and plugin list.
    pub fn runtime() -> Runtime {
        let harness: Arc<Harness> = Arc::new(Harness::builder().build());
        let (bridge, _rx) = HarnessBridge::new(harness);
        Runtime::new(bridge, Vec::new())
    }

    pub fn alloc_panel() -> PanelId {
        PanelId::alloc()
    }

    impl Runtime {
        /// Inject a tui event to be processed on the next `step_one`.
        pub fn inject_tui(&mut self, ev: TuiEvent) {
            self.pending_tui.push_back(ev);
        }
        /// Test-only entry to the id-ownership close check.
        pub fn queue_close_checked_pub(&mut self, owner: PanelId, target: PanelId) {
            self.queue_close_checked(owner, target);
        }
        pub fn focus(&self) -> Option<PanelId> {
            self.focus
        }
        pub fn panels(&self) -> &HashMap<PanelId, PanelEntry> {
            &self.panels
        }
        pub fn modal_stack(&self) -> &[PanelId] {
            &self.modal_stack
        }
        pub fn close_panel(&mut self, id: PanelId) {
            self.pending.push(Command::Close(id));
        }
        pub fn focus_panel(&mut self, id: PanelId) {
            self.pending.push(Command::Focus(id));
        }
        pub fn emit(&mut self, message: Box<dyn Message>) {
            self.pending.push(Command::Emit(message));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::time::Duration;

    use crossterm::event::KeyCode;
    use crossterm::event::KeyEvent;
    use crossterm::event::KeyModifiers;
    use harness_core::AgentId;

    use super::*;
    use crate::event::InputEvent;

    fn ctrl_c() -> InputEvent {
        InputEvent::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL))
    }

    fn key(code: KeyCode) -> InputEvent {
        InputEvent::Key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    /// A single Ctrl+C within the double-press window does not quit and
    /// re-arms the window so a third press also does not quit until a
    /// second press within the new window arrives.
    #[tokio::test(flavor = "current_thread")]
    async fn single_ctrl_c_does_not_quit() {
        let mut rt = test_seam::runtime();
        rt.inject_input(ctrl_c());
        let _ = rt.step_one();
        assert!(!rt.quit_requested, "single Ctrl+C must not quit");
        assert!(rt.last_ctrl_c_at.is_some(), "first press must arm the window");
    }

    /// Two Ctrl+C presses within [`super::DOUBLE_PRESS_WINDOW`] quit.
    #[tokio::test(flavor = "current_thread")]
    async fn double_ctrl_c_within_window_quits() {
        let mut rt = test_seam::runtime();
        rt.inject_input(ctrl_c());
        let first = rt.step_one();
        assert!(!rt.quit_requested, "first press must not quit on its own");

        rt.inject_input(ctrl_c());
        let second = rt.step_one();
        // The second press is consumed by the global binding AND
        // sets `quit_requested`; `step_one` then returns `Quit`.
        assert_eq!(second, StepOutcome::Quit);
        assert!(rt.quit_requested);
        // The first step is whatever the runtime returned for a no-op
        // input-only iteration that did not commit quit.
        let _ = first;
    }

    /// A second press whose gap exceeds [`super::DOUBLE_PRESS_WINDOW`]
    /// re-arms the window instead of quitting; the user must press
    /// twice again within the new window.
    #[tokio::test(flavor = "current_thread")]
    async fn ctrl_c_outside_window_rearms_without_quitting() {
        let mut rt = test_seam::runtime();
        rt.last_ctrl_c_at = Some(
            std::time::Instant::now() - super::DOUBLE_PRESS_WINDOW - Duration::from_millis(100),
        );
        rt.inject_input(ctrl_c());
        let outcome = rt.step_one();
        assert_ne!(outcome, StepOutcome::Quit, "press outside window must not quit");
        assert!(rt.last_ctrl_c_at.is_some(), "press outside window must still arm a fresh window");
    }

    /// `q` is not a global quit binding. When no panel is focused
    /// and the user types `q`, the runtime returns `Ignored` and
    /// does not set `quit_requested`.
    #[tokio::test(flavor = "current_thread")]
    async fn q_does_not_quit() {
        let mut rt = test_seam::runtime();
        rt.inject_input(key(KeyCode::Char('q')));
        let outcome = rt.step_one();
        assert_ne!(outcome, StepOutcome::Quit);
        assert!(!rt.quit_requested);
    }

    /// `Esc` is not a global quit binding. When no panel is focused
    /// and the user types `Esc`, the runtime returns `Ignored` and
    /// does not set `quit_requested`.
    #[tokio::test(flavor = "current_thread")]
    async fn esc_does_not_quit() {
        let mut rt = test_seam::runtime();
        rt.inject_input(key(KeyCode::Esc));
        let outcome = rt.step_one();
        assert_ne!(outcome, StepOutcome::Quit);
        assert!(!rt.quit_requested);
    }

    /// A char key that is not `Tab` or `Ctrl+C` is ignored at the
    /// global binding layer (the panel's `update` handles it instead).
    #[tokio::test(flavor = "current_thread")]
    async fn non_quit_key_falls_through() {
        let mut rt = test_seam::runtime();
        rt.inject_input(key(KeyCode::Char('a')));
        let outcome = rt.step_one();
        assert_ne!(outcome, StepOutcome::Quit);
        assert!(!rt.quit_requested);
        assert!(
            rt.last_ctrl_c_at.is_none(),
            "non-Ctrl+C keys must not arm the double-press window"
        );
    }

    /// Regression for the user-reported scenario: when a `ConversationPanel`
    /// is focused (the production case in `examples/agent-cli`), pressing
    /// `Ctrl+C` twice in quick succession must reach the runtime's
    /// global binding and quit — the panel's input box must NOT swallow
    /// the event as text.
    #[tokio::test(flavor = "current_thread")]
    async fn ctrl_c_quits_even_with_focused_conversation_panel() {
        use crate::builtins::ConversationPanel;
        let mut rt = test_seam::runtime();
        rt.open_panel(Box::new(ConversationPanel::new(AgentId::alloc())));
        rt.commit_commands();
        rt.inject_input(ctrl_c());
        let first = rt.step_one();
        assert!(!rt.quit_requested, "first press must arm the window without quitting");
        assert_ne!(first, StepOutcome::Quit);

        rt.inject_input(ctrl_c());
        let second = rt.step_one();
        assert_eq!(
            second,
            StepOutcome::Quit,
            "second press within DOUBLE_PRESS_WINDOW must quit even with a focused panel"
        );
        assert!(rt.quit_requested);
    }

    // ------------------------------------------------------------------
    // Tests moved from `crates/frontend-tui/tests/runtime.rs` so they
    // compile under `cfg(any(test, feature = "test-utils"))` instead of
    // needing an integration-test special case. They share the runtime's
    // own `test_seam` module and stay co-located with the dispatcher.
    // ------------------------------------------------------------------

    use std::any::Any;

    use harness_core::Event as HarnessEvent;
    use harness_core::event::AgentSpawned;
    use harness_core::event::MessageAppended;
    use ratatui::Frame;
    use ratatui::layout::Rect;

    use crate::Constraint;
    use crate::Event;
    use crate::Handled;
    use crate::Panel;
    use crate::PanelContext;
    use crate::Placement;
    use crate::Side;
    use crate::TuiEvent;
    use crate::event::Message;

    #[derive(Clone)]
    struct RecordingPanel {
        // Tests construct one shared `Arc<Mutex<...>>` per panel so the
        // panel's recorded events are inspectable from outside without a
        // panel-downcast seam.
        events: Arc<Mutex<Vec<String>>>,
    }

    impl RecordingPanel {
        fn new(events: Arc<Mutex<Vec<String>>>) -> Self {
            Self { events }
        }
    }

    impl Panel for RecordingPanel {
        fn placement(&self) -> Placement {
            Placement::Main
        }

        fn update(&mut self, event: &Event, _cx: &mut PanelContext<'_>) -> Handled {
            let mut events = self.events.lock().expect("recording lock poisoned");
            match event {
                Event::Harness(_) => events.push("harness".into()),
                Event::Tui(_) => events.push("tui".into()),
                Event::Input(_) => events.push("input".into()),
            }
            Handled::Ignored
        }

        fn draw(&mut self, _frame: &mut Frame, _area: Rect, _focused: bool) {}
    }

    fn spawn_event(agent: AgentId) -> Arc<dyn HarnessEvent> {
        Arc::new(AgentSpawned { agent, parent: None, policy: "Chat".into() })
            as Arc<dyn HarnessEvent>
    }

    fn appended_event(agent: AgentId) -> Arc<dyn HarnessEvent> {
        let message = harness_core::Message::user("hi");
        Arc::new(MessageAppended { agent, message: Arc::new(message) }) as Arc<dyn HarnessEvent>
    }

    #[tokio::test(flavor = "current_thread")]
    async fn panels_receive_broadcast_harness_events() {
        let mut rt = test_seam::runtime();
        let events = Arc::new(Mutex::new(Vec::new()));
        let _id = rt.open_panel(Box::new(RecordingPanel::new(Arc::clone(&events))));
        rt.commit_commands();

        rt.inject_harness(spawn_event(AgentId::alloc()));
        rt.inject_harness(appended_event(AgentId::alloc()));
        let _ = rt.step_one();
        let _ = rt.step_one();
        rt.commit_commands();

        let recorded = events.lock().expect("recording lock poisoned");
        let harness_events: Vec<&String> =
            recorded.iter().filter(|e| e.as_str() == "harness").collect();
        assert_eq!(harness_events, vec![&"harness".to_string(), &"harness".to_string()]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn plugin_uses_tui_message_open_variant() {
        struct MyMsg;
        impl Message for MyMsg {
            fn as_any(&self) -> &dyn Any {
                self
            }
        }
        let mut rt = test_seam::runtime();
        rt.open_panel(Box::new(RecordingPanel::new(Arc::new(Mutex::new(Vec::new())))));
        rt.commit_commands();
        rt.emit(Box::new(MyMsg));
        rt.commit_commands();
        let _ = rt.step_one();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn id_ownership_rule_rejects_orphan_close() {
        let mut rt = test_seam::runtime();
        let a = rt.open_panel(Box::new(RecordingPanel::new(Arc::new(Mutex::new(Vec::new())))));
        let b = rt.open_panel(Box::new(RecordingPanel::new(Arc::new(Mutex::new(Vec::new())))));
        rt.commit_commands();
        assert!(rt.panels().contains_key(&a));
        assert!(rt.panels().contains_key(&b));

        rt.queue_close_checked_pub(a, b);
        rt.commit_commands();
        assert!(rt.panels().contains_key(&b), "B must survive A's close attempt");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn panel_opens_and_focuses_on_first_main() {
        let mut rt = test_seam::runtime();
        let id = rt.open_panel(Box::new(RecordingPanel::new(Arc::new(Mutex::new(Vec::new())))));
        rt.commit_commands();
        assert_eq!(rt.focus(), Some(id));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn modal_opens_then_close_restores_focus() {
        let mut rt = test_seam::runtime();
        let main = rt.open_panel(Box::new(RecordingPanel::new(Arc::new(Mutex::new(Vec::new())))));
        rt.commit_commands();
        struct ModalPanel;
        impl Panel for ModalPanel {
            fn placement(&self) -> Placement {
                Placement::Modal
            }
            fn update(&mut self, _e: &Event, _cx: &mut PanelContext<'_>) -> Handled {
                Handled::Ignored
            }
            fn draw(&mut self, _f: &mut Frame, _a: Rect, _focused: bool) {}
        }
        let modal = rt.open_panel(Box::new(ModalPanel));
        rt.commit_commands();
        assert_eq!(rt.focus(), Some(modal));
        assert_eq!(rt.modal_stack(), &[modal]);
        rt.close_panel(modal);
        rt.commit_commands();
        assert_eq!(rt.focus(), Some(main));
        assert!(rt.modal_stack().is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn broadcast_tui_event_reaches_every_panel() {
        let mut rt = test_seam::runtime();
        let events_a = Arc::new(Mutex::new(Vec::new()));
        let events_b = Arc::new(Mutex::new(Vec::new()));
        let events_c = Arc::new(Mutex::new(Vec::new()));
        rt.open_panel(Box::new(RecordingPanel::new(Arc::clone(&events_a))));
        rt.open_panel(Box::new(RecordingPanel::new(Arc::clone(&events_b))));
        rt.open_panel(Box::new(RecordingPanel::new(Arc::clone(&events_c))));
        rt.commit_commands();
        rt.inject_tui(TuiEvent::Tick);
        let _ = rt.step_one();
        let count =
            events_a.lock().expect("lock poisoned").iter().filter(|e| e.as_str() == "tui").count()
                + events_b
                    .lock()
                    .expect("lock poisoned")
                    .iter()
                    .filter(|e| e.as_str() == "tui")
                    .count()
                + events_c
                    .lock()
                    .expect("lock poisoned")
                    .iter()
                    .filter(|e| e.as_str() == "tui")
                    .count();
        assert!(count >= 3, "expected at least 3 tui events, got {count}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn sidebar_placement_does_not_become_focusable_until_cycle() {
        struct SidebarPanel;
        impl Panel for SidebarPanel {
            fn placement(&self) -> Placement {
                Placement::Sidebar { side: Side::Left, width: Constraint::Percent(20) }
            }
            fn update(&mut self, _event: &Event, _cx: &mut PanelContext<'_>) -> Handled {
                Handled::Ignored
            }
            fn draw(&mut self, _frame: &mut Frame, _area: Rect, _focused: bool) {}
        }
        let mut rt = test_seam::runtime();
        let _sidebar_id = rt.open_panel(Box::new(SidebarPanel));
        let main_id =
            rt.open_panel(Box::new(RecordingPanel::new(Arc::new(Mutex::new(Vec::new())))));
        rt.commit_commands();
        // The focused id must be the main panel opened second; the
        // sidebar must not steal initial focus. We verify the id
        // directly (rather than inspecting panel internals).
        let focused_id = rt.focus().expect("a main panel must receive initial focus");
        assert_eq!(focused_id, main_id);
    }
}
