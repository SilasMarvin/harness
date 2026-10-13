use std::collections::HashMap;
use std::io::Write as _;
use std::sync::Arc;
use std::sync::Mutex;

use async_trait::async_trait;
use harness_core::AgentFinished;
use harness_core::AgentSpawned;
use harness_core::Event;
use harness_core::MessageAppended;
use harness_core::ModelCallStarted;
use harness_core::Observer;
use harness_core::Role;
use harness_core::ToolCallCompleted;
use harness_core::ToolCallRequested;

const INPUT_MAX: usize = 200;
const TOOL_INPUT_MAX: usize = 150;
const TOOL_OUTPUT_MAX: usize = 300;

pub(crate) fn print_observer(label: impl Into<String>) -> Arc<dyn Observer> {
    Arc::new(PrintObserver::new(label.into(), Mutex::new(HashMap::new())))
}

/// Names the agent that emits it in this observer's output.
#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct SubAgentLabel {
    pub(crate) label: String,
}

impl harness_core::CustomEvent for SubAgentLabel {
    const KIND: &'static str = "collaborative_review.sub_agent_label";
}

struct PrintObserver {
    label: String,
    /// Map AgentId → human label, populated by `SubAgentLabel` events
    /// emitted by the orchestrator.
    /// The first agent to fire `AgentSpawned` is auto-labeled "main"
    /// so the root agent is distinguishable from sub-agents.
    labels: Mutex<HashMap<harness_core::AgentId, String>>,
}

impl PrintObserver {
    fn new(label: String, labels: Mutex<HashMap<harness_core::AgentId, String>>) -> Self {
        Self { label, labels }
    }

    fn label_for(&self, id: &harness_core::AgentId) -> String {
        self.labels.lock().unwrap().get(id).cloned().unwrap_or_else(|| short_agent_id(id))
    }

    fn remember_label(&self, id: harness_core::AgentId, name: String) {
        self.labels.lock().unwrap().insert(id, name);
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
        // Auto-label the first spawned agent as "main".
        if event.as_any().downcast_ref::<AgentSpawned>().is_some() {
            let mut labels = self.labels.lock().unwrap();
            if let (true, Some(agent)) = (labels.is_empty(), event.agent()) {
                labels.insert(agent, "main".into());
            }
        }
        // Sub-agent label registration via a custom event.
        if let Some(c) = event.as_any().downcast_ref::<harness_core::Custom>()
            && let Some(parsed) = c.parse::<SubAgentLabel>()
        {
            if let Ok(SubAgentLabel { label }) = parsed {
                self.remember_label(c.agent, label);
            }
            return;
        }
        let who = match event.agent() {
            Some(agent) => self.label_for(&agent),
            None => "runtime".into(),
        };
        let line = format_event(event);
        if let Some(line) = line {
            self.emit(&format!("[{who}] {line}"));
        }
    }
}

fn format_event(event: &dyn Event) -> Option<String> {
    if let Some(_e) = event.as_any().downcast_ref::<AgentSpawned>() {
        return Some("spawned".into());
    }
    if let Some(e) = event.as_any().downcast_ref::<AgentFinished>() {
        return Some(match &e.error {
            Some(err) => format!("finished: {err}"),
            None => "finished".into(),
        });
    }
    if let Some(e) = event.as_any().downcast_ref::<ModelCallStarted>()
        && let Some(turn) = e.turn
    {
        return Some(format!("turn {turn:>2} start"));
    }
    if let Some(e) = event.as_any().downcast_ref::<MessageAppended>() {
        return format_message(&e.message);
    }
    if let Some(e) = event.as_any().downcast_ref::<ToolCallRequested>() {
        return Some(format!("tool → {}", e.name));
    }
    if let Some(e) = event.as_any().downcast_ref::<ToolCallCompleted>() {
        return Some(if e.is_error {
            format!("tool ← error ({})", short_id(&e.tool_use))
        } else {
            format!("tool ← ok ({})", short_id(&e.tool_use))
        });
    }
    None
}

fn format_message(msg: &Arc<harness_core::Message>) -> Option<String> {
    match msg.role {
        Role::User => {
            let t = text_of(&msg.content);
            if t.is_empty() { None } else { Some(format!("user {}", truncate(&t, INPUT_MAX))) }
        }
        Role::Assistant => format_assistant(&msg.content),
        Role::Tool => format_tool_results(&msg.content),
        Role::System => None,
    }
}

fn format_assistant(content: &[Box<dyn harness_core::Block>]) -> Option<String> {
    let tool_uses: Vec<&harness_core::ToolUse> =
        content.iter().filter_map(|b| b.as_any().downcast_ref::<harness_core::ToolUse>()).collect();
    let text = text_of(content);

    if !tool_uses.is_empty() {
        let mut lines = Vec::with_capacity(tool_uses.len() + 1);
        lines.push(format!("assistant tool_calls ({})", tool_uses.len()));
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
        return Some(format!("assistant {}", truncate(&text, INPUT_MAX)));
    }
    None
}

fn format_tool_results(content: &[Box<dyn harness_core::Block>]) -> Option<String> {
    let results: Vec<&harness_core::ToolResult> = content
        .iter()
        .filter_map(|b| b.as_any().downcast_ref::<harness_core::ToolResult>())
        .collect();
    if results.is_empty() {
        return None;
    }
    let mut lines = Vec::with_capacity(results.len());
    for r in results {
        let body = text_of(&r.content);
        let marker = if r.is_error { "tool ← ERROR" } else { "tool ← ok" };
        let rendered = if body.is_empty() {
            marker.to_string()
        } else {
            format!("{} {}", marker, truncate(&body, TOOL_OUTPUT_MAX))
        };
        lines.push(rendered);
    }
    Some(lines.join("\n"))
}

fn text_of(content: &[Box<dyn harness_core::Block>]) -> String {
    let mut s = String::new();
    for block in content {
        if let Some(t) = block.as_any().downcast_ref::<harness_core::Text>() {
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

/// The UUIDv7's trailing random hex digits; its leading digits are a timestamp shared by agents
/// spawned close together.
fn short_agent_id(id: &harness_core::AgentId) -> String {
    let s = id.to_string();
    format!("a{}", &s[s.len() - 8..])
}

fn short_id(id: &str) -> String {
    if id.len() <= 8 { id.to_string() } else { id[..8].into() }
}
