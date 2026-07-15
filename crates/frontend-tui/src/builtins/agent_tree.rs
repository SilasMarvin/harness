use std::collections::HashMap;

use harness_core::AgentId;
use harness_core::event::AgentFinished;
use harness_core::event::AgentSpawned;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::Line;
use ratatui::widgets::Block;
use ratatui::widgets::Borders;
use ratatui::widgets::List;
use ratatui::widgets::ListItem;

use crate::event::Event;
use crate::event::InputEvent;
use crate::panel::Constraint;
use crate::panel::Handled;
use crate::panel::Panel;
use crate::panel::PanelContext;
use crate::panel::Placement;
use crate::panel::Side;

struct Row {
    id: AgentId,
    policy: String,
    depth: usize,
    done: bool,
    has_error: bool,
}

pub struct AgentTreePanel {
    rows: Vec<Row>,
    by_id: HashMap<AgentId, usize>,
    selected: usize,
}

impl AgentTreePanel {
    pub fn new(_root: AgentId) -> Self {
        Self { rows: Vec::new(), by_id: HashMap::new(), selected: 0 }
    }

    pub fn rows(&self) -> Vec<(AgentId, usize, bool)> {
        self.rows.iter().map(|r| (r.id, r.depth, r.done)).collect()
    }

    pub fn selected(&self) -> AgentId {
        self.rows[self.selected].id
    }

    fn depth_for(&self, parent: Option<AgentId>) -> usize {
        match parent {
            Some(p) => self.by_id.get(&p).map(|&i| self.rows[i].depth + 1).unwrap_or(0),
            None if self.rows.is_empty() => 0,
            None => 1,
        }
    }
}

impl Panel for AgentTreePanel {
    fn placement(&self) -> Placement {
        Placement::Sidebar { side: Side::Right, width: Constraint::Percent(30) }
    }

    fn update(&mut self, event: &Event, _cx: &mut PanelContext<'_>) -> Handled {
        match event {
            Event::Harness(ev) => {
                if let Some(spawn) = ev.as_any().downcast_ref::<AgentSpawned>() {
                    let depth = self.depth_for(spawn.parent);
                    let idx = self.rows.len();
                    self.by_id.insert(spawn.agent, idx);
                    self.rows.push(Row {
                        id: spawn.agent,
                        policy: spawn.policy.clone(),
                        depth,
                        done: false,
                        has_error: false,
                    });
                    Handled::Consumed
                } else if let Some(fin) = ev.as_any().downcast_ref::<AgentFinished>() {
                    if let Some(&idx) = self.by_id.get(&fin.agent) {
                        self.rows[idx].done = true;
                        self.rows[idx].has_error = fin.error.is_some();
                    }
                    Handled::Consumed
                } else {
                    Handled::Ignored
                }
            }
            Event::Input(InputEvent::Key(key)) => {
                use crossterm::event::KeyCode;
                match key.code {
                    KeyCode::Down
                        if !self.rows.is_empty() && self.selected + 1 < self.rows.len() =>
                    {
                        self.selected += 1;
                        Handled::Consumed
                    }
                    KeyCode::Up if self.selected > 0 => {
                        self.selected -= 1;
                        Handled::Consumed
                    }
                    _ => Handled::Ignored,
                }
            }
            _ => Handled::Ignored,
        }
    }

    fn draw(&mut self, frame: &mut Frame, area: Rect, _focused: bool) {
        let items: Vec<ListItem> = self
            .rows
            .iter()
            .enumerate()
            .map(|(i, row)| {
                let indent = "  ".repeat(row.depth);
                let marker = if i == self.selected { '>' } else { ' ' };
                let tag = if row.has_error {
                    " [error]"
                } else if row.done {
                    " [done]"
                } else {
                    ""
                };
                let text =
                    format!("{}{}{} #{}{}", indent, marker, row.policy, row.id.as_u64(), tag);
                ListItem::new(Line::from(text))
            })
            .collect();

        let list = List::new(items).block(Block::default().borders(Borders::ALL).title("agents"));
        frame.render_widget(list, area);
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::runtime::Runtime;
    use crate::runtime::test_seam;

    fn panel(rt: &Runtime, id: crate::panel::PanelId) -> &AgentTreePanel {
        rt.panels()
            .get(&id)
            .expect("panel still registered")
            .panel
            .as_any()
            .downcast_ref::<AgentTreePanel>()
            .expect("AgentTreePanel downcast")
    }

    fn step(rt: &mut Runtime) {
        for _ in 0..16 {
            if matches!(rt.step_one(), test_seam::StepOutcome::NoOp) {
                break;
            }
        }
        rt.commit_commands();
    }

    #[tokio::test]
    async fn spawn_event_adds_row_with_depth_zero() {
        let mut rt = test_seam::runtime();
        let root = AgentId::alloc();
        let id = rt.open_panel(Box::new(AgentTreePanel::new(root)));
        rt.commit_commands();

        let agent = AgentId::alloc();
        rt.inject_harness(Arc::new(AgentSpawned { agent, parent: None, policy: "Chat".into() }));
        step(&mut rt);

        let rows = panel(&rt, id).rows();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].0, agent);
        assert_eq!(rows[0].1, 0);
        assert!(!rows[0].2);
    }

    #[tokio::test]
    async fn child_inherits_parent_depth_plus_one() {
        let mut rt = test_seam::runtime();
        let root = AgentId::alloc();
        let id = rt.open_panel(Box::new(AgentTreePanel::new(root)));
        rt.commit_commands();

        let root_agent = AgentId::alloc();
        let child = AgentId::alloc();
        rt.inject_harness(Arc::new(AgentSpawned {
            agent: root_agent,
            parent: None,
            policy: "Root".into(),
        }));
        rt.inject_harness(Arc::new(AgentSpawned {
            agent: child,
            parent: Some(root_agent),
            policy: "Worker".into(),
        }));
        step(&mut rt);

        let rows = panel(&rt, id).rows();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].0, root_agent);
        assert_eq!(rows[0].1, 0);
        assert_eq!(rows[1].0, child);
        assert_eq!(rows[1].1, 1);
    }

    #[tokio::test]
    async fn finished_marks_row_done() {
        let mut rt = test_seam::runtime();
        let root = AgentId::alloc();
        let id = rt.open_panel(Box::new(AgentTreePanel::new(root)));
        rt.commit_commands();

        let agent = AgentId::alloc();
        rt.inject_harness(Arc::new(AgentSpawned { agent, parent: None, policy: "Chat".into() }));
        rt.inject_harness(Arc::new(AgentFinished { agent, error: None }));
        step(&mut rt);

        let rows = panel(&rt, id).rows();
        assert_eq!(rows.len(), 1);
        assert!(rows[0].2);
    }
}
