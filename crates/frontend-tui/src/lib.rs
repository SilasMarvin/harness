//! Ratatui/crossterm terminal frontend for the harness.
//!
//! Implements the spec's §3 event model and §4 dispatch loop. The crate is a peer
//! of `harness-core`: it observes the harness event stream and submits actions
//! through [`HarnessBridge`]; it never writes into the harness event bus.

pub mod bridge;
pub mod builtins;
pub mod event;
pub mod layout;
pub mod panel;
pub mod runtime;

pub use bridge::BridgeError;
pub use bridge::HarnessBridge;
pub use event::Event;
pub use event::HarnessEvent;
pub use event::InputEvent;
pub use event::Message;
pub use event::TuiEvent;
pub use panel::Constraint;
pub use panel::Handled;
pub use panel::Panel;
pub use panel::PanelContext;
pub use panel::PanelId;
pub use panel::Placement;
pub use panel::Plugin;
pub use panel::PluginContext;
pub use panel::Side;
pub use runtime::QuitHandle;
pub use runtime::Tui;
pub use runtime::TuiBuilder;
pub use runtime::embedded;
#[doc(hidden)]
#[cfg(any(test, feature = "test-utils"))]
pub use runtime::test_seam;
