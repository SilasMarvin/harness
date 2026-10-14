//! Prints a runtime's events to stderr as they happen: each agent's reply as the model streams it,
//! its tool calls and their results, its input, and its finish. Each line starts with the agent's
//! name, or a short id for an agent without one.
//!
//! Streamed text is the provider's raw stream. A new `ModelAttemptStarted` for a call means the
//! call is being retried, and the text streamed for it before is void. The reply's
//! `MessageAppended` holds the final text: when that differs from what streamed, as after a
//! retry or a middleware's rewrite, it is printed in full.

use std::collections::HashMap;
use std::io::Write as _;

use harness_core::AgentId;
use harness_core::Event;
use harness_core::Events;
use harness_core::Role;
use harness_core::render_text;

/// Characters of a tool's input or result, or of an input message, to print.
const CLIP: usize = 200;

/// Print `events` to stderr on a task of its own until the subscription ends.
pub(crate) fn print_events(mut events: Events) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut printer = Printer::default();
        while let Ok(event) = events.recv().await {
            printer.print(&event);
        }
        printer.end_line();
    })
}

#[derive(Default)]
struct Printer {
    names: HashMap<AgentId, String>,
    /// Each agent's text streamed since its last appended reply.
    streamed: HashMap<AgentId, String>,
    /// The agent whose streamed text the current, unfinished line holds.
    open_line: Option<AgentId>,
}

impl Printer {
    fn print(&mut self, event: &Event) {
        match event {
            Event::AgentSpawned(e) => {
                if let Some(name) = &e.name {
                    self.names.insert(e.agent, name.clone());
                }
                self.line(e.agent, if e.resumed { "resumed" } else { "spawned" });
            }
            Event::ModelAttemptStarted(e) if e.attempt > 1 => {
                self.streamed.remove(&e.agent);
                let note =
                    format!("retrying (attempt {}); the text streamed before is void", e.attempt);
                self.line(e.agent, &note);
            }
            Event::TextDelta(e) => {
                if self.open_line != Some(e.agent) {
                    self.end_line();
                    eprint!("[{}] ", self.name(e.agent));
                    self.open_line = Some(e.agent);
                }
                eprint!("{}", e.text);
                self.streamed.entry(e.agent).or_default().push_str(&e.text);
            }
            Event::MessageAppended(e) => match e.message.role {
                Role::Assistant => {
                    let streamed = self.streamed.remove(&e.agent).unwrap_or_default();
                    if self.open_line == Some(e.agent) {
                        self.end_line();
                    }
                    let text = e.message.text();
                    if text.trim() != streamed.trim() {
                        self.line(e.agent, &format!("final reply: {text}"));
                    }
                    for tool_use in e.message.tool_uses() {
                        let call =
                            format!("→ {} {}", tool_use.name, clip(&tool_use.input.to_string()));
                        self.line(e.agent, &call);
                    }
                }
                Role::User => self.line(e.agent, &format!("input: {}", clip(&e.message.text()))),
                Role::Tool | Role::System => {}
            },
            Event::ToolCallCompleted(e) => {
                let outcome = if e.is_error { "error" } else { "ok" };
                let result = format!("← {} {outcome}: {}", e.name, clip(&render_text(&e.content)));
                self.line(e.agent, &result);
            }
            Event::AgentFinished(e) => match &e.error {
                Some(error) => self.line(e.agent, &format!("failed: {error}")),
                None => self.line(e.agent, "finished"),
            },
            Event::Lagged(e) => {
                self.end_line();
                eprintln!("[events] missed {} events", e.dropped);
            }
            _ => {}
        }
    }

    /// Print `text` on a line of its own for `agent`.
    fn line(&mut self, agent: AgentId, text: &str) {
        self.end_line();
        eprintln!("[{}] {text}", self.name(agent));
    }

    /// Finish the line streamed text left open, if any.
    fn end_line(&mut self) {
        if self.open_line.take().is_some() {
            eprintln!();
        }
        let _ = std::io::stderr().flush();
    }

    fn name(&self, agent: AgentId) -> String {
        match self.names.get(&agent) {
            Some(name) => name.clone(),
            // A UUIDv7 starts with a timestamp that agents spawned together share.
            None => agent.to_string()[28..].to_string(),
        }
    }
}

/// `s` on one line, cut to its first [`CLIP`] characters.
fn clip(s: &str) -> String {
    let one_line = s.replace('\n', " ");
    match one_line.char_indices().nth(CLIP) {
        Some((end, _)) => format!("{}…", &one_line[..end]),
        None => one_line,
    }
}
