//! Pair programming between two agents. The driver codes with file tools, unhindered. Each
//! `edit` and `write_file` that lands is sent to the navigator as a diff. The navigator, who
//! alone knows the house rules, reviews the edits as they arrive and messages the driver when one
//! needs changing; the driver reads those messages between its turns. When the driver answers,
//! it asks the navigator to review that too, and the pair is done when that review leaves no
//! message unread.

use std::num::NonZeroU32;
use std::num::NonZeroUsize;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use async_trait::async_trait;
use harness_core::Agent;
use harness_core::AgentId;
use harness_core::AgentUsage;
use harness_core::Cx;
use harness_core::Harness;
use harness_core::Message;
use harness_core::Middleware;
use harness_core::Next;
use harness_core::NoopJournal;
use harness_core::Policy;
use harness_core::Provider;
use harness_core::Session;
use harness_core::Tool;
use harness_core::ToolCall;
use harness_core::ToolCallReq;
use harness_core::ToolError;
use harness_core::ToolValue;
use harness_core::text_content;
use harness_middleware::Retry;
use harness_policies::Action;
use harness_policies::CONTINUE_PROMPT;
use harness_policies::Chat;
use harness_policies::OnMaxTokens;
use harness_policies::Service;
use harness_policies::TurnLoop;
use harness_policies::Turns;
use harness_tools::BashOptions;
use harness_tools::BashTool;
use harness_tools::EditFileTool;
use harness_tools::FileOptions;
use harness_tools::ReadFileOptions;
use harness_tools::ReadFileTool;
use harness_tools::WriteFileTool;
use schemars::JsonSchema;
use serde::Deserialize;
use showcase_term as term;
use similar::TextDiff;

const DRIVER: &str = "You are the driver in a pair-programming session, working in the \
repository that is your working directory. Make the change the user asks for. Read files with \
read_file, change them with edit and write_file, and run the tests with bash (`python3 -m \
unittest discover -s tests`). A navigator who knows the house rules reviews each edit after it \
lands and may message you; its messages arrive as user messages starting with `navigator:`. Do \
what they ask, even after you thought you were done. When the change is done and the tests \
pass, reply with a two-line summary.";

const NAVIGATOR: &str = "You are the navigator in a pair-programming session. The driver codes; \
you receive each file edit it makes as a unified diff, after the edit has landed, sometimes \
several at once. Review them against the task and the house rules below, which the driver has \
not been told. When an edit breaks a rule or the task, call tell_driver with what to change, in \
one or two imperative sentences that name the file; one message per problem. Code that is still \
missing is not a fault, and style and naming are not violations. An edit marked as made before \
the driver read your messages cannot reflect them yet: do not repeat yourself, wait for later \
edits. When the driver says it is done, missing work is a fault too. When everything is fine, \
call no tool and reply `ok` and nothing else. You may read files with read_file.";

/// What a run needs: the repository, the task, the rules only the navigator knows, and the two
/// models.
pub struct Pairing {
    /// The repository the driver works in.
    pub repo: PathBuf,
    /// The driver's prompt.
    pub task: String,
    /// The house rules, which only the navigator is told.
    pub rules: String,
    /// The driver's model.
    pub driver: Arc<dyn Provider>,
    /// The navigator's model.
    pub navigator: Arc<dyn Provider>,
}

/// How a run went.
pub struct Report {
    /// The driver's final reply, or why it failed.
    pub reply: harness_core::Result<String>,
    /// How many edits the navigator reviewed.
    pub edits: usize,
    /// The navigator's messages to the driver, in order.
    pub notes: Vec<String>,
    /// The driver's model calls and tokens.
    pub driver: AgentUsage,
    /// The navigator's model calls and tokens.
    pub navigator: AgentUsage,
}

/// Run the driver on `pairing.task` with the navigator reviewing its edits, printing both.
pub async fn run(pairing: Pairing) -> anyhow::Result<Report> {
    let retry =
        Retry::new(NonZeroU32::new(3).unwrap(), Duration::from_secs(1), Duration::from_secs(30));
    let harness = Harness::builder(Arc::new(NoopJournal)).layer_model(Arc::new(retry)).build();
    let events = harness.subscribe(NonZeroUsize::new(4096).unwrap());
    let printer = term::Printer::new().hide_thinking().spawn(events);
    let desk = Arc::new(Desk::default());
    let repo = &pairing.repo.canonicalize()?;

    let driver_inbox = harness.mailbox();
    let reviewer = Service::new(Arc::new(Chat::new(turns(12)))).batch_deliveries();
    let navigator = Agent::new(pairing.navigator, Arc::new(reviewer))
        .name("navigator")
        .instructions(format!(
            "{NAVIGATOR}\n\nTask:\n{}\n\nHouse rules:\n{}",
            pairing.task, pairing.rules
        ))
        .tool(Arc::new(ReadFileTool::new(repo, ReadFileOptions::default())?))
        .tool(Arc::new(TellDriver { driver: driver_inbox.id(), desk: desk.clone() }));
    let mut navigator = harness.spawn(navigator).execute().await?;

    let write = Arc::new(WriteFileTool::new(repo, FileOptions::default())?);
    let handoff = Handoff {
        repo: repo.clone(),
        write: write.clone(),
        navigator: navigator.id(),
        desk: desk.clone(),
    };
    let policy = Driver { navigator: navigator.id(), desk: desk.clone(), turns: turns(40) };
    let driver = Agent::new(pairing.driver, Arc::new(policy))
        .name("driver")
        .instructions(DRIVER)
        .tool(Arc::new(ReadFileTool::new(repo, ReadFileOptions::default())?))
        .tool(Arc::new(EditFileTool::new(repo, FileOptions::default())?))
        .tool(write)
        .tool(Arc::new(BashTool::new(repo, without_secrets())?))
        .layer_tool(Arc::new(handoff));
    let mut driver =
        harness.spawn(driver).prompt(&pairing.task).inbox(&driver_inbox).execute().await?;
    let reply = driver.join().await.map(|message| message.text());

    navigator.close();
    let _ = navigator.join().await;
    harness.shutdown().await;
    printer.await?;
    let edits = desk.edits.load(Ordering::SeqCst);
    let notes = desk.notes.lock().unwrap().clone();
    Ok(Report { reply, edits, notes, driver: driver.usage(), navigator: navigator.usage() })
}

/// Turns that continue a cut-off reply and fail after `max` model calls.
fn turns(max: u32) -> Turns {
    Turns {
        on_max_tokens: OnMaxTokens::Continue {
            in_a_row: NonZeroU32::new(3).unwrap(),
            prompt: CONTINUE_PROMPT.into(),
        },
        max_turns: NonZeroU32::new(max),
        max_tool_concurrency: NonZeroUsize::new(8).unwrap(),
    }
}

/// What the two agents share.
#[derive(Default)]
struct Desk {
    /// Edits sent to the navigator so far.
    edits: AtomicUsize,
    /// The navigator's messages to the driver.
    notes: Mutex<Vec<String>>,
    /// How many of `notes` the driver has read.
    read: AtomicUsize,
}

/// The driver's loop: like `harness_policies::Chat`, except that the navigator's messages are
/// added to the history before each model call, and an answer stands only once the navigator has
/// reviewed it, and every edit before it, without sending a message.
struct Driver {
    navigator: AgentId,
    desk: Arc<Desk>,
    turns: Turns,
}

#[async_trait]
impl Policy for Driver {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "Driver".into()
    }

    async fn run(&self, session: &mut Session) -> harness_core::Result<Arc<Message>> {
        let mut turns = TurnLoop::new(&self.turns);
        let mut answer: Option<Arc<Message>> = None;
        loop {
            if let Some(answer) = &answer {
                let done = text_content(format!("The driver says it is done:\n{}", answer.text()));
                // A failed review leaves nothing for the driver to read.
                let _ = session.cx().request(self.navigator, done, Duration::MAX).await;
            }
            let mut heard = false;
            while let Some(note) = session.try_recv()? {
                term::note_as("driver", "1;33", format!("✉ {}", note.text()));
                session.push(Message::user(note.text())).await?;
                self.desk.read.fetch_add(1, Ordering::SeqCst);
                heard = true;
            }
            if let Some(answer) = answer.take()
                && !heard
            {
                return Ok(answer);
            }
            let request = session.build_request().await?;
            let outcome = session.step(request, self.turns.max_tool_concurrency).await?;
            if turns.next_action(session, &outcome).await? == Action::Finish {
                answer = Some(outcome.message);
            }
        }
    }
}

/// Tool middleware that sends each `edit` and `write_file` that succeeds to the navigator, as the
/// diff it made to its file: the one `edit` returns, or one made here for `write_file`.
struct Handoff {
    repo: PathBuf,
    write: Arc<WriteFileTool>,
    navigator: AgentId,
    desk: Arc<Desk>,
}

#[async_trait]
impl Middleware<ToolCall> for Handoff {
    async fn handle(&self, req: ToolCallReq, next: Next<ToolCall>) -> Result<ToolValue, ToolError> {
        let before = match req.name.as_str() {
            "edit" => None,
            "write_file" => {
                let path = Path::new(req.input["file_path"].as_str().unwrap_or_default());
                let path = self.write.resolve_path(path);
                Some(path.ok().and_then(|path| std::fs::read_to_string(path).ok()))
            }
            _ => return next.run(req).await,
        };
        let cx = req.cx.clone();
        let result = next.run(req).await?;
        let ToolValue::Json(output) = &result else { return Ok(result) };
        let path = Path::new(output["path"].as_str().unwrap_or_default());
        let diff = match before {
            None => output["diff"].as_str().unwrap_or_default().to_string(),
            Some(before) => {
                let after = std::fs::read_to_string(path).unwrap_or_default();
                let diff = TextDiff::from_lines(before.as_deref().unwrap_or_default(), &after);
                let name = path.strip_prefix(&self.repo).unwrap_or(path).display().to_string();
                diff.unified_diff().header(&name, &name).to_string()
            }
        };
        if !diff.is_empty() {
            self.hand_off(&cx, path, &diff);
        }
        Ok(result)
    }
}

impl Handoff {
    fn hand_off(&self, cx: &Cx, path: &Path, diff: &str) {
        let name = path.strip_prefix(&self.repo).unwrap_or(path).display().to_string();
        show(&name, diff);
        let desk = &self.desk;
        let n = desk.edits.fetch_add(1, Ordering::SeqCst) + 1;
        let unread = desk.notes.lock().unwrap().len() - desk.read.load(Ordering::SeqCst);
        let unread = match unread {
            0 => String::new(),
            1 => " (made before the driver read your last message)".into(),
            n => format!(" (made before the driver read your last {n} messages)"),
        };
        let edit = format!("Edit {n}, to {name}{unread}:\n```diff\n{diff}```");
        let _ = cx.send(self.navigator, text_content(edit));
    }
}

/// Print the changed lines of `diff` under the driver's label, at most 20 of them.
fn show(name: &str, diff: &str) {
    term::note_as("driver", "1", format!("✎ {name} → navigator"));
    let changed: Vec<&str> =
        diff.lines().skip(2).filter(|line| line.starts_with(['+', '-'])).collect();
    for line in changed.iter().take(20) {
        term::note_as("driver", if line.starts_with('+') { "32" } else { "2;31" }, line);
    }
    if changed.len() > 20 {
        term::note_as("driver", "2", format!("… {} more lines", changed.len() - 20));
    }
}

/// The navigator's line to the driver.
struct TellDriver {
    driver: AgentId,
    desk: Arc<Desk>,
}

#[derive(Deserialize, JsonSchema)]
struct Note {
    /// What the driver should change, naming the file.
    message: String,
}

impl Tool for TellDriver {
    type Input = Note;
    type Output = String;

    fn name(&self) -> &str {
        "tell_driver"
    }

    fn description(&self) -> &str {
        "Send the driver a message. It reads it before its next model call, even if it has finished."
    }

    async fn call(&self, input: Note, cx: Cx) -> Result<String, ToolError> {
        let note = format!("navigator: {}", input.message.trim());
        self.desk.notes.lock().unwrap().push(input.message);
        cx.send(self.driver, text_content(note)).map_err(ToolError::message)?;
        Ok("sent".into())
    }
}

/// Bash options whose environment leaves out credentials.
fn without_secrets() -> BashOptions {
    let remove_env = std::env::vars_os()
        .map(|(name, _)| name)
        .filter(|name| {
            let name = name.to_string_lossy().to_uppercase();
            ["KEY", "TOKEN", "SECRET", "PASSWORD"].iter().any(|s| name.contains(s))
        })
        .collect();
    BashOptions { remove_env, ..BashOptions::default() }
}
