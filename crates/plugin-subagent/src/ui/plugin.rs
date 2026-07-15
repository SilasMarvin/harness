//! Plugin that opens a SubAgentViewer modal whenever a sub-agent is spawned.

use frontend_tui::Event;
use frontend_tui::Plugin;
use frontend_tui::PluginContext;
use harness_core::event::AgentSpawned;

use crate::ui::viewer::SubAgentViewer;

#[derive(Default)]
pub struct SubAgentUi;

impl Plugin for SubAgentUi {
    fn update(&mut self, event: &Event, cx: &mut PluginContext<'_>) {
        if let Event::Harness(he) = event {
            if let Some(spawn) = he.as_any().downcast_ref::<AgentSpawned>() {
                if spawn.parent.is_some() {
                    cx.open(Box::new(SubAgentViewer::new(spawn.agent, spawn.policy.clone())));
                }
            }
        }
    }
}
