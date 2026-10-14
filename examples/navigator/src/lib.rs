//! Pair programming between two agents. The driver codes with file tools, unhindered. Each
//! `edit` and `write_file` that lands is sent to the navigator as a diff. The navigator, who
//! alone knows the house rules, reviews the edits as they arrive and messages the driver when one
//! needs changing; the driver reads those messages between its turns. The pair is done when the
//! driver has answered, the navigator has reviewed every edit, and no message is left unread.

use std::path::Path;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use async_trait::async_trait;
use harness_core::Agent;
use harness_core::AgentId;
use harness_core::Cx;
use harness_core::Error;
use harness_core::Harness;
use harness_core::Message;
use harness_core::Middleware;
use harness_core::Next;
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
use harness_middleware::TurnLimit;
use harness_policies::Action;
use harness_policies::next_action;
use harness_policies::run_until_end_turn;
use harness_tools::BashOptions;
use harness_tools::BashTool;
use harness_tools::EditFileTool;
use harness_tools::ReadFileTool;
use harness_tools::WriteFileTool;
use schemars::JsonSchema;
use serde::Deserialize;
use showcase_term as term;
use tokio::io::AsyncWriteExt as _;
use tokio::sync::watch;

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
edits. When the edits are fine, call no tool and reply `ok` and nothing else. You may read files \
with read_file.";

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
}

/// Run the driver on `pairing.task` with the navigator reviewing its edits, printing both.
pub async fn run(pairing: Pairing) -> anyhow::Result<Report> {
    let harness = Harness::builder().layer_model(Arc::new(Retry::new())).build();
    let printer = term::Printer::new().hide_thinking().spawn(harness.subscribe());
    let desk = Arc::new(Desk::default());
    let repo = &pairing.repo;

    let driver_inbox = harness.mailbox();
    let navigator = Agent::new(pairing.navigator, Arc::new(Navigator(desk.clone())))
        .name("navigator")
        .instructions(format!(
            "{NAVIGATOR}\n\nTask:\n{}\n\nHouse rules:\n{}",
            pairing.task, pairing.rules
        ))
        .tool(Arc::new(ReadFileTool::new(repo)?))
        .tool(Arc::new(TellDriver { driver: driver_inbox.id(), desk: desk.clone() }));
    let mut navigator = harness.spawn(navigator).execute().await?;

    let handoff = Handoff { repo: repo.clone(), navigator: navigator.id(), desk: desk.clone() };
    let driver = Agent::new(pairing.driver, Arc::new(Driver(desk.clone())))
        .name("driver")
        .instructions(DRIVER)
        .tool(Arc::new(ReadFileTool::new(repo)?))
        .tool(Arc::new(EditFileTool::new(repo)?))
        .tool(Arc::new(WriteFileTool::new(repo)?))
        .tool(Arc::new(BashTool::with_options(repo, without_secrets())?))
        .layer_model(Arc::new(TurnLimit::new(40)))
        .layer_tool(Arc::new(handoff));
    let mut driver =
        harness.spawn(driver).prompt(&pairing.task).inbox(&driver_inbox).execute().await?;
    let reply = driver.join().await.map(|message| message.text());

    let _ = harness.endpoint().close(navigator.id());
    let _ = navigator.join().await;
    harness.shutdown().await;
    printer.await?;
    let edits = desk.edits.load(Ordering::SeqCst);
    let notes = desk.notes.lock().unwrap().clone();
    Ok(Report { reply, edits, notes })
}

/// What the two agents share.
#[derive(Default)]
struct Desk {
    /// Edits sent to the navigator that it has not finished reviewing.
    unreviewed: watch::Sender<usize>,
    /// Edits sent to the navigator so far.
    edits: AtomicUsize,
    /// The navigator's messages to the driver.
    notes: Mutex<Vec<String>>,
    /// How many of `notes` the driver has read.
    read: AtomicUsize,
}

/// The driver's loop: like `harness_policies::Chat`, except that the navigator's messages are
/// added to the history before each model call, and an answer stands only once every edit is
/// reviewed and no message is waiting.
struct Driver(Arc<Desk>);

#[async_trait]
impl Policy for Driver {
    async fn run(&self, session: &mut Session) -> harness_core::Result<Arc<Message>> {
        let mut answer = None;
        loop {
            if answer.is_some() {
                let mut unreviewed = self.0.unreviewed.subscribe();
                tokio::select! {
                    ready = session.cx().wait_for_delivery() => ready?,
                    _ = unreviewed.wait_for(|n| *n == 0) => {}
                }
            }
            let mut heard = false;
            while let Some(note) = session.try_recv()? {
                term::note_as("driver", "1;33", format!("✉ {}", note.text()));
                session.push(Message::user(note.text())).await?;
                self.0.read.fetch_add(1, Ordering::SeqCst);
                heard = true;
            }
            if let Some(answer) = answer.take()
                && !heard
            {
                return Ok(answer);
            }
            let request = session.build_request().await?;
            let outcome = session.step(request).await?;
            if next_action(&outcome)? == Action::Finish {
                answer = Some(outcome.message);
            }
        }
    }
}

/// The navigator's loop: wait for edits, take every one that has arrived, and review them in one
/// go. Ends when its inbox is closed.
struct Navigator(Arc<Desk>);

#[async_trait]
impl Policy for Navigator {
    async fn run(&self, session: &mut Session) -> harness_core::Result<Arc<Message>> {
        loop {
            let mut edits = match session.recv().await {
                Ok(edit) => vec![edit],
                Err(Error::Closed) => return Ok(Arc::new(Message::assistant(""))),
                Err(e) => return Err(e),
            };
            while let Some(edit) = session.try_recv()? {
                edits.push(edit);
            }
            let plural = if edits.len() == 1 { "" } else { "s" };
            term::note_as("navigator", "2", format!("reviewing {} edit{plural}", edits.len()));
            for edit in &edits {
                session.push(Message::user(edit.text())).await?;
            }
            let review = run_until_end_turn(session, |_| {}).await;
            self.0.unreviewed.send_modify(|n| *n -= edits.len());
            match review {
                Err(e @ (Error::Cancelled | Error::ShutDown | Error::Journal(_))) => return Err(e),
                Err(e) => term::note_as("navigator", "31", format!("review failed: {e}")),
                Ok(_) => {}
            }
        }
    }
}

/// Tool middleware that sends each `edit` and `write_file` that succeeds to the navigator, as the
/// diff it made to its file.
struct Handoff {
    repo: PathBuf,
    navigator: AgentId,
    desk: Arc<Desk>,
}

#[async_trait]
impl Middleware<ToolCall> for Handoff {
    async fn handle(&self, req: ToolCallReq, next: Next<ToolCall>) -> Result<ToolValue, ToolError> {
        let path = req.input["file_path"].as_str().map(|path| self.repo.join(path));
        let (Some(path), "edit" | "write_file") = (path, req.name.as_str()) else {
            return next.run(req).await;
        };
        let before = tokio::fs::read_to_string(&path).await.unwrap_or_default();
        let cx = req.cx.clone();
        let result = next.run(req).await?;
        let name = path.strip_prefix(&self.repo).unwrap_or(&path).display().to_string();
        let diff = diff(&name, &before, &path).await.map_err(ToolError::message)?;
        if !diff.is_empty() {
            show(&name, &diff);
            let desk = &self.desk;
            let n = desk.edits.fetch_add(1, Ordering::SeqCst) + 1;
            let unread = desk.notes.lock().unwrap().len() - desk.read.load(Ordering::SeqCst);
            let unread = match unread {
                0 => String::new(),
                1 => " (made before the driver read your last message)".into(),
                n => format!(" (made before the driver read your last {n} messages)"),
            };
            let edit = format!("Edit {n}, to {name}{unread}:\n```diff\n{diff}```");
            desk.unreviewed.send_modify(|n| *n += 1);
            if cx.send(self.navigator, text_content(edit)).is_err() {
                desk.unreviewed.send_modify(|n| *n -= 1);
            }
        }
        Ok(result)
    }
}

/// `diff -u` from `before` to the file at `path` as it is now, labelled `name`.
async fn diff(name: &str, before: &str, path: &Path) -> std::io::Result<String> {
    let mut child = tokio::process::Command::new("diff")
        .args(["-u", "--label", &format!("a/{name}"), "--label", &format!("b/{name}"), "-"])
        .arg(path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut stdin = child.stdin.take().expect("stdin is piped");
    stdin.write_all(before.as_bytes()).await?;
    drop(stdin);
    let output = child.wait_with_output().await?;
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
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
