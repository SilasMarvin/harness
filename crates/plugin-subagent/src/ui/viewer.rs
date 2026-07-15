//! Modal panel that renders the live transcript of one or more spawned
//! sub-agents. The plugin half (`SubAgentUi`) opens one of these whenever a
//! child agent is spawned.

use std::sync::Arc;

use frontend_tui::Panel;
use frontend_tui::PanelContext;
use frontend_tui::Placement;
use frontend_tui::event::Event;
use frontend_tui::event::InputEvent;
use frontend_tui::panel::Handled;
use harness_core::AgentId;
use harness_core::content::Role;
use harness_core::content::Text as HText;
use harness_core::content::ToolUse;
use harness_core::event::AgentFinished;
use harness_core::event::MessageAppended;
use harness_core::event::TextDelta;
use harness_core::event::TurnCompleted;
use ratatui::Frame;
use ratatui::layout::Constraint;
use ratatui::layout::Direction;
use ratatui::layout::Layout;
use ratatui::layout::Margin;
use ratatui::layout::Rect;
use ratatui::widgets::Block;
use ratatui::widgets::Borders;
use ratatui::widgets::List;
use ratatui::widgets::ListItem;
use ratatui::widgets::Paragraph;
use ratatui::widgets::Wrap;

#[derive(Clone, Debug)]
pub struct SubAgentState {
    pub agent: AgentId,
    pub policy: String,
    pub done: bool,
    pub lines: Vec<String>,
    pub tail: Option<String>,
    pub last_turn: u32,
}

impl SubAgentState {
    fn new(agent: AgentId, policy: impl Into<String>) -> Self {
        Self {
            agent,
            policy: policy.into(),
            done: false,
            lines: Vec::new(),
            tail: None,
            last_turn: 0,
        }
    }
}

pub struct SubAgentViewer {
    agents: Vec<SubAgentState>,
    focus: usize,
    scroll: usize,
}

impl SubAgentViewer {
    pub fn new(seed_agent: AgentId, seed_policy: impl Into<String>) -> Self {
        Self { agents: vec![SubAgentState::new(seed_agent, seed_policy)], focus: 0, scroll: 0 }
    }

    /// Test-only: append an agent row without going through `AgentSpawned`.
    /// The plugin path constructs viewers from spawn events instead.
    pub fn add_agent(&mut self, agent: AgentId, policy: &str) {
        self.agents.push(SubAgentState::new(agent, policy));
    }

    fn active(&self) -> Option<&SubAgentState> {
        self.agents.get(self.focus)
    }

    pub fn tracked(&self) -> Vec<(AgentId, &str, bool)> {
        self.agents.iter().map(|s| (s.agent, s.policy.as_str(), s.done)).collect()
    }

    pub fn focus(&self) -> usize {
        self.focus
    }

    pub fn active_lines(&self) -> Vec<String> {
        self.active().map(|s| s.lines.clone()).unwrap_or_default()
    }

    fn handle_key(&mut self, k: &crossterm::event::KeyEvent, cx: &mut PanelContext<'_>) -> Handled {
        use crossterm::event::KeyCode;
        match k.code {
            KeyCode::Tab => {
                if !self.agents.is_empty() {
                    self.focus = (self.focus + 1) % self.agents.len();
                    self.scroll = 0;
                }
                Handled::Consumed
            }
            KeyCode::Esc | KeyCode::Char('q') => {
                cx.close_self();
                Handled::Consumed
            }
            KeyCode::PageUp => {
                self.scroll = self.scroll.saturating_add(5);
                Handled::Consumed
            }
            KeyCode::PageDown => {
                self.scroll = self.scroll.saturating_sub(5);
                Handled::Consumed
            }
            _ => Handled::Ignored,
        }
    }

    fn handle_harness(&mut self, he: &Arc<dyn harness_core::Event>) {
        let agent = he.agent();
        let Some(state) = self.agents.iter_mut().find(|s| s.agent == agent) else {
            return;
        };

        if let Some(ma) = he.as_any().downcast_ref::<MessageAppended>() {
            let prefix = if ma.message.role == Role::USER {
                "user"
            } else if ma.message.role == Role::ASSISTANT {
                "mod>"
            } else {
                ma.message.role.as_str()
            };
            let mut used_tail = false;
            for (i, b) in ma.message.content.iter().enumerate() {
                if let Some(t) = b.as_any().downcast_ref::<HText>() {
                    if i == 0 && state.tail.as_deref() == Some(t.text.as_str()) {
                        if let Some(tail) = state.tail.take() {
                            state.lines.push(format!("{prefix} {tail}"));
                        }
                        used_tail = true;
                    } else {
                        state.lines.push(format!("{prefix} {}", t.text));
                    }
                } else if let Some(tu) = b.as_any().downcast_ref::<ToolUse>() {
                    state.lines.push(format!("    → {} {}", tu.name, tu.input));
                }
            }
            if !used_tail {
                state.tail = None;
            }
            self.scroll = 0;
        } else if let Some(td) = he.as_any().downcast_ref::<TextDelta>() {
            let tail = state.tail.get_or_insert_with(String::new);
            tail.push_str(&td.text);
        } else if let Some(tc) = he.as_any().downcast_ref::<TurnCompleted>() {
            state.last_turn = tc.turn;
            state.lines.push(format!("    [turn {} done: {}]", tc.turn, tc.stop));
            self.scroll = 0;
        } else if let Some(af) = he.as_any().downcast_ref::<AgentFinished>() {
            state.done = true;
            if let Some(tail) = state.tail.take() {
                state.lines.push(format!("mod> {tail}"));
            }
            let suffix = match &af.error {
                Some(e) => format!(" [error: {e}]"),
                None => String::new(),
            };
            state.lines.push(format!("    [finished{suffix}]"));
            self.scroll = 0;
        }
    }
}

impl Panel for SubAgentViewer {
    fn placement(&self) -> Placement {
        Placement::Modal
    }

    fn update(&mut self, event: &Event, cx: &mut PanelContext<'_>) -> Handled {
        match event {
            Event::Harness(he) => {
                self.handle_harness(he);
                Handled::Ignored
            }
            Event::Input(InputEvent::Key(k)) => self.handle_key(k, cx),
            _ => Handled::Ignored,
        }
    }

    fn draw(&mut self, frame: &mut Frame, area: Rect, _focused: bool) {
        let outer = Block::default().borders(Borders::ALL).title(format!(
            "sub-agents ({} running) — Tab cycle, Esc close",
            self.agents.iter().filter(|a| !a.done).count(),
        ));
        frame.render_widget(outer, area);

        let inner = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(3), Constraint::Min(1)])
            .split(area.inner(Margin { vertical: 1, horizontal: 1 }));

        let items: Vec<ListItem> = self
            .agents
            .iter()
            .enumerate()
            .map(|(i, s)| {
                let marker = if i == self.focus { "▶" } else { " " };
                let status = if s.done { "done" } else { "running" };
                ListItem::new(format!("{marker} {} #{} [{}]", s.policy, s.agent.as_u64(), status))
            })
            .collect();
        frame.render_widget(List::new(items), inner[0]);

        let mut body: Vec<String> = self.active().map(|s| s.lines.clone()).unwrap_or_default();
        if let Some(tail) = self.active().and_then(|s| s.tail.clone()) {
            body.push(format!("... {tail}"));
        }
        let paragraph = Paragraph::new(body.join("\n"))
            .wrap(Wrap { trim: false })
            .block(Block::default().borders(Borders::ALL).title("transcript"));
        frame.render_widget(paragraph, inner[1]);
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use crossterm::event::KeyCode;
    use crossterm::event::KeyEvent;
    use crossterm::event::KeyModifiers;
    use frontend_tui::InputEvent;
    use frontend_tui::PanelId;
    use frontend_tui::runtime::Runtime;
    use frontend_tui::test_seam;
    use harness_core::content::Message;
    use harness_core::event::AgentFinished;
    use harness_core::event::MessageAppended;
    use harness_core::event::TextDelta;

    use super::SubAgentViewer;

    fn viewer<'a>(rt: &'a Runtime, id: PanelId) -> &'a SubAgentViewer {
        rt.panels()
            .get(&id)
            .expect("panel registered")
            .panel
            .as_any()
            .downcast_ref::<SubAgentViewer>()
            .expect("SubAgentViewer downcast")
    }

    fn step(rt: &mut Runtime) {
        for _ in 0..16 {
            if matches!(rt.step_one(), test_seam::StepOutcome::NoOp) {
                break;
            }
        }
        rt.commit_commands();
    }

    fn tab() -> InputEvent {
        InputEvent::Key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE))
    }

    #[tokio::test]
    async fn text_delta_appends_to_tail_message_appended_commits() {
        let mut rt = test_seam::runtime();
        let agent = harness_core::AgentId::alloc();
        let id = rt.open_panel(Box::new(SubAgentViewer::new(agent, "researcher")));
        rt.commit_commands();

        rt.inject_harness(Arc::new(MessageAppended {
            agent,
            message: Arc::new(Message::user("hi")),
        }));
        rt.inject_harness(Arc::new(TextDelta { agent, text: "abc".into() }));
        rt.inject_harness(Arc::new(TextDelta { agent, text: "def".into() }));
        rt.inject_harness(Arc::new(MessageAppended {
            agent,
            message: Arc::new(Message::assistant("abcdef")),
        }));
        step(&mut rt);

        let v = viewer(&rt, id);
        let tracked = v.tracked();
        assert_eq!(tracked.len(), 1);
        assert_eq!(tracked[0].0, agent);

        let lines = v.active_lines();
        assert!(lines.iter().any(|l| l == "user hi"), "missing user line: {lines:?}");
        assert!(lines.iter().any(|l| l == "mod> abcdef"), "missing assistant line: {lines:?}");
        assert!(
            !lines.iter().any(|l| l.contains("abc") && !l.contains("abcdef")),
            "stray delta line: {lines:?}"
        );
        let abcdef_count = lines.iter().filter(|l| l.contains("abcdef")).count();
        assert_eq!(abcdef_count, 1, "duplicate abcdef: {lines:?}");
    }

    #[tokio::test]
    async fn tab_cycles_focus_when_multiple_agents() {
        let mut rt = test_seam::runtime();
        let a1 = harness_core::AgentId::alloc();
        let a2 = harness_core::AgentId::alloc();

        let mut seed = SubAgentViewer::new(a1, "Worker");
        seed.add_agent(a2, "Other");
        let id = rt.open_panel(Box::new(seed));
        rt.commit_commands();

        assert_eq!(viewer(&rt, id).focus(), 0);

        rt.inject_input(tab());
        step(&mut rt);
        assert_eq!(viewer(&rt, id).focus(), 1);

        rt.inject_input(tab());
        step(&mut rt);
        assert_eq!(viewer(&rt, id).focus(), 0);
    }

    #[tokio::test]
    async fn agent_finished_marks_done() {
        let mut rt = test_seam::runtime();
        let agent = harness_core::AgentId::alloc();
        let id = rt.open_panel(Box::new(SubAgentViewer::new(agent, "researcher")));
        rt.commit_commands();

        rt.inject_harness(Arc::new(AgentFinished { agent, error: None }));
        step(&mut rt);

        let tracked = viewer(&rt, id).tracked();
        assert_eq!(tracked.len(), 1);
        assert!(tracked[0].2, "expected done=true after AgentFinished");
    }
}
