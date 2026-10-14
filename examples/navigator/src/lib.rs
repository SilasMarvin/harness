//! Pair programming between two models. The driver codes with file tools; the navigator reads
//! each `edit` and `write_file` call while the driver is still typing it. When what is typed so
//! far breaks the task or the house rules, the navigator cuts in: while the call is still
//! streaming, it sends the driver a one-line correction and interrupts it, which drops the
//! half-typed reply; once the call is typed, it refuses that call alone, with the correction as
//! its error. No call runs before the navigator has read all of it.

mod draft;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::Weak;
use std::time::Instant;

use anyhow::Context as _;
use async_trait::async_trait;
use harness_core::Agent;
use harness_core::Endpoint;
use harness_core::Error;
use harness_core::Event;
use harness_core::Events;
use harness_core::Harness;
use harness_core::Message;
use harness_core::ModelParams;
use harness_core::Policy;
use harness_core::Provider;
use harness_core::Session;
use harness_core::ToolCallReq;
use harness_core::ToolInputDelta;
use harness_core::text_content;
use harness_middleware::Approval;
use harness_middleware::Approver;
use harness_middleware::Retry;
use harness_middleware::TurnLimit;
use harness_policies::StructuredOutput;
use harness_policies::run_until_end_turn;
use harness_tools::BashTool;
use harness_tools::EditFileTool;
use harness_tools::ReadFileTool;
use harness_tools::WriteFileTool;
use schemars::JsonSchema;
use serde::Deserialize;
use showcase_term as term;
use tokio::sync::watch;

use crate::draft::Draft;
use crate::draft::Scan;

/// The tools whose input the navigator reads.
pub const WATCHED: [&str; 2] = ["edit", "write_file"];
/// How many characters the driver types between two reads, unless a hunk ends first.
pub const BATCH: usize = 400;

const DRIVER: &str = "You are the driver in a pair-programming session, working in the \
repository that is your working directory. Make the change the user asks for. Read files with \
read_file, change them only with edit and write_file, and run the tests with bash (`python3 -m \
unittest discover -s tests`). A navigator who knows the house rules reads your edits while you \
type them. When it disagrees it either cuts you off with a one-line correction or refuses the \
finished call with the correction as its error: follow it and carry on. When the change is done \
and the tests pass, reply with a two-line summary.";

const NAVIGATOR: &str = "You are the navigator in a pair-programming session. You read the \
driver's file edits while they are being typed and stop the ones that break the house rules or \
the task. Judge only what is already typed: a draft that stops mid-line is normal, and code that \
is still missing is not a fault. A file shown as \"(does not exist yet)\" is one the call \
creates. Set ok to false only for a clear violation you can point at in the typed text; then \
correction is one imperative sentence telling the driver what to do instead. Otherwise set ok \
to true and leave correction empty. Style and naming are not violations.";

/// The navigator's answer about a draft.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct Verdict {
    /// Whether what is typed so far may stand.
    pub ok: bool,
    /// One imperative sentence for the driver when `ok` is false; empty otherwise.
    pub correction: String,
}

/// What a run needs: the repository, the task, the rules the navigator enforces, and the two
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
    /// The driver's model params.
    pub driver_params: ModelParams,
    /// The navigator's model.
    pub navigator: Arc<dyn Provider>,
    /// The navigator's model params.
    pub navigator_params: ModelParams,
}

/// How a run went.
pub struct Report {
    /// The driver's final reply, or why it failed.
    pub reply: harness_core::Result<String>,
    /// How many drafts the navigator read.
    pub checks: usize,
    /// The navigator's corrections, in order: cuts mid-stream and refusals at the gate.
    pub cuts: Vec<String>,
    /// How many of `cuts` interrupted the driver mid-stream.
    pub mid_stream: usize,
}

/// Run the driver on `pairing.task` with the navigator reading along, printing both.
pub async fn run(pairing: Pairing) -> anyhow::Result<Report> {
    let harness = Arc::new(Harness::builder().layer_model(Arc::new(Retry::new())).build());
    let events = harness.subscribe();
    let printer = term::Printer::new().hide("navigator").spawn(harness.subscribe());
    let (drafts, reviews) = watch::channel(None);
    let navigator = Arc::new(Navigator {
        harness: Arc::downgrade(&harness),
        agent: Agent::new(pairing.navigator, Arc::new(StructuredOutput::<Verdict>::new()))
            .name("navigator")
            .instructions(NAVIGATOR)
            .params(pairing.navigator_params),
        brief: format!("Task:\n{}\n\nHouse rules:\n{}", pairing.task, pairing.rules),
        repo: pairing.repo.clone(),
        endpoint: harness.endpoint(),
        drafts,
        state: Mutex::default(),
    });
    let watcher = tokio::spawn(navigator.clone().watch(events));
    let reviewer = tokio::spawn(navigator.clone().review(reviews));

    let repo = &pairing.repo;
    let driver = Agent::new(pairing.driver, Arc::new(Pair))
        .name("driver")
        .instructions(DRIVER)
        .params(pairing.driver_params)
        .tool(Arc::new(ReadFileTool::new(repo)?))
        .tool(Arc::new(EditFileTool::new(repo)?))
        .tool(Arc::new(WriteFileTool::new(repo)?))
        .tool(Arc::new(BashTool::new(repo)?))
        .layer_model(Arc::new(TurnLimit::new(40)))
        .layer_tool(Arc::new(Approval::new(navigator.clone())));
    let mut handle = harness.spawn(driver).prompt(&pairing.task).execute().await?;
    let reply = handle.join().await.map(|message| message.text());

    reviewer.abort();
    harness.shutdown().await;
    let _ = watcher.await;
    printer.await?;
    let state = navigator.state.lock().unwrap();
    Ok(Report {
        reply,
        checks: state.checks,
        cuts: state.cuts.clone(),
        mid_stream: state.mid_stream,
    })
}

/// Runs like `harness_policies::Chat`, except that an interrupt does not end it: it waits for
/// the delivery that says why, adds it to the history as a user message, and goes on.
pub struct Pair;

#[async_trait]
impl Policy for Pair {
    async fn run(&self, session: &mut Session) -> harness_core::Result<Arc<Message>> {
        loop {
            match run_until_end_turn(session, |_| {}).await {
                Err(Error::Interrupted) => {
                    let correction = session.recv().await?;
                    session.push(Message::user(correction.text())).await?;
                }
                done => return done,
            }
        }
    }
}

struct Navigator {
    harness: Weak<Harness>,
    agent: Agent,
    brief: String,
    repo: PathBuf,
    endpoint: Endpoint,
    drafts: watch::Sender<Option<Draft>>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// The driver's call being typed, as far as it has streamed; `None` once the reply is
    /// complete.
    typing: Option<(Scan, Draft)>,
    /// Characters of `typing` already sent for review.
    sent: usize,
    /// Tool uses whose fate is decided; absent ones are still open.
    decided: HashMap<String, Decided>,
    checks: usize,
    cuts: Vec<String>,
    mid_stream: usize,
}

#[derive(Clone)]
enum Decided {
    Approved,
    Cut(String),
}

impl Decided {
    fn verdict(&self) -> Result<(), String> {
        match self {
            Decided::Approved => Ok(()),
            Decided::Cut(correction) => Err(correction.clone()),
        }
    }
}

impl Navigator {
    /// Show the driver's watched tool input as it streams, and hand a draft to the reviewer
    /// every [`BATCH`] characters and at the end of each hunk.
    async fn watch(self: Arc<Self>, mut events: Events) {
        let mut driver = None;
        while let Ok(event) = events.recv().await {
            if let Event::AgentSpawned(spawned) = &*event
                && spawned.name.as_deref() == Some("driver")
            {
                driver = Some(spawned.agent);
            }
            if event.agent().is_none() || event.agent() != driver {
                continue;
            }
            match &*event {
                Event::ToolInputDelta(delta) if WATCHED.contains(&delta.name.as_str()) => {
                    self.typed(delta);
                }
                Event::ToolCallRequested(_) => self.state.lock().unwrap().typing = None,
                _ => {}
            }
        }
    }

    fn typed(&self, delta: &ToolInputDelta) {
        let mut guard = self.state.lock().unwrap();
        let state = &mut *guard;
        if state.decided.contains_key(&delta.tool_use) {
            return;
        }
        if state.typing.as_ref().is_none_or(|(_, draft)| draft.tool_use != delta.tool_use) {
            let draft = Draft::new(&delta.tool_use, &delta.name, delta.agent);
            state.typing = Some((Scan::default(), draft));
            state.sent = 0;
        }
        let Some((scan, draft)) = &mut state.typing else { return };
        let mut lines = Vec::new();
        let mut hunk_ended = false;
        for piece in scan.feed(&delta.json) {
            hunk_ended |= draft.feed(piece, &mut lines);
        }
        lines.iter().for_each(|line| show(line));
        let typed = draft.so_far().len();
        if hunk_ended || typed >= state.sent + BATCH {
            let draft = draft.clone();
            state.sent = typed;
            self.drafts.send_replace(Some(draft));
        }
    }

    /// Review the latest draft the watcher handed over, skipping ones superseded meanwhile.
    async fn review(self: Arc<Self>, mut drafts: watch::Receiver<Option<Draft>>) {
        while drafts.changed().await.is_ok() {
            let draft = drafts.borrow_and_update().clone();
            if let Some(draft) = draft {
                let _ = self.check(draft).await;
            }
        }
    }

    /// Ask the navigator about `draft`: `Ok` if it may stand, otherwise the correction. A
    /// navigator that fails to answer lets it stand. A cut while the call is still streaming
    /// also sends the correction to the driver and interrupts it.
    async fn check(&self, draft: Draft) -> Result<(), String> {
        if let Some(decided) = self.state.lock().unwrap().decided.get(&draft.tool_use) {
            return decided.verdict();
        }
        let started = Instant::now();
        let verdict = self.ask(&draft).await;
        let took = format!("{:.1}s", started.elapsed().as_secs_f32());
        let mut state = self.state.lock().unwrap();
        state.checks += 1;
        if let Some(decided) = state.decided.get(&draft.tool_use) {
            return decided.verdict();
        }
        let read = draft.so_far().len();
        let verdict = verdict.unwrap_or_else(|e| {
            term::note_as("navigator", "31", format!("could not read the draft: {e}"));
            Verdict { ok: true, correction: String::new() }
        });
        if verdict.ok {
            if draft.done {
                state.decided.insert(draft.tool_use.clone(), Decided::Approved);
                term::note_as("navigator", "32", format!("✓ all {read} chars, go ahead ({took})"));
            } else {
                term::note_as("navigator", "2", format!("✓ first {read} chars ({took})"));
            }
            return Ok(());
        }

        let correction = verdict.correction.trim().to_string();
        state.decided.insert(draft.tool_use.clone(), Decided::Cut(correction.clone()));
        state.cuts.push(correction.clone());
        let path = if draft.path.is_empty() { "(file not named yet)" } else { &draft.path };
        let what = format!("{} {path}", draft.name);
        let streaming = match &mut state.typing {
            Some((_, typing)) if typing.tool_use == draft.tool_use => Some(typing.cut_line()),
            _ => None,
        };
        let Some(cut_line) = streaming else {
            let refused = format!("✂ REFUSED before it ran, {read} chars of {what} read ({took})");
            term::note_as("navigator", "1;31", format!("{refused}: {correction}"));
            return Err(correction);
        };
        state.mid_stream += 1;
        show(format!("{} ✂", cut_line.as_deref().unwrap_or_default()).trim_start());
        let cut = format!("✂ CUT mid-stream after reading {read} chars of {what} ({took})");
        term::note_as("navigator", "1;31", format!("{cut}: {correction}"));
        drop(state);

        let typed = cut_line.map(|line| format!(" You had typed up to: `{line}`."));
        let message = format!(
            "Navigator, stopping your {} of {path}: {correction}{}",
            draft.name,
            typed.unwrap_or_default()
        );
        let _ = self.endpoint.send(draft.driver, text_content(message));
        let _ = self.endpoint.interrupt(draft.driver);
        Err(correction)
    }

    async fn ask(&self, draft: &Draft) -> anyhow::Result<Verdict> {
        let (path, file) = match draft.path.as_str() {
            "" => ("The file", "(its path is not typed yet; it may exist)".to_string()),
            path => {
                let file = std::fs::read_to_string(self.repo.join(path));
                (path, file.unwrap_or_else(|_| "(does not exist yet)".into()))
            }
        };
        let diff = tokio::process::Command::new("git")
            .args(["diff", "--no-color"])
            .current_dir(&self.repo)
            .output()
            .await
            .map(|out| String::from_utf8_lossy(&out.stdout).into_owned())
            .unwrap_or_default();
        let progress = if draft.done {
            "has finished typing"
        } else {
            "is still typing, so it stops mid-stream,"
        };
        let prompt = format!(
            "{}\n\nChanges made so far:\n```diff\n{diff}```\n\n{path} as it is now:\n```\n{file}\n```\n\n\
             The driver {progress} this `{}` call (\"-\" lines are replaced by \"+\" lines):\n\
             ```\n{}\n```",
            self.brief,
            draft.name,
            draft.so_far()
        );
        let harness = self.harness.upgrade().context("the harness has shut down")?;
        let mut navigator = harness.spawn(self.agent.clone()).prompt(prompt).execute().await?;
        let reply = navigator.join().await?;
        Ok(StructuredOutput::<Verdict>::parse(&reply)?)
    }
}

/// The gate: a watched call runs only once the navigator has read all of it.
#[async_trait]
impl Approver for Navigator {
    async fn approve(&self, req: &ToolCallReq) -> Result<(), String> {
        if !WATCHED.contains(&req.name.as_str()) {
            return Ok(());
        }
        let mut draft = Draft::new(req.id(), &req.name, req.cx.agent_id());
        for piece in Scan::default().feed(&req.input.to_string()) {
            draft.feed(piece, &mut Vec::new());
        }
        draft.done = true;
        self.check(draft).await.map_err(|correction| format!("navigator: {correction}"))
    }
}

fn show(line: &str) {
    let sgr = match line.chars().next() {
        Some('+') => "32",
        Some('-') => "2;31",
        _ => "1",
    };
    term::note_as("driver", sgr, line);
}
