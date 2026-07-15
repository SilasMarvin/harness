//! Built-in panels shipped by the crate as ordinary `Panel`s.

pub mod agent_tree;
pub mod conversation;
pub mod status_bar;

pub use agent_tree::AgentTreePanel;
pub use conversation::ConversationPanel;
pub use status_bar::StatusBar;
