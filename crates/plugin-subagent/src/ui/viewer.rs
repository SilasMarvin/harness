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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeyOutcome {
    Consumed,
    Ignored,
    /// Caller must close this panel via `PanelContext::close_self`.
    /// Kept distinct so the public `update` can reach a `PanelContext`
    /// for this branch alone, while private helpers stay
    /// `PanelContext`-free and directly testable.
    CloseSelf,
}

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

    fn handle_key(&mut self, k: &crossterm::event::KeyEvent) -> KeyOutcome {
        use crossterm::event::KeyCode;
        match k.code {
            KeyCode::Tab => {
                if !self.agents.is_empty() {
                    self.focus = (self.focus + 1) % self.agents.len();
                    self.scroll = 0;
                }
                KeyOutcome::Consumed
            }
            KeyCode::Esc | KeyCode::Char('q') => KeyOutcome::CloseSelf,
            KeyCode::PageUp => {
                self.scroll = self.scroll.saturating_add(5);
                KeyOutcome::Consumed
            }
            KeyCode::PageDown => {
                self.scroll = self.scroll.saturating_sub(5);
                KeyOutcome::Consumed
            }
            _ => KeyOutcome::Ignored,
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
            Event::Input(InputEvent::Key(k)) => match self.handle_key(k) {
                KeyOutcome::Consumed => Handled::Consumed,
                KeyOutcome::Ignored => Handled::Ignored,
                KeyOutcome::CloseSelf => {
                    cx.close_self();
                    Handled::Consumed
                }
            },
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
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use crossterm::event::KeyCode;
    use crossterm::event::KeyEvent;
    use crossterm::event::KeyModifiers;
    use harness_core::content::Message;
    use harness_core::event::AgentFinished;
    use harness_core::event::MessageAppended;
    use harness_core::event::TextDelta;

    use super::KeyOutcome;
    use super::SubAgentViewer;

    fn tab() -> KeyEvent {
        KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE)
    }

    #[tokio::test]
    async fn text_delta_appends_to_tail_message_appended_commits() {
        let agent = harness_core::AgentId::alloc();
        let mut v = SubAgentViewer::new(agent, "researcher");

        let user = Arc::new(MessageAppended { agent, message: Arc::new(Message::user("hi")) })
            as Arc<dyn harness_core::Event>;
        let delta_a =
            Arc::new(TextDelta { agent, text: "abc".into() }) as Arc<dyn harness_core::Event>;
        let delta_b =
            Arc::new(TextDelta { agent, text: "def".into() }) as Arc<dyn harness_core::Event>;
        let assistant =
            Arc::new(MessageAppended { agent, message: Arc::new(Message::assistant("abcdef")) })
                as Arc<dyn harness_core::Event>;
        v.handle_harness(&user);
        v.handle_harness(&delta_a);
        v.handle_harness(&delta_b);
        v.handle_harness(&assistant);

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
        let a1 = harness_core::AgentId::alloc();
        let a2 = harness_core::AgentId::alloc();

        let mut v = SubAgentViewer::new(a1, "Worker");
        v.add_agent(a2, "Other");

        assert_eq!(v.focus(), 0);

        let key = tab();
        assert_eq!(v.handle_key(&key), KeyOutcome::Consumed);
        assert_eq!(v.focus(), 1);

        assert_eq!(v.handle_key(&key), KeyOutcome::Consumed);
        assert_eq!(v.focus(), 0);
    }

    #[tokio::test]
    async fn esc_requests_close_through_key_outcome() {
        let agent = harness_core::AgentId::alloc();
        let mut v = SubAgentViewer::new(agent, "researcher");
        let key = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
        assert_eq!(v.handle_key(&key), KeyOutcome::CloseSelf);
    }

    #[tokio::test]
    async fn agent_finished_marks_done() {
        let agent = harness_core::AgentId::alloc();
        let mut v = SubAgentViewer::new(agent, "researcher");
        let finished =
            Arc::new(AgentFinished { agent, error: None }) as Arc<dyn harness_core::Event>;
        v.handle_harness(&finished);

        let tracked = v.tracked();
        assert_eq!(tracked.len(), 1);
        assert!(tracked[0].2, "expected done=true after AgentFinished");
    }
}
