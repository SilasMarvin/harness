//! Frontend event enum and its three sources.
//!
//! One enum, three sources, two dispatch modes (broadcast vs directed).
//! The harness `Event` trait is re-exported as [`HarnessEvent`] so the frontend
//! enum can be called `Event` without a name clash.

use std::any::Any;
use std::sync::Arc;

use crossterm::event::KeyEvent;
use crossterm::event::MouseEvent;
pub use harness_core::Event as HarnessEvent;

use crate::panel::PanelId;

/// A frontend event, with three disjoint sources.
///
/// `Harness` and `Tui` are broadcast to every plugin and panel in registration
/// order. `Input` is directed: it goes to the top modal (if any), then the
/// focused panel, then bubbles to global bindings on `Handled::Ignored`.
pub enum Event {
    /// Observation from the harness event stream.
    ///
    /// The bus-allocated [`harness_core::event_envelope::Sequence`]
    /// is intentionally stripped before the TUI broadcast reaches
    /// plugins and panels; callers see only the inner
    /// `Arc<dyn HarnessEvent>` trait object. Plugin authors who want
    /// cursor-aware behavior should construct their own
    /// `harness.subscribe()` and read
    /// [`harness_core::event_envelope::ObservedEvent`] directly.
    Harness(Arc<dyn HarnessEvent>),
    /// Frontend-internal lifecycle event.
    Tui(TuiEvent),
    /// Terminal input. Never broadcast; routed via [`crate::runtime::Runtime::direct`].
    Input(InputEvent),
}

/// Frontend-internal lifecycle event. Closed control set plus the open
/// [`TuiEvent::Message`] escape hatch for plugin-defined panel messages.
pub enum TuiEvent {
    /// A new panel appeared in the panel set.
    PanelOpened(PanelId),
    /// A panel left the panel set.
    PanelClosed(PanelId),
    /// The focused panel changed (or was set / cleared).
    FocusChanged { from: Option<PanelId>, to: Option<PanelId> },
    /// Periodic tick driving animation/spinners.
    Tick,
    /// Plugin-defined panel↔panel message.
    Message(Box<dyn Message>),
}

/// Terminal input that the crossterm stream produced.
pub enum InputEvent {
    Key(KeyEvent),
    Mouse(MouseEvent),
    Paste(String),
}

/// Open, downcastable panel↔panel message. Carry arbitrary plugin state between
/// panels without expanding [`TuiEvent`].
pub trait Message: Any + Send {
    fn as_any(&self) -> &dyn Any;
}
