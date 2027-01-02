//! Terminal output and input for the showcase harnesses. [`print()`] streams every agent's text,
//! dimmed thinking and tool calls under a colored label; [`note`] and [`note_as`] print the
//! program's own lines between them; [`ask`] reads a line; [`provider`] builds the Anthropic
//! provider from the environment; [`fixture`] makes a git copy of the showcase ledger. Colors are
//! off when stdout is not a terminal or `NO_COLOR` is set.
//!
//! ```no_run
//! # async fn run() -> anyhow::Result<()> {
//! use std::num::NonZeroUsize;
//! use std::sync::Arc;
//!
//! use harness_core::Agent;
//! use harness_core::Harness;
//! use harness_core::NoopJournal;
//! use harness_policies::Chat;
//! use harness_policies::OnMaxTokens;
//! use harness_policies::OnRefused;
//! use harness_policies::Turns;
//! use showcase_term as term;
//!
//! let harness = Harness::builder(Arc::new(NoopJournal)).build();
//! let printer = term::print(harness.subscribe(NonZeroUsize::new(1024).unwrap()));
//! let turns = Turns {
//!     on_max_tokens: OnMaxTokens::Fail,
//!     max_turns: None,
//!     on_refused: OnRefused::Fail,
//!     max_tool_concurrency: NonZeroUsize::new(8).unwrap(),
//! };
//! let agent = Agent::new(term::provider(16_000)?, Arc::new(Chat::new(turns))).name("helper");
//! while let Some(line) = term::ask("you> ").await {
//!     let reply = harness.spawn(agent.clone()).prompt(&line).execute().await?.join().await?;
//!     term::note(format!("{} words", reply.text().split_whitespace().count()));
//! }
//! harness.shutdown().await;
//! printer.await?;
//! # Ok(()) }
//! ```

use std::collections::HashMap;
use std::collections::HashSet;
use std::fmt::Display;
use std::io::IsTerminal as _;
use std::io::Write as _;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::Mutex;

use anyhow::Context as _;
use harness_anthropic::AnthropicBuilder;
use harness_core::AgentId;
use harness_core::Event;
use harness_core::Events;
use harness_core::Provider;
use harness_core::event::ToolCallOrigin;
use harness_core::render_text;
use tokio::task::JoinHandle;

const SUMMARY_MAX: usize = 120;
const DIM: &str = "2";
const PALETTE: [&str; 12] =
    ["36", "33", "35", "32", "34", "31", "96", "93", "95", "92", "94", "91"];

static SCREEN: LazyLock<Mutex<Screen>> = LazyLock::new(|| {
    let color = std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none();
    Mutex::new(Screen { color, ..Screen::default() })
});

/// The Anthropic provider for `HARNESS_MODEL` with output limit `max_tokens`, with credentials
/// and endpoint from `ANTHROPIC_API_KEY` or `ANTHROPIC_AUTH_TOKEN` and `ANTHROPIC_BASE_URL`.
pub fn provider(max_tokens: u64) -> anyhow::Result<Arc<dyn Provider>> {
    let model = std::env::var("HARNESS_MODEL").context("set HARNESS_MODEL to a model id")?;
    anthropic(model, max_tokens)
}

/// As [`provider`], for `HARNESS_FAST_MODEL` when it is set and `HARNESS_MODEL` otherwise.
pub fn fast_provider(max_tokens: u64) -> anyhow::Result<Arc<dyn Provider>> {
    match std::env::var("HARNESS_FAST_MODEL") {
        Ok(model) if !model.is_empty() => anthropic(model, max_tokens),
        _ => provider(max_tokens),
    }
}

fn anthropic(model: String, max_tokens: u64) -> anyhow::Result<Arc<dyn Provider>> {
    let builder = AnthropicBuilder::from_env()?.model(model).max_tokens(max_tokens);
    Ok(Arc::new(builder.build()?))
}

/// Print `events` on a task of its own until the subscription ends; see [`Printer`].
pub fn print(events: Events) -> JoinHandle<()> {
    Printer::new().spawn(events)
}

/// Prints events to stdout. A line belongs to one agent: a line another agent is still writing
/// waits until it ends or its agent moves on to a tool call or reply.
#[derive(Default)]
pub struct Printer {
    hide_thinking: bool,
    hidden: HashSet<String>,
}

impl Printer {
    /// A printer showing text, thinking and tool calls.
    pub fn new() -> Self {
        Self::default()
    }

    /// Leave out every agent's thinking.
    pub fn hide_thinking(mut self) -> Self {
        self.hide_thinking = true;
        self
    }

    /// Print nothing of the agents named `name`.
    pub fn hide(mut self, name: impl Into<String>) -> Self {
        self.hidden.insert(name.into());
        self
    }

    /// Print `events` on a task of its own until the subscription ends.
    pub fn spawn(self, mut events: Events) -> JoinHandle<()> {
        tokio::spawn(async move {
            let mut hidden = HashSet::new();
            while let Ok(event) = events.recv().await {
                if let Event::AgentSpawned(e) = &*event
                    && e.name.as_ref().is_some_and(|name| self.hidden.contains(name))
                {
                    hidden.insert(e.agent);
                }
                let thinking = self.hide_thinking && matches!(&*event, Event::ThinkingDelta(_));
                if thinking || event.agent().is_some_and(|agent| hidden.contains(&agent)) {
                    continue;
                }
                write(|screen, out| screen.event(&event, out));
            }
            write(|screen, out| screen.flush_all(out));
        })
    }
}

/// Print `message` as the program's own line, between the agents' lines.
pub fn note(message: impl Display) {
    write(|screen, out| {
        let prefix = screen.paint("1;97", "» ");
        screen.line(&prefix, "1", &visible(&message.to_string()), out);
    });
}

/// Print `message` as the program's own line under the label of the agent named `name`, in the
/// ANSI SGR style `sgr` (such as `"32"` for green, or `""` for none).
pub fn note_as(name: &str, sgr: &str, message: impl Display) {
    write(|screen, out| {
        let prefix = format!("{} ", screen.paint(color_for(name), &format!("[{name}]")));
        screen.line(&prefix, sgr, &visible(&message.to_string()), out);
    });
}

/// `text` with its control characters escaped, except line ends and tabs. Printed as they are,
/// those a model writes could change what is on the screen, such as what the user is asked to
/// approve.
pub fn visible(text: &str) -> String {
    let shown = |c: char| match c {
        '\n' | '\t' => c.to_string(),
        c if c.is_control() => c.escape_default().to_string(),
        c => c.to_string(),
    };
    text.replace("\r\n", "\n").chars().map(shown).collect()
}

/// Print `prompt` and read a line from stdin, without its line ending; `None` at end of input.
/// A piped line is echoed after the prompt, so a scripted run reads like an interactive one.
pub async fn ask(prompt: &str) -> Option<String> {
    write(|screen, out| {
        screen.break_line(out);
        out.push_str(&screen.paint("1", prompt));
    });
    let (read, line) = tokio::task::spawn_blocking(|| {
        let mut line = String::new();
        let read = std::io::stdin().read_line(&mut line).unwrap_or(0);
        (read, line)
    })
    .await
    .unwrap_or_default();
    let line = line.trim_end_matches(['\n', '\r']).to_string();
    let piped = !std::io::stdin().is_terminal();
    write(|_, out| {
        if read > 0 && piped {
            out.push_str(&line);
        }
        if read == 0 || piped {
            out.push('\n');
        }
    });
    (read > 0).then_some(line)
}

/// A fresh git repository in the temp directory holding a copy of the showcase ledger, committed;
/// its canonical path. Commits in it are made as `name`, without the hooks and signatures the user
/// has for their own.
pub fn fixture(name: &str) -> anyhow::Result<PathBuf> {
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../ledger");
    let dir = tempfile::Builder::new().prefix(&format!("{name}-")).tempdir()?.keep();
    copy_dir(&source, &dir)?;
    for args in [
        &["init", "-q"][..],
        &["config", "user.name", name],
        &["config", "user.email", &format!("{name}@localhost")],
        &["config", "core.hooksPath", "/dev/null"],
        &["config", "commit.gpgSign", "false"],
        &["add", "-A"],
        &["commit", "-qm", "ledger"],
    ] {
        let out = Command::new("git").arg("-C").arg(&dir).args(args).output()?;
        anyhow::ensure!(
            out.status.success(),
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    Ok(dir.canonicalize()?)
}

fn copy_dir(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir(&entry.path(), &target)?;
        } else {
            std::fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

fn write(f: impl FnOnce(&mut Screen, &mut String)) {
    let mut screen = SCREEN.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut out = String::new();
    f(&mut screen, &mut out);
    let mut stdout = std::io::stdout().lock();
    let _ = stdout.write_all(out.as_bytes());
    let _ = stdout.flush();
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Stream {
    Text,
    Thinking,
}

const STREAMS: [Stream; 2] = [Stream::Text, Stream::Thinking];

/// What is on the terminal: the stream whose line the cursor ends, and each stream's text not
/// yet printed because another agent's line was open.
#[derive(Default)]
struct Screen {
    color: bool,
    names: HashMap<AgentId, String>,
    /// How deeply each running tool call is nested in the calls that invoked it.
    calls: HashMap<(AgentId, String), usize>,
    open: Option<(AgentId, Stream)>,
    pending: HashMap<(AgentId, Stream), String>,
}

impl Screen {
    fn event(&mut self, event: &Event, out: &mut String) {
        let Some(agent) = event.agent() else {
            if let Event::Lagged(lagged) = event {
                let text = format!("({} events dropped)", lagged.dropped);
                self.line("", DIM, &text, out);
            }
            return;
        };
        let status = match event {
            Event::TextDelta(e) => {
                return self.stream(agent, Stream::Text, &visible(&e.text), out);
            }
            Event::ThinkingDelta(e) => {
                return self.stream(agent, Stream::Thinking, &visible(&e.text), out);
            }
            Event::AgentSpawned(e) => {
                if let Some(name) = &e.name {
                    self.names.insert(agent, name.clone());
                }
                Some(self.paint(DIM, if e.resumed { "resumed" } else { "spawned" }))
            }
            Event::AgentFinished(e) => Some(match &e.error {
                Some(error) => self.paint("31", &format!("✗ {}", summary(error))),
                None => self.paint(DIM, "finished"),
            }),
            Event::ModelAttemptStarted(e) => (e.attempt > 1).then(|| self.paint(DIM, "(retry)")),
            Event::ModelCallFailed(e) => {
                Some(self.paint("31", &format!("✗ model call failed: {}", summary(&e.error))))
            }
            Event::ToolCallStarted(e) => {
                let depth = match &e.origin {
                    ToolCallOrigin::Invoked { parent_call: Some(parent) } => {
                        self.calls.get(&(agent, parent.clone())).map_or(1, |depth| depth + 1)
                    }
                    _ => 0,
                };
                self.calls.insert((agent, e.tool_use.clone()), depth);
                let indent = "  ".repeat(depth);
                Some(format!("{indent}→ {} {}", visible(&e.name), summary(&e.input.to_string())))
            }
            Event::ToolCallCompleted(e) => {
                let depth = self.calls.remove(&(agent, e.tool_use.clone())).unwrap_or(0);
                let indent = "  ".repeat(depth);
                let mark =
                    if e.is_error { self.paint("31", "✗") } else { self.paint("32", "✓") };
                Some(format!(
                    "{indent}{mark} {} {}",
                    visible(&e.name),
                    summary(&render_text(&e.content))
                ))
            }
            _ => None,
        };
        self.flush(agent, out);
        if let Some(status) = status {
            let prefix = self.prefix(agent, Stream::Text);
            self.line(&prefix, "", &status, out);
        }
    }

    /// Print `text` as it arrives when no other agent's line is open; otherwise hold it until
    /// it completes a line.
    fn stream(&mut self, agent: AgentId, stream: Stream, text: &str, out: &mut String) {
        for other in STREAMS.into_iter().filter(|other| *other != stream) {
            if self.pending.contains_key(&(agent, other)) {
                self.end(agent, other, out);
            }
        }
        let key = (agent, stream);
        let prefix = self.prefix(agent, stream);
        let sgr = sgr(stream);
        match self.open {
            Some(open) if open == key => {}
            Some((other, _)) if other != agent => {
                let pending = self.pending.entry(key).or_default();
                pending.push_str(text);
                if let Some(end) = pending.rfind('\n') {
                    let lines: String = pending.drain(..=end).collect();
                    self.line(&prefix, sgr, &lines, out);
                }
                return;
            }
            _ => self.break_line(out),
        }
        let text = self.pending.remove(&key).unwrap_or_default() + text;
        for piece in text.split_inclusive('\n') {
            let body = piece.strip_suffix('\n');
            if self.open != Some(key) {
                if body.is_some_and(|body| body.trim().is_empty()) {
                    continue;
                }
                out.push_str(&prefix);
                self.open = Some(key);
            }
            out.push_str(&self.paint(sgr, body.unwrap_or(piece)));
            if body.is_some() {
                out.push('\n');
                self.open = None;
            }
        }
    }

    /// Print each non-blank line of `text` after `prefix`, ending any open line first.
    fn line(&mut self, prefix: &str, sgr: &str, text: &str, out: &mut String) {
        self.break_line(out);
        for line in text.lines().filter(|line| !line.trim().is_empty()) {
            out.push_str(prefix);
            out.push_str(&self.paint(sgr, line));
            out.push('\n');
        }
    }

    fn break_line(&mut self, out: &mut String) {
        if self.open.take().is_some() {
            out.push('\n');
        }
    }

    fn end(&mut self, agent: AgentId, stream: Stream, out: &mut String) {
        if self.open == Some((agent, stream)) {
            self.break_line(out);
        }
        if let Some(rest) = self.pending.remove(&(agent, stream)) {
            let prefix = self.prefix(agent, stream);
            self.line(&prefix, sgr(stream), &rest, out);
        }
    }

    fn flush(&mut self, agent: AgentId, out: &mut String) {
        STREAMS.into_iter().for_each(|stream| self.end(agent, stream, out));
    }

    fn flush_all(&mut self, out: &mut String) {
        let agents: HashSet<AgentId> = self.pending.keys().map(|(agent, _)| *agent).collect();
        agents.into_iter().for_each(|agent| self.flush(agent, out));
        self.break_line(out);
    }

    fn prefix(&self, agent: AgentId, stream: Stream) -> String {
        let name = self.names.get(&agent).cloned().unwrap_or_else(|| short_id(agent));
        let marker = match stream {
            Stream::Text => "",
            Stream::Thinking => "┊ ",
        };
        format!(
            "{} {}",
            self.paint(color_for(&name), &format!("[{name}]")),
            self.paint(DIM, marker)
        )
    }

    fn paint(&self, sgr: &str, text: &str) -> String {
        if self.color && !sgr.is_empty() && !text.is_empty() {
            format!("\x1b[{sgr}m{text}\x1b[0m")
        } else {
            text.to_string()
        }
    }
}

fn sgr(stream: Stream) -> &'static str {
    if stream == Stream::Text { "" } else { DIM }
}

/// The label color of the agent named `name`: the same for a name in every run.
fn color_for(name: &str) -> &'static str {
    let hash = name.bytes().fold(0x811c9dc5u32, |h, b| (h ^ b as u32).wrapping_mul(0x01000193));
    PALETTE[hash as usize % PALETTE.len()]
}

/// The UUIDv7's trailing random hex digits; its leading digits are a timestamp shared by agents
/// spawned close together.
fn short_id(agent: AgentId) -> String {
    let id = agent.to_string();
    format!("a{}", &id[id.len() - 6..])
}

/// `text` on one line, its whitespace collapsed and the rest [`visible`], cut to [`SUMMARY_MAX`]
/// characters.
fn summary(text: &str) -> String {
    let line = visible(&text.split_whitespace().collect::<Vec<_>>().join(" "));
    match line.char_indices().nth(SUMMARY_MAX) {
        Some((cut, _)) => format!("{}…", &line[..cut]),
        None => line,
    }
}

#[cfg(test)]
mod tests {
    use harness_core::event::TextDelta;

    use super::*;

    #[test]
    fn summary_collapses_and_truncates() {
        assert_eq!(summary("a\n  b\tc"), "a b c");
        let long = "é".repeat(SUMMARY_MAX + 5);
        assert_eq!(summary(&long), format!("{}…", "é".repeat(SUMMARY_MAX)));
    }

    #[test]
    fn a_model_cannot_move_the_cursor() {
        let shown = visible("delete it all\rfix a typo\r\n\t\x1b[2Jé");
        assert_eq!(shown, "delete it all\\rfix a typo\n\t\\u{1b}[2Jé");
        assert_eq!(summary("a\r\n \x1b[1Ab"), "a \\u{1b}[1Ab");

        let delta = TextDelta { agent: AgentId::new(), call: 1, text: "gone\x1b[2K".into() };
        let mut out = String::new();
        Screen::default().event(&Event::from(delta), &mut out);
        assert!(out.ends_with("gone\\u{1b}[2K"), "{out:?}");
    }

    #[test]
    fn labels_keep_their_color_and_drop_it_without_a_terminal() {
        assert_eq!(color_for("planner"), color_for("planner"));
        assert_ne!(color_for("planner"), color_for("coder"));
        let mut screen = Screen { color: true, ..Screen::default() };
        let agent = AgentId::new();
        screen.names.insert(agent, "planner".into());
        let prefix = screen.prefix(agent, Stream::Text);
        assert_eq!(prefix, format!("\x1b[{}m[planner]\x1b[0m ", color_for("planner")));
        screen.color = false;
        assert_eq!(screen.prefix(agent, Stream::Thinking), "[planner] ┊ ");
    }

    #[test]
    fn fixture_is_a_committed_copy() {
        let dir = fixture("showcase-term").unwrap();
        assert!(dir.join("TASKS.md").is_file());
        let git = |args: &[&str]| Command::new("git").arg("-C").arg(&dir).args(args).output();
        let status = git(&["status", "--porcelain"]).unwrap();
        assert!(status.status.success() && status.stdout.is_empty());
        let author = git(&["log", "-1", "--format=%an"]).unwrap();
        assert_eq!(String::from_utf8_lossy(&author.stdout).trim(), "showcase-term");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Runs the test above again, since the settings come from the environment.
    #[test]
    fn a_user_whose_commits_need_a_signature_gets_a_fixture() {
        let settings = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(&settings, "[commit]\ngpgSign = true\n[gpg]\nprogram = false\n").unwrap();
        let ran = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "tests::fixture_is_a_committed_copy"])
            .env("GIT_CONFIG_GLOBAL", settings.path())
            .output()
            .unwrap();
        let output = String::from_utf8_lossy(&ran.stdout);
        assert!(ran.status.success() && output.contains("1 passed"), "{output}");
    }

    #[test]
    fn another_agents_text_waits_for_a_whole_line() {
        let mut screen = Screen::default();
        let (a, b) = (AgentId::new(), AgentId::new());
        screen.names.extend([(a, "a".to_string()), (b, "b".to_string())]);
        let mut out = String::new();
        screen.stream(a, Stream::Text, "\nhel", &mut out);
        screen.stream(b, Stream::Text, "wor", &mut out);
        assert_eq!(out, "[a] hel");
        screen.stream(b, Stream::Text, "ld\nmore", &mut out);
        screen.stream(a, Stream::Text, "lo\nbye", &mut out);
        screen.stream(a, Stream::Thinking, "hmm", &mut out);
        screen.flush_all(&mut out);
        assert_eq!(out, "[a] hel\n[b] world\n[a] lo\n[a] bye\n[a] ┊ hmm\n[b] more\n");
    }
}
