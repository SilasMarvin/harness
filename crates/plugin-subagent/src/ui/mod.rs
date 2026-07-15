//! Frontend half of the subagent plugin. SubAgentUi watches harness events
//! for sub-agent spawns and opens a SubAgentViewer modal.

pub mod plugin;
pub mod viewer;

pub use plugin::SubAgentUi;
pub use viewer::SubAgentState;
pub use viewer::SubAgentViewer;
