use std::collections::VecDeque;
use std::sync::Arc;

use crossterm::event::KeyCode;
use crossterm::event::MouseEvent;
use crossterm::event::MouseEventKind;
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
    /// Number of lines hidden above the viewport top in
    /// ratatui-Page semantics. `0` lines hidden = viewport anchored
    /// to the start of the transcript; the maximum value
    /// (`max(0, total - viewport_height)`) anchors to the bottom.
    ///
    /// Meaningful when `auto_scroll` is false; when `auto_scroll` is
    /// true, the draw layer snaps `scroll` to the max offset each
    /// frame. The field is the user's "saved" position — `PageUp` /
    /// mouse `ScrollUp` lands here until they scroll back to the bottom.
    scroll: usize,
    /// `true`: keep the viewport pinned to the bottom as new content
    /// arrives. Engages by default and on `End` / scroll-to-bottom.
    /// Disengages on `PageUp`, mouse `ScrollUp`, or any other gesture
    /// that lands at a non-bottom offset.
    auto_scroll: bool,
    /// Last viewport height passed to [`Self::resolve_scroll`]. Cached
    /// so [`Self::max_scroll_offset`] can be evaluated from non-draw
    /// helpers (e.g., scroll buttons or tests) without depending on a
    /// live `ratatui::Frame`.
    last_viewport_height: Option<usize>,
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
            auto_scroll: true,
            last_viewport_height: None,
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
        if let Err(error) = cx.harness().enqueue_delivery(self.agent, content) {
            tracing::warn!(agent = self.agent.as_u64(), %error, "conversation delivery rejected");
        }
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
            KeyCode::PageUp => self.scroll_step_up(3),
            KeyCode::PageDown => self.scroll_step_down(3),
            KeyCode::End => self.scroll_to_bottom(),
            KeyCode::Esc => {
                self.input.clear();
                self.history_pos = None;
            }
            _ => return Handled::Ignored,
        }
        Handled::Consumed
    }

    fn handle_mouse(&mut self, event: &MouseEvent) -> Handled {
        match event.kind {
            MouseEventKind::ScrollUp => {
                self.scroll_step_up(3);
                Handled::Consumed
            }
            MouseEventKind::ScrollDown => {
                self.scroll_step_down(3);
                Handled::Consumed
            }
            _ => Handled::Ignored,
        }
    }

    /// Scroll the viewport *up* (reveal older lines). Disengages
    /// [`Self::auto_scroll`] the moment we leave the bottom; if the
    /// step is still at the bottom we re-arm instead.
    fn scroll_step_up(&mut self, n: usize) {
        let max = self.max_scroll_offset();
        let next = self.scroll.saturating_sub(n);
        self.scroll = next;
        self.auto_scroll = next >= max;
    }

    /// Scroll the viewport *down* (reveal newer lines). When this step
    /// lands at the bottom, re-engages [`Self::auto_scroll`].
    fn scroll_step_down(&mut self, n: usize) {
        let max = self.max_scroll_offset();
        let next = self.scroll.saturating_add(n).min(max);
        self.scroll = next;
        self.auto_scroll = next >= max;
    }

    /// Snap the viewport to the bottom and re-engage auto-scroll.
    /// Bound to `End`; tests also call it directly.
    fn scroll_to_bottom(&mut self) {
        self.scroll = self.max_scroll_offset();
        self.auto_scroll = true;
    }

    /// Maximum offset for the current `display_lines()` total at the
    /// most recent viewport height. Returns `0` before the first draw.
    fn max_scroll_offset(&self) -> usize {
        let viewport = self.last_viewport_height.unwrap_or(usize::MAX);
        self.display_lines().len().saturating_sub(viewport)
    }

    /// Compute and store the scroll offset the draw layer should pass
    /// to `Paragraph::scroll`. If [`Self::auto_scroll`] is true, snap
    /// to the bottom; otherwise clamp `self.scroll` to the current
    /// maximum offset. Returns the value used in the draw call.
    ///
    /// Public so tests can drive the scroll math without needing a
    /// `ratatui::Frame`; the production `draw` also calls this.
    pub fn resolve_scroll(&mut self, viewport_height: usize) -> u16 {
        self.last_viewport_height = Some(viewport_height);
        let total = self.display_lines().len();
        let max = total.saturating_sub(viewport_height);
        let scroll = if self.auto_scroll {
            max
        } else {
            self.scroll.min(max)
        };
        self.scroll = scroll;
        scroll.min(u16::MAX as usize) as u16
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
            Event::Input(InputEvent::Mouse(mouse)) => self.handle_mouse(mouse),
            Event::Harness(event) => self.handle_core_event(event.as_ref()),
            _ => Handled::Ignored,
        }
    }

    fn draw(&mut self, frame: &mut Frame, area: Rect, focused: bool) {
        let [transcript_area, input_area] = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(1), Constraint::Length(3)])
            .areas(area);
        // Inner height = outer height minus the 2-row border. The
        // transcript viewport must be exact so `resolve_scroll`'s
        // `max_offset` matches what ratatui will render.
        let transcript_height = transcript_area.height.saturating_sub(2) as usize;
        let scroll = self.resolve_scroll(transcript_height);
        let transcript = Paragraph::new(self.display_lines())
            .block(TuiBlock::bordered().title(format!("Agent {}", self.agent.as_u64())))
            .scroll((scroll, 0));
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

    fn push_user_messages(panel: &mut ConversationPanel, agent: AgentId, count: usize) {
        for i in 0..count {
            panel.handle_core_event(&MessageAppended {
                agent,
                message: std::sync::Arc::new(Message::user(format!("line-{i:03}"))),
            });
        }
    }

    #[test]
    fn auto_scroll_snaps_to_bottom_after_resolve_scroll() {
        let agent = AgentId::alloc();
        let mut panel = ConversationPanel::new(agent);
        push_user_messages(&mut panel, agent, 30);
        panel.resolve_scroll(20);
        let total = panel.display_lines().len();
        assert_eq!(
            panel.scroll,
            total.saturating_sub(20),
            "auto-scroll must pin viewport to the bottom on first resolve"
        );
        assert!(panel.auto_scroll);
    }

    #[test]
    fn resolve_scroll_after_new_content_keeps_pinned() {
        let agent = AgentId::alloc();
        let mut panel = ConversationPanel::new(agent);
        push_user_messages(&mut panel, agent, 30);
        panel.resolve_scroll(20);
        let pinned = panel.scroll;
        push_user_messages(&mut panel, agent, 5);
        panel.resolve_scroll(20);
        assert!(panel.auto_scroll);
        assert!(
            panel.scroll > pinned,
            "scroll should advance as new content is appended while pinned"
        );
    }

    #[test]
    fn page_up_disengages_auto_scroll_and_clamps_scroll() {
        let agent = AgentId::alloc();
        let mut panel = ConversationPanel::new(agent);
        push_user_messages(&mut panel, agent, 30);
        panel.resolve_scroll(20);
        assert!(panel.auto_scroll);

        panel.scroll_step_up(3);
        assert!(!panel.auto_scroll, "PageUp must disengage auto-scroll");
        assert!(
            panel.scroll + 3 >= panel.display_lines().len().saturating_sub(20),
            "PageUp should land at or just above the bottom offset",
        );
    }

    #[test]
    fn page_down_to_bottom_re_engages_auto_scroll() {
        let agent = AgentId::alloc();
        let mut panel = ConversationPanel::new(agent);
        push_user_messages(&mut panel, agent, 30);
        panel.resolve_scroll(20);
        // Disengage by jumping near the top.
        panel.scroll = 0;
        panel.auto_scroll = false;
        // Stepping down past the bottom should re-engage.
        for _ in 0..100 {
            panel.scroll_step_down(3);
        }
        panel.resolve_scroll(20);
        let total = panel.display_lines().len();
        assert_eq!(panel.scroll, total.saturating_sub(20));
        assert!(panel.auto_scroll, "PageDown back to bottom must re-engage auto-scroll");
    }

    #[test]
    fn end_key_via_handle_input_snaps_to_bottom_and_engages_auto_scroll() {
        let agent = AgentId::alloc();
        let mut panel = ConversationPanel::new(agent);
        push_user_messages(&mut panel, agent, 30);
        panel.scroll = 0;
        panel.auto_scroll = false;

        // We can't construct a `PanelContext` for `handle_input` without
        // a `Runtime` (the field is `pub(super)` to the runtime
        // module). Verify the End-binding path by exercising the same
        // internal `scroll_to_bottom` that `handle_input(KeyCode::End)`
        // calls; the integration of the two is small enough that a
        // unit-level test on the helper is sufficient.
        panel.scroll_to_bottom();
        panel.resolve_scroll(20);
        let total = panel.display_lines().len();
        assert_eq!(panel.scroll, total.saturating_sub(20));
        assert!(panel.auto_scroll);
    }

    #[test]
    fn mouse_scroll_up_disengages_auto_scroll() {
        let agent = AgentId::alloc();
        let mut panel = ConversationPanel::new(agent);
        push_user_messages(&mut panel, agent, 30);
        panel.resolve_scroll(20);
        assert!(panel.auto_scroll);

        let ev = MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: 0,
            row: 0,
            modifiers: crossterm::event::KeyModifiers::NONE,
        };
        panel.handle_mouse(&ev);
        assert!(!panel.auto_scroll);
        assert_eq!(
            panel.scroll + 3,
            panel.display_lines().len().saturating_sub(20),
            "ScrollUp from the bottom must move one step (3 lines) up",
        );
    }

    #[test]
    fn mouse_scroll_down_past_bottom_re_engages_auto_scroll() {
        let agent = AgentId::alloc();
        let mut panel = ConversationPanel::new(agent);
        push_user_messages(&mut panel, agent, 30);
        panel.resolve_scroll(20);
        // Jump near top, then scroll back down.
        panel.scroll = 0;
        panel.auto_scroll = false;
        for _ in 0..100 {
            let ev = MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: 0,
                row: 0,
                modifiers: crossterm::event::KeyModifiers::NONE,
            };
            panel.handle_mouse(&ev);
        }
        panel.resolve_scroll(20);
        assert!(panel.auto_scroll, "ScrollDown back to bottom must re-engage auto-scroll");
    }

    // NOTE: tests in this module do NOT exercise `PanelContext`-taking
    // helpers (the relevant scroll methods take `&mut self` only).
    // The integration of `handle_input(KeyCode::End)` with
    // `scroll_to_bottom` is small enough that a unit test on the
    // helper covers the contract; the full key-binding path is
    // covered by the driver integration tests in
    // `crates/harness-driver/tests/`.
}
