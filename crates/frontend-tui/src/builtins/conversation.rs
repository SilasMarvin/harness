use std::collections::VecDeque;
use std::sync::Arc;

use crossterm::event::KeyCode;
use harness_core::AgentId;
use harness_core::Event as CoreEvent;
use harness_core::HistorySnapshot;
use harness_core::content::Block;
use harness_core::content::Message;
use harness_core::content::Reasoning as HReasoning;
use harness_core::content::Role;
use harness_core::content::Text as HText;
use harness_core::content::ToolResult;
use harness_core::content::ToolUse;
use harness_core::content::content_text;
use harness_core::event::AgentFinished;
use harness_core::event::MessageAppended;
use harness_core::event::ReasoningDelta;
use harness_core::event::TextDelta;
use harness_core::event::TurnCompleted;
use ratatui::Frame;
use ratatui::layout::Constraint;
use ratatui::layout::Direction;
use ratatui::layout::Layout;
use ratatui::layout::Rect;
use ratatui::text::Line;
use ratatui::widgets::Block as TuiBlock;
use ratatui::widgets::Paragraph;

use crate::event::Event;
use crate::event::InputEvent;
use crate::panel::Handled;
use crate::panel::Panel;
use crate::panel::PanelContext;
use crate::panel::Placement;

pub struct ConversationPanel {
    pub agent: AgentId,
    lines: VecDeque<Line<'static>>,
    in_flight_assistant: Option<String>,
    /// Live reasoning accumulator. Mirrors [`Self::in_flight_assistant`]
    /// so reasoning surfaces on its own line in real time without
    /// driving `TextDelta` events. Flushes into a `reasoning: ...` line
    /// on `TurnCompleted` (parallel to the assistant-flush path).
    in_flight_reasoning: Option<String>,
    input: String,
    scroll: usize,
    history: Vec<String>,
    history_pos: Option<usize>,
    finished: bool,
}

impl ConversationPanel {
    pub fn new(agent: AgentId) -> Self {
        Self {
            agent,
            lines: VecDeque::new(),
            in_flight_assistant: None,
            in_flight_reasoning: None,
            input: String::new(),
            scroll: 0,
            history: Vec::new(),
            history_pos: None,
            finished: false,
        }
    }

    pub fn with_snapshot(agent: AgentId, snapshot: Arc<HistorySnapshot>) -> Self {
        let mut panel = Self::new(agent);
        for message in &snapshot.messages {
            panel.append_message(message);
        }
        panel
    }

    pub fn lines(&self) -> Vec<String> {
        self.display_lines()
            .iter()
            .map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect())
            .collect()
    }

    pub fn input(&self) -> &str {
        &self.input
    }

    fn display_lines(&self) -> Vec<Line<'static>> {
        let mut lines: Vec<_> = self.lines.iter().cloned().collect();
        if let Some(text) = &self.in_flight_reasoning {
            push_labeled(&mut lines, "reasoning: ", text);
        }
        if let Some(text) = &self.in_flight_assistant {
            push_labeled(&mut lines, "assistant: ", text);
        }
        lines
    }

    fn append_message(&mut self, message: &Message) {
        if message.role == Role::USER {
            self.append_content("user: ", &message.content);
        } else if message.role == Role::ASSISTANT {
            let live = self.in_flight_assistant.take();
            self.append_assistant(message, live);
        } else if message.role == Role::TOOL {
            self.append_tool_results(&message.content);
        } else {
            self.append_content(&format!("{}: ", message.role.as_str()), &message.content);
        }
    }

    fn append_assistant(&mut self, message: &Message, live: Option<String>) {
        let mut used_live = false;
        let mut had_text = false;
        for block in &message.content {
            if let Some(text) = block.as_any().downcast_ref::<HText>() {
                had_text = true;
                let text = if !used_live {
                    match live.as_deref() {
                        Some(streamed) if streamed == text.text => {
                            used_live = true;
                            streamed
                        }
                        _ => text.text.as_str(),
                    }
                } else {
                    text.text.as_str()
                };
                push_labeled(&mut self.lines, "assistant: ", text);
            } else if let Some(reasoning) = block.as_any().downcast_ref::<HReasoning>() {
                push_labeled(&mut self.lines, "reasoning: ", &reasoning.text);
            } else if let Some(tool) = block.as_any().downcast_ref::<ToolUse>() {
                self.lines.push_back(Line::from(format!(
                    "assistant tool-use: {} {}",
                    tool.name, tool.input
                )));
            }
        }
        if !had_text {
            if let Some(text) = live {
                push_labeled(&mut self.lines, "assistant: ", &text);
            }
        }
    }

    fn append_content(&mut self, prefix: &str, content: &[Box<dyn Block>]) {
        push_labeled(&mut self.lines, prefix, &content_text(content));
    }

    fn append_tool_results(&mut self, content: &[Box<dyn Block>]) {
        for block in content {
            if let Some(result) = block.as_any().downcast_ref::<ToolResult>() {
                let prefix = if result.is_error { "tool error: " } else { "tool: " };
                let text = content_text(&result.content);
                if text.is_empty() {
                    self.lines.push_back(Line::from(format!("{}{}", prefix, result.id)));
                } else {
                    push_labeled(&mut self.lines, prefix, &text);
                }
            } else if let Some(text) = block.as_any().downcast_ref::<HText>() {
                push_labeled(&mut self.lines, "tool: ", &text.text);
            }
        }
    }

    fn send_input(&mut self, cx: &PanelContext<'_>) {
        let text = std::mem::take(&mut self.input);
        if !text.is_empty() {
            self.history.push(text.clone());
        }
        self.history_pos = None;
        let content: harness_core::Content = vec![Box::new(HText { text })];
        cx.harness().send(self.agent, content);
    }

    fn history_up(&mut self) {
        if self.history.is_empty() {
            return;
        }
        let pos = self.history_pos.unwrap_or(self.history.len()).saturating_sub(1);
        self.input = self.history[pos].clone();
        self.history_pos = Some(pos);
    }

    fn history_down(&mut self) {
        let Some(pos) = self.history_pos else { return };
        if pos + 1 < self.history.len() {
            self.history_pos = Some(pos + 1);
            self.input = self.history[pos + 1].clone();
        } else {
            self.history_pos = None;
            self.input.clear();
        }
    }

    fn handle_input(&mut self, code: KeyCode, cx: &PanelContext<'_>) -> Handled {
        match code {
            KeyCode::Enter => self.send_input(cx),
            KeyCode::Backspace => {
                self.input.pop();
            }
            KeyCode::Char(ch) => {
                if self.input.len() + ch.len_utf8() <= 4096 {
                    self.input.push(ch);
                }
            }
            KeyCode::Up => self.history_up(),
            KeyCode::Down => self.history_down(),
            KeyCode::PageUp => self.scroll = self.scroll.saturating_sub(3),
            KeyCode::PageDown => self.scroll = self.scroll.saturating_add(3),
            KeyCode::Esc => {
                self.input.clear();
                self.history_pos = None;
            }
            _ => return Handled::Ignored,
        }
        Handled::Consumed
    }

    fn handle_core_event(&mut self, event: &dyn CoreEvent) -> Handled {
        if event.agent() != self.agent {
            return Handled::Ignored;
        }
        if let Some(event) = event.as_any().downcast_ref::<MessageAppended>() {
            self.append_message(&event.message);
        } else if let Some(event) = event.as_any().downcast_ref::<TextDelta>() {
            self.in_flight_assistant.get_or_insert_with(String::new).push_str(&event.text);
        } else if let Some(event) = event.as_any().downcast_ref::<ReasoningDelta>() {
            // Reasoning lives in its own buffer so live reasoning updates
            // render on a distinct line; reasoning MUST NOT accumulate
            // into the assistant bubble (SC-5 / SC-6).
            self.in_flight_reasoning.get_or_insert_with(String::new).push_str(&event.text);
        } else if let Some(event) = event.as_any().downcast_ref::<AgentFinished>() {
            self.finished = event.error.is_some();
        } else if event.as_any().is::<TurnCompleted>() {
            // Flush reasoning first so the "reasoning: ..." line precedes
            // the final "assistant: ..." line in the rendered transcript.
            if let Some(text) = self.in_flight_reasoning.take() {
                push_labeled(&mut self.lines, "reasoning: ", &text);
            }
            if let Some(text) = self.in_flight_assistant.take() {
                push_labeled(&mut self.lines, "assistant: ", &text);
            }
        } else {
            return Handled::Ignored;
        }
        Handled::Consumed
    }
}

fn push_labeled<L>(lines: &mut L, prefix: &str, text: &str)
where
    L: Extend<Line<'static>>,
{
    let mut parts = text.lines();
    if let Some(first) = parts.next() {
        lines.extend(std::iter::once(Line::from(format!("{}{}", prefix, first))));
        for part in parts {
            lines.extend(std::iter::once(Line::from(format!(
                "{}{}",
                " ".repeat(prefix.chars().count()),
                part
            ))));
        }
    } else {
        lines.extend(std::iter::once(Line::from(prefix.to_string())));
    }
}

impl Panel for ConversationPanel {
    fn placement(&self) -> Placement {
        Placement::Main
    }

    fn update(&mut self, event: &Event, cx: &mut PanelContext<'_>) -> Handled {
        match event {
            Event::Input(InputEvent::Key(key)) => self.handle_input(key.code, cx),
            Event::Harness(event) => self.handle_core_event(event.as_ref()),
            _ => Handled::Ignored,
        }
    }

    fn draw(&mut self, frame: &mut Frame, area: Rect, focused: bool) {
        let [transcript_area, input_area] = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(1), Constraint::Length(3)])
            .areas(area);
        let transcript = Paragraph::new(self.display_lines())
            .block(TuiBlock::bordered().title(format!("Agent {}", self.agent.as_u64())))
            .scroll((self.scroll.min(u16::MAX as usize) as u16, 0));
        frame.render_widget(transcript, transcript_area);

        let mut input = self.input.clone();
        if focused {
            input.push('▌');
        }
        let title = if self.finished { "finished" } else { "input" };
        let input_widget = Paragraph::new(input).block(TuiBlock::bordered().title(title));
        frame.render_widget(input_widget, input_area);
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_populates_prior_user_and_assistant_lines() {
        let agent = AgentId::alloc();
        let snapshot = Arc::new(HistorySnapshot {
            messages: vec![
                Arc::new(Message::user("prior question")),
                Arc::new(Message::assistant("prior answer")),
            ],
            turn: 1,
        });
        let panel = ConversationPanel::with_snapshot(agent, snapshot);
        assert_eq!(
            panel.lines(),
            vec!["user: prior question".to_string(), "assistant: prior answer".to_string()]
        );
    }

    #[test]
    fn feed_message_appended_renders_user_line() {
        let agent = AgentId::alloc();
        let mut panel = ConversationPanel::new(agent);
        let event = MessageAppended { agent, message: std::sync::Arc::new(Message::user("hi")) };
        panel.handle_core_event(&event);
        assert!(panel.lines().last().is_some_and(|line| line.contains("hi")));
    }

    #[test]
    fn text_delta_accumulates_in_flight_bubble() {
        let agent = AgentId::alloc();
        let mut panel = ConversationPanel::new(agent);
        panel.handle_core_event(&TextDelta { agent, text: "a".into() });
        panel.handle_core_event(&TextDelta { agent, text: "b".into() });
        panel.handle_core_event(&MessageAppended {
            agent,
            message: std::sync::Arc::new(Message::assistant("ab")),
        });
        let assistant: Vec<_> =
            panel.lines().into_iter().filter(|line| line.contains("assistant:")).collect();
        assert_eq!(assistant.len(), 1);
        assert!(assistant[0].contains("ab"));
    }

    #[test]
    fn inject_text_appends_to_input_field() {
        let mut panel = ConversationPanel::new(AgentId::alloc());
        panel.input.push('h');
        panel.input.push('i');
        assert_eq!(panel.input(), "hi");
    }

    #[test]
    fn reasoning_block_renders_as_distinct_line() {
        let agent = AgentId::alloc();
        let mut panel = ConversationPanel::new(agent);
        let message = Message {
            role: Role::ASSISTANT,
            content: vec![
                Box::new(HReasoning { text: "let me think".into() }),
                Box::new(HText { text: "the answer is 42".into() }),
            ],
        };
        panel.handle_core_event(&MessageAppended { agent, message: std::sync::Arc::new(message) });
        let lines = panel.lines();
        let reasoning: Vec<_> = lines.iter().filter(|line| line.contains("reasoning:")).collect();
        let assistant: Vec<_> = lines.iter().filter(|line| line.contains("assistant:")).collect();
        assert_eq!(reasoning.len(), 1);
        assert!(reasoning[0].contains("let me think"));
        assert_eq!(assistant.len(), 1);
        assert!(assistant[0].contains("the answer is 42"));
        // Reasoning must never appear under the "assistant:" prefix.
        for line in &assistant {
            assert!(
                !line.contains("let me think"),
                "reasoning leaked into assistant prose: {line}"
            );
        }
    }

    #[test]
    fn reasoning_does_not_leak_into_in_flight_text_delta() {
        let agent = AgentId::alloc();
        let mut panel = ConversationPanel::new(agent);
        // Even with no TextDelta events fired, the in-flight bubble must
        // remain empty once the MessageAppended arrives — the reasoning
        // block renders on its own line.
        let message = Message {
            role: Role::ASSISTANT,
            content: vec![
                Box::new(HReasoning { text: "deep thought".into() }),
                Box::new(HText { text: "answer".into() }),
            ],
        };
        panel.handle_core_event(&MessageAppended { agent, message: std::sync::Arc::new(message) });
        // In-flight accumulator is drained; only appended lines remain.
        let assistant: Vec<_> =
            panel.lines().into_iter().filter(|line| line.contains("assistant:")).collect();
        let reasoning: Vec<_> =
            panel.lines().into_iter().filter(|line| line.contains("reasoning:")).collect();
        assert_eq!(assistant.len(), 1);
        assert!(assistant[0].contains("answer"));
        assert_eq!(reasoning.len(), 1);
        assert!(reasoning[0].contains("deep thought"));
    }

    #[test]
    fn reasoning_delta_accumulates_in_flight_reasoning_bubble() {
        let agent = AgentId::alloc();
        let mut panel = ConversationPanel::new(agent);
        // Each ReasoningDelta event extends the in-flight reasoning
        // accumulator. Multiple deltas concatenate in delivery order.
        panel.handle_core_event(&ReasoningDelta { agent, text: "a".into() });
        panel.handle_core_event(&ReasoningDelta { agent, text: "b".into() });
        // Display surface shows the live, unflushed reasoning line.
        let reasoning_lines: Vec<_> =
            panel.lines().into_iter().filter(|l| l.starts_with("reasoning: ")).collect();
        assert_eq!(reasoning_lines.len(), 1);
        assert!(reasoning_lines[0].contains("ab"));
    }

    #[test]
    fn reasoning_delta_flushes_on_turn_completed_into_distinct_line() {
        let agent = AgentId::alloc();
        let mut panel = ConversationPanel::new(agent);
        panel.handle_core_event(&ReasoningDelta { agent, text: "thinking".into() });
        panel.handle_core_event(&harness_core::event::TurnCompleted {
            agent,
            turn: 1,
            stop: "end_turn".into(),
        });
        let lines = panel.lines();
        // Exactly one persisted "reasoning:" line carrying the full
        // accumulated text. No assistant line is produced because
        // reasoning MUST NOT leak into assistant prose.
        let reasoning_lines: Vec<_> =
            lines.iter().filter(|l| l.starts_with("reasoning: ")).collect();
        assert_eq!(reasoning_lines.len(), 1);
        assert!(reasoning_lines[0].contains("thinking"));
        let assistant_lines: Vec<_> =
            lines.iter().filter(|l| l.starts_with("assistant: ")).collect();
        assert_eq!(
            assistant_lines.len(),
            0,
            "reasoning MUST NOT drive an assistant line; got {assistant_lines:?}",
        );
    }

    #[test]
    fn reasoning_delta_is_ignored_for_other_agent() {
        let agent = AgentId::alloc();
        let other = AgentId::alloc();
        let mut panel = ConversationPanel::new(agent);
        panel.handle_core_event(&ReasoningDelta { agent: other, text: "not mine".into() });
        // No reasoning line should appear: the event is for a
        // different agent, so `handle_core_event` returns
        // `Handled::Ignored` and nothing is appended.
        let reasoning_lines: Vec<_> =
            panel.lines().into_iter().filter(|l| l.starts_with("reasoning: ")).collect();
        assert!(
            reasoning_lines.is_empty(),
            "got reasoning lines for unrelated agent: {reasoning_lines:?}"
        );
    }
}
