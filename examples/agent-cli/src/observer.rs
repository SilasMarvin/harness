//! Stderr-printing observer for harness events. Prints just what's
//! relevant for each turn: user input, the model's tool calls (with
//! terse input), the tool results (terse output), and the model's
//! final text reply. Skips the full message chain each turn.

use std::io::Write as _;
use std::sync::Arc;

use async_trait::async_trait;
use harness_core::AgentFinished;
use harness_core::AgentSpawned;
use harness_core::Block;
use harness_core::Content;
use harness_core::Event;
use harness_core::Message;
use harness_core::MessageAppended;
use harness_core::ModelCallStarted;
use harness_core::Observer;
use harness_core::Role;
use harness_core::Text;
use harness_core::ToolResult;
use harness_core::ToolUse;

const INPUT_MAX: usize = 200;
const TOOL_INPUT_MAX: usize = 150;
const TOOL_OUTPUT_MAX: usize = 300;

pub(crate) fn print_observer(label: impl Into<String>) -> Arc<dyn Observer> {
    Arc::new(PrintObserver::new(label.into()))
}

struct PrintObserver {
    label: String,
}

impl PrintObserver {
    fn new(label: String) -> Self {
        Self { label }
    }

    fn emit(&self, line: &str) {
        let mut stderr = std::io::stderr().lock();
        let _ = writeln!(stderr, "{}{}", self.label, line);
        let _ = stderr.flush();
    }
}

#[async_trait]
impl Observer for PrintObserver {
    async fn observe(&self, event: &dyn Event) {
        if let Some(line) = format_event(event) {
            self.emit(&line);
        }
    }
}

fn format_event(event: &dyn Event) -> Option<String> {
    if let Some(_e) = event.as_any().downcast_ref::<AgentSpawned>() {
        return Some("[agent] spawned".into());
    }
    if let Some(e) = event.as_any().downcast_ref::<AgentFinished>() {
        return Some(match &e.error {
            Some(err) => format!("[agent] finished: {err}"),
            None => "[agent] finished".into(),
        });
    }
    if let Some(e) = event.as_any().downcast_ref::<ModelCallStarted>()
        && let Some(turn) = e.turn
    {
        return Some(format!("[turn {turn:>2}]"));
    }
    if let Some(e) = event.as_any().downcast_ref::<MessageAppended>() {
        return format_message(&e.message);
    }
    None
}

fn format_message(msg: &Arc<Message>) -> Option<String> {
    match msg.role {
        Role::User => {
            let t = text_of(&msg.content);
            if t.is_empty() { None } else { Some(format!("[user] {}", truncate(&t, INPUT_MAX))) }
        }
        Role::Assistant => format_assistant(&msg.content),
        Role::Tool => format_tool_results(&msg.content),
        // System messages are noise for this view.
        Role::System => None,
    }
}

fn format_assistant(content: &Content) -> Option<String> {
    let tool_uses: Vec<&ToolUse> =
        content.iter().filter_map(|b| b.as_any().downcast_ref::<ToolUse>()).collect();
    let text = text_of(content);

    if !tool_uses.is_empty() {
        let mut lines = Vec::with_capacity(tool_uses.len() + 1);
        lines.push(format!("[assistant] tool_calls ({})", tool_uses.len()));
        for tu in tool_uses {
            lines.push(format!(
                "  → {} {}",
                tu.name,
                truncate(&tu.input.to_string(), TOOL_INPUT_MAX)
            ));
        }
        return Some(lines.join("\n"));
    }
    if !text.is_empty() {
        return Some(format!("[assistant] {}", truncate(&text, INPUT_MAX)));
    }
    None
}

fn format_tool_results(content: &Content) -> Option<String> {
    let results: Vec<&ToolResult> =
        content.iter().filter_map(|b| b.as_any().downcast_ref::<ToolResult>()).collect();
    if results.is_empty() {
        return None;
    }
    let mut lines = Vec::with_capacity(results.len());
    for r in results {
        let body = text_of(&r.content);
        let marker = if r.is_error { "[tool] ← ERROR" } else { "[tool] ← ok" };
        let rendered = if body.is_empty() {
            marker.to_string()
        } else {
            format!("{} {}", marker, truncate(&body, TOOL_OUTPUT_MAX))
        };
        lines.push(rendered);
    }
    Some(lines.join("\n"))
}

fn text_of(content: &[Box<dyn Block>]) -> String {
    let mut s = String::new();
    for block in content {
        if let Some(t) = block.as_any().downcast_ref::<Text>() {
            s.push_str(&t.text);
        }
    }
    s
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let truncated: String = s.chars().take(max).collect();
        format!("{truncated}…")
    }
}
