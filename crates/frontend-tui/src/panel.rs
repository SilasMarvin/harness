//! Panel and plugin traits, opaque panel ids, placement enum, and the
//! runtime-backed contexts both update methods receive.

use std::any::Any;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use harness_core::AgentId;
use ratatui::Frame;
use ratatui::layout::Rect;

use crate::bridge::HarnessBridge;
use crate::event::Event;
use crate::event::Message;
use crate::runtime::Command;
use crate::runtime::Runtime;

static PANEL_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Opaque, runtime-allocated panel id.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct PanelId(u64);

impl PanelId {
    pub fn alloc() -> Self {
        PanelId(PANEL_COUNTER.fetch_add(1, Ordering::Relaxed))
    }
    pub fn as_u64(self) -> u64 {
        self.0
    }
}

/// Which edge a [`Placement::Sidebar`] is anchored to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    Left,
    Right,
}

/// Width constraint for [`Placement::Sidebar`].
#[derive(Clone, Copy, Debug)]
pub enum Constraint {
    Percent(u16),
    Length(u16),
}

/// Where the runtime should place a panel on the frame.
#[derive(Clone, Copy, Debug)]
pub enum Placement {
    /// Central content area. Multiple Main panels share the remaining area.
    Main,
    /// Anchored to a side, sized by a [`Constraint`].
    Sidebar { side: Side, width: Constraint },
    /// Centred overlay that captures input; stackable.
    Modal,
    /// One-line bar at the bottom of the frame.
    Status,
}

/// Result of an `update` call. Meaningful only for `Event::Input` — broadcast
/// events ignore the return value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Handled {
    Consumed,
    Ignored,
}

/// Frontend registration unit. Reacts to broadcast events; spawns top-level
/// panels. Never draws.
pub trait Plugin {
    fn update(&mut self, event: &Event, cx: &mut PluginContext<'_>);
}

/// Live, drawable component. Its struct is its model; `update` is the update
/// step; `draw` is the view step.
pub trait Panel: Any {
    fn placement(&self) -> Placement;
    /// Return value matters only for `Event::Input`. Broadcast events ignore it.
    fn update(&mut self, event: &Event, cx: &mut PanelContext<'_>) -> Handled;
    fn draw(&mut self, frame: &mut Frame, area: Rect, focused: bool);
}

#[cfg(any(test, feature = "test-utils"))]
pub mod test_utils {
    use std::any::Any;

    use super::Panel;

    pub trait PanelDowncast {
        fn as_any(&self) -> &dyn Any;
    }

    impl PanelDowncast for dyn Panel {
        fn as_any(&self) -> &dyn Any {
            self
        }
    }
}

/// Per-call context handed to [`Plugin::update`]. Backed by `&mut Runtime`.
///
/// `open` returns the new [`PanelId`] synchronously so the plugin can hold a
/// handle to what it spawned; the panel itself appears next frame.
pub struct PluginContext<'a> {
    pub(super) runtime: &'a mut Runtime,
}

impl PluginContext<'_> {
    /// Queue an `Open` command; returns the panel id allocated for it.
    pub fn open(&mut self, panel: Box<dyn Panel>) -> PanelId {
        let id = PanelId::alloc();
        self.runtime.pending.push(Command::Open(id, panel));
        id
    }

    /// Queue a `Close` command for `id`. Plugins may close any id.
    pub fn close(&mut self, id: PanelId) {
        self.runtime.pending.push(Command::Close(id));
    }

    pub fn harness(&self) -> &HarnessBridge {
        &self.runtime.bridge
    }
}

/// Per-call context handed to [`Panel::update`]. Backed by `&mut Runtime`.
pub struct PanelContext<'a> {
    pub id: PanelId,
    /// Optional agent id the panel is about. `None` unless the panel was
    /// opened with a binding the runtime knows about.
    pub bound: Option<AgentId>,
    pub(super) runtime: &'a mut Runtime,
}

impl PanelContext<'_> {
    pub fn id(&self) -> PanelId {
        self.id
    }

    /// Queue an `Open` command for a sub-panel; returns the id allocated for
    /// it. The runtime records the new id as owned by the calling panel so
    /// the id-ownership rule covers it.
    pub fn open(&mut self, panel: Box<dyn Panel>) -> PanelId {
        let id = PanelId::alloc();
        self.runtime.owned_by.entry(self.id).or_default().insert(id);
        self.runtime.pending.push(Command::Open(id, panel));
        id
    }

    /// Queue a `Close` for `id` if the calling panel owns it (or is it).
    /// Non-owned ids are silently dropped with a warn.
    pub fn close(&mut self, id: PanelId) {
        self.runtime.queue_close_checked(self.id, id);
    }

    /// Sugar for `close(self.id)`.
    pub fn close_self(&mut self) {
        self.runtime.queue_close_checked(self.id, self.id);
    }

    /// Queue a focus change to `id`.
    pub fn focus(&mut self, id: PanelId) {
        self.runtime.pending.push(Command::Focus(id));
    }

    /// Queue a [`crate::event::TuiEvent::Message`] broadcast.
    pub fn emit(&mut self, message: Box<dyn Message>) {
        self.runtime.pending.push(Command::Emit(message));
    }

    pub fn harness(&self) -> &HarnessBridge {
        &self.runtime.bridge
    }
}
