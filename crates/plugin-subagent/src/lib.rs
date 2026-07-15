//! Reference plugin: a harness tool that spawns a "researcher" sub-agent
//! plus a frontend viewer plugin (SubAgentUi) that opens a modal whenever
//! one is spawned.

pub mod tool;
pub mod ui;

use std::sync::Arc;

use harness_core::Agent;
use harness_core::Provider;
pub use tool::researcher_tool;
pub use ui::SubAgentUi;

/// Wire both halves onto `agent` and `tui` in one call. The provider is
/// passed separately because the sub-agent uses it directly (without going
/// through the parent's model-call terminal).
pub fn install(
    agent: Agent,
    tui: &mut frontend_tui::TuiBuilder,
    provider: Arc<dyn Provider>,
) -> Agent {
    tui.plugin(Box::new(SubAgentUi));
    agent.tool(researcher_tool(provider))
}
