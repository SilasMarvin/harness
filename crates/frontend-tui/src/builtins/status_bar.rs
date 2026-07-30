use std::collections::HashMap;

use harness_core::AgentId;
use harness_core::event::AgentFinished;
use harness_core::event::AgentSpawned;
use harness_core::event::TurnCompleted;
use harness_core::event::TurnStarted;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::Line;
use ratatui::widgets::Block;
use ratatui::widgets::Borders;
use ratatui::widgets::Paragraph;

use crate::event::Event;
use crate::event::TuiEvent;
use crate::panel::Handled;
use crate::panel::Panel;
use crate::panel::PanelContext;
use crate::panel::Placement;

pub struct StatusBar {
    live_agents: usize,
    last_turn: HashMap<AgentId, u32>,
    last_stop: HashMap<AgentId, String>,
    tick_count: u64,
}

impl StatusBar {
    pub fn new() -> Self {
        Self { live_agents: 0, last_turn: HashMap::new(), last_stop: HashMap::new(), tick_count: 0 }
    }

    pub fn live(&self) -> usize {
        self.live_agents
    }

    pub fn tick_count(&self) -> u64 {
        self.tick_count
    }

    pub fn last_stop_for(&self, agent: AgentId) -> Option<&str> {
        self.last_stop.get(&agent).map(String::as_str)
    }

    pub fn last_turn_for(&self, agent: AgentId) -> Option<u32> {
        self.last_turn.get(&agent).copied()
    }

    fn render_line(&self) -> Line<'static> {
        let mut parts: Vec<String> = Vec::with_capacity(4);
        parts.push(format!("live: {}", self.live_agents));
        parts.push(format!("tick: {}", self.tick_count));
        if let Some(stop) = self.last_stop.values().next() {
            parts.push(format!("last: {}", stop));
        }
        if let Some(turn) = self.last_turn.values().next() {
            parts.push(format!("turn: {}", turn));
        }
        Line::from(parts.join("  ‖  "))
    }
}

impl Default for StatusBar {
    fn default() -> Self {
        Self::new()
    }
}

impl Panel for StatusBar {
    fn placement(&self) -> Placement {
        Placement::Status
    }

    fn update(&mut self, event: &Event, _cx: &mut PanelContext<'_>) -> Handled {
        match event {
            Event::Harness(ev) => {
                if let Some(e) = ev.as_any().downcast_ref::<AgentSpawned>() {
                    self.live_agents += 1;
                    let _ = e;
                } else if ev.as_any().is::<AgentFinished>() {
                    self.live_agents = self.live_agents.saturating_sub(1);
                } else if let Some(e) = ev.as_any().downcast_ref::<TurnStarted>() {
                    self.last_turn.insert(e.agent, e.turn);
                } else if let Some(e) = ev.as_any().downcast_ref::<TurnCompleted>() {
                    self.last_stop.insert(e.agent, e.stop.clone());
                } else {
                    return Handled::Ignored;
                }
            }
            Event::Tui(TuiEvent::Tick) => {
                self.tick_count += 1;
            }
            _ => return Handled::Ignored,
        }
        Handled::Consumed
    }

    fn draw(&mut self, frame: &mut Frame, area: Rect, _focused: bool) {
        let bar = Paragraph::new(self.render_line())
            .block(Block::default().borders(Borders::ALL).title("status"));
        frame.render_widget(bar, area);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use harness_core::AgentId;
    use harness_core::Event as HarnessEvent;
    use harness_core::event::AgentFinished;
    use harness_core::event::AgentSpawned;
    use harness_core::event::TurnCompleted;
    use harness_core::event::TurnStarted;

    use super::*;
    use crate::panel::PanelContext;
    use crate::panel::PanelId;
    use crate::runtime::test_seam;

    /// Drive `panel.update` directly with a runtime-backed `PanelContext`,
    /// then drop the context so the panel can be inspected field-by-field.
    fn feed(panel: &mut StatusBar, events: &[Arc<dyn HarnessEvent>]) {
        let mut rt = test_seam::runtime();
        for ev in events {
            let mut cx = PanelContext { id: PanelId::alloc(), bound: None, runtime: &mut rt };
            let event = Event::Harness(Arc::clone(ev));
            panel.update(&event, &mut cx);
        }
    }

    fn feed_tui(panel: &mut StatusBar, tui: TuiEvent) {
        let mut rt = test_seam::runtime();
        let mut cx = PanelContext { id: PanelId::alloc(), bound: None, runtime: &mut rt };
        let event = Event::Tui(tui);
        panel.update(&event, &mut cx);
    }

    fn spawn(agent: AgentId) -> Arc<dyn HarnessEvent> {
        Arc::new(AgentSpawned { agent, parent: None, policy: "Chat".into() })
    }

    #[tokio::test]
    async fn agent_spawn_increments_live() {
        let mut bar = StatusBar::new();
        let agent = AgentId::alloc();
        feed(&mut bar, &[spawn(agent)]);
        assert_eq!(bar.live_agents, 1);

        feed(&mut bar, &[spawn(agent)]);
        assert_eq!(bar.live_agents, 2);
    }

    #[tokio::test]
    async fn agent_finished_decrements_live() {
        let mut bar = StatusBar::new();
        let agent = AgentId::alloc();
        feed(&mut bar, &[spawn(agent), spawn(AgentId::alloc())]);
        assert_eq!(bar.live_agents, 2);

        feed(&mut bar, &[Arc::new(AgentFinished { agent, error: None })]);
        assert_eq!(bar.live_agents, 1);
    }

    #[tokio::test]
    async fn turn_started_and_completed_update_last() {
        let mut bar = StatusBar::new();
        let agent = AgentId::alloc();
        feed(
            &mut bar,
            &[
                Arc::new(TurnStarted { agent, turn: 3 }),
                Arc::new(TurnCompleted { agent, turn: 3, stop: "end_turn".into() }),
            ],
        );
        assert_eq!(bar.last_turn.get(&agent).copied(), Some(3));
        assert_eq!(bar.last_stop.get(&agent).map(String::as_str), Some("end_turn"));
    }

    #[tokio::test]
    async fn tick_increments_tick_count() {
        let mut bar = StatusBar::new();
        feed_tui(&mut bar, TuiEvent::Tick);
        feed_tui(&mut bar, TuiEvent::Tick);
        feed_tui(&mut bar, TuiEvent::Tick);
        assert_eq!(bar.tick_count, 3);
    }
}
