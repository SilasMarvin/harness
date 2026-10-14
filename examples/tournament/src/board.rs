//! The scoreboard: one row per engineer, kept current from the event stream and the referee.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Instant;

use harness_core::AgentId;
use harness_core::Event;
use harness_core::Events;
use tokio::task::JoinHandle;

/// Where an engineer stands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum State {
    Working,
    Won,
    Cancelled,
    Out(String),
}

/// One engineer's line on the board.
#[derive(Clone, Debug)]
pub struct Row {
    pub name: String,
    pub style: &'static str,
    pub model: String,
    pub temperature: Option<f32>,
    pub turns: u32,
    pub tokens: u64,
    /// The last verdict's summary, such as `FAILED (failures=2)`; empty before any.
    pub test: String,
    pub submits: u32,
    pub state: State,
    /// Tool calls in flight: tool use id and a short label.
    tools: Vec<(String, String)>,
    in_model: bool,
    /// The tool use the model is streaming in its current call: its name and characters so far.
    typing: Option<(String, usize)>,
}

impl Row {
    pub fn new(name: String, style: &'static str, model: String, temperature: Option<f32>) -> Self {
        Row {
            name,
            style,
            model,
            temperature,
            turns: 0,
            tokens: 0,
            test: String::new(),
            submits: 0,
            state: State::Working,
            tools: Vec::new(),
            in_model: false,
            typing: None,
        }
    }

    /// What the engineer is doing right now, as `bash python3 -m unittest` or
    /// `typing edit: 840 chars (turn 9)`.
    pub fn doing(&self) -> String {
        let turn = self.turns + 1;
        match (&self.typing, self.in_model) {
            _ if !self.tools.is_empty() => {
                self.tools.iter().map(|(_, label)| label.as_str()).collect::<Vec<_>>().join(", ")
            }
            (Some((tool, chars)), true) => format!("typing {tool}: {chars} chars (turn {turn})"),
            (None, true) => format!("model call (turn {turn})"),
            _ => "idle".into(),
        }
    }
}

pub struct Board {
    pub rows: Vec<Row>,
    ids: HashMap<AgentId, usize>,
    start: Instant,
}

impl Board {
    pub fn new(rows: Vec<Row>) -> Self {
        Board { rows, ids: HashMap::new(), start: Instant::now() }
    }

    pub fn elapsed(&self) -> String {
        let secs = self.start.elapsed().as_secs();
        format!("{}m{:02}s", secs / 60, secs % 60)
    }

    pub fn event(&mut self, event: &Event) {
        if let Event::AgentSpawned(e) = event
            && let Some(i) = self.rows.iter().position(|row| Some(&row.name) == e.name.as_ref())
        {
            self.ids.insert(e.agent, i);
        }
        let Some(row) = event.agent().and_then(|id| self.ids.get(&id)).map(|&i| &mut self.rows[i])
        else {
            return;
        };
        match event {
            Event::ModelCallStarted(_) => {
                row.in_model = true;
                row.typing = None;
            }
            Event::ToolInputDelta(e) => match &mut row.typing {
                Some((tool, chars)) if *tool == e.name => *chars += e.json.chars().count(),
                typing => *typing = Some((e.name.clone(), e.json.chars().count())),
            },
            Event::ModelCallCompleted(e) => {
                row.in_model = false;
                row.turns += 1;
                row.tokens += e.usage.total_input() + e.usage.output_tokens;
            }
            Event::ModelCallFailed(_) => row.in_model = false,
            Event::ToolCallRequested(e) => row.tools.push((e.tool_use.clone(), label(e))),
            Event::ToolCallCompleted(e) => row.tools.retain(|(id, _)| *id != e.tool_use),
            _ => {}
        }
    }

    pub fn lines(&self) -> Vec<String> {
        let mut lines = vec![format!("scoreboard at {}", self.elapsed())];
        for row in &self.rows {
            let temp = row.temperature.map(|t| format!("t{t:.1}")).unwrap_or_default();
            let test = if row.test.is_empty() { "-".to_string() } else { row.test.clone() };
            let state = match &row.state {
                State::Working => row.doing(),
                State::Won => "WON".into(),
                State::Cancelled => "cancelled".into(),
                State::Out(why) => format!("out: {why}"),
            };
            lines.push(format!(
                "  {:<8} {:<11} {:<16} {:<4} {:>3} turns {:>7} tok  {} submits  {:<22} {}",
                row.name,
                row.style,
                row.model,
                temp,
                row.turns,
                tokens(row.tokens),
                row.submits,
                cut(&test, 22),
                cut(&state, 40),
            ));
        }
        lines
    }
}

/// Keep `board` current from `events` until the subscription ends.
pub fn watch(mut events: Events, board: Arc<Mutex<Board>>) -> JoinHandle<()> {
    tokio::spawn(async move {
        while let Ok(event) = events.recv().await {
            board.lock().unwrap().event(&event);
        }
    })
}

/// The tool's name and its file's last two path components or its command.
fn label(e: &harness_core::ToolCallRequested) -> String {
    let arg = if let Some(path) = e.input["file_path"].as_str() {
        let parts: Vec<&str> = path.rsplit('/').take(2).collect();
        parts.into_iter().rev().collect::<Vec<_>>().join("/")
    } else if let Some(command) = e.input["command"].as_str() {
        command.split_whitespace().collect::<Vec<_>>().join(" ")
    } else {
        return e.name.clone();
    };
    cut(&format!("{} {arg}", e.name), 40)
}

fn tokens(n: u64) -> String {
    if n < 1000 { n.to_string() } else { format!("{:.1}k", n as f64 / 1000.0) }
}

/// `text` cut to `max` characters, marking the cut with `…`.
pub fn cut(text: &str, max: usize) -> String {
    match text.char_indices().nth(max.saturating_sub(1)) {
        Some((end, _)) if text.chars().count() > max => format!("{}…", &text[..end]),
        _ => text.to_string(),
    }
}
