//! Property test of the Durability and Cancellation guarantees. Each case generates one agent run
//! (a model script, tools, a tool concurrency limit, and a point at which to stop it), runs it,
//! checks the journal and the live history against each other, then resumes the agent from the
//! journal on a fresh runtime and checks the resumed run.
//!
//! Each case runs on its own current-thread Tokio runtime with paused time, so tools that sleep
//! finish instantly and a stop lands at the same place on every replay.

mod common;

use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use async_trait::async_trait;
use futures::TryStreamExt;
use futures::stream::BoxStream;
use harness_core::Agent;
use harness_core::AgentId;
use harness_core::Block;
use harness_core::Cx;
use harness_core::DynTool;
use harness_core::Error;
use harness_core::Event;
use harness_core::Harness;
use harness_core::Journal;
use harness_core::Lifetime;
use harness_core::Lineage;
use harness_core::Message;
use harness_core::Policy;
use harness_core::Record;
use harness_core::Result;
use harness_core::Role;
use harness_core::Session;
use harness_core::StopReason;
use harness_core::ToolError;
use harness_core::ToolErrorKind;
use harness_core::ToolResult;
use harness_core::ToolSpec;
use harness_core::ToolValue;
use harness_core::event::AgentFinished;
use harness_core::event::CustomEvent;
use harness_core::render_text;
use harness_testing::MemoryJournal;
use harness_testing::ScriptedProvider;
use harness_testing::Step;
use hegel::TestCase;
use hegel::generators as gs;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;
use serde_json::json;
use tokio::sync::Notify;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy, Debug, PartialEq)]
enum ToolKind {
    /// Returns `ok` at once.
    Ok,
    /// Fails with a tool error.
    Fail,
    /// Sleeps for a minute, then returns `waited`, so other calls and stops land while it runs.
    Wait,
    /// Records a [`Checkpoint`] tagged with its call id, then returns `recorded`.
    Record,
}

impl ToolKind {
    const ALL: [ToolKind; 4] = [ToolKind::Ok, ToolKind::Fail, ToolKind::Wait, ToolKind::Record];

    fn name(self) -> &'static str {
        match self {
            ToolKind::Ok => "ok",
            ToolKind::Fail => "fail",
            ToolKind::Wait => "wait",
            ToolKind::Record => "record",
        }
    }

    fn named(name: &str) -> ToolKind {
        *Self::ALL.iter().find(|k| k.name() == name).expect("a planned tool")
    }
}

#[derive(Clone, Debug)]
enum StepPlan {
    /// A text-only reply that answers.
    Final,
    /// A reply calling these tools in parallel.
    Tools(Vec<ToolKind>),
    /// The provider fails the call.
    ProviderError,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum StopKind {
    Cancel,
    Close,
    Shutdown,
}

#[derive(Clone, Debug, PartialEq)]
enum StopAt {
    /// Right after the agent's n-th journal append (1-based) succeeds; never on the append of
    /// its `AgentFinished`.
    AfterAppend(usize),
    /// When the tool call with this id starts.
    InTool(String),
}

#[derive(Clone, Debug)]
enum Stop {
    None,
    At(StopKind, StopAt),
    /// `MemoryJournal::fail_after(n)`: the (n+1)-th append and every later one fail.
    JournalFailsAfter(usize),
}

#[derive(Clone, Debug)]
struct Plan {
    steps: Vec<StepPlan>,
    concurrency: usize,
    stop: Stop,
}

fn call_id(step: usize, call: usize) -> String {
    format!("s{step}c{call}")
}

fn draw_index(tc: &TestCase, max: usize) -> usize {
    tc.draw(gs::integers::<usize>().min_value(0).max_value(max))
}

fn draw_plan(tc: &TestCase) -> Plan {
    let len = tc.draw(gs::integers::<usize>().min_value(1).max_value(8));
    let steps: Vec<StepPlan> = (0..len)
        .map(|_| match draw_index(tc, 9) {
            0 | 1 => StepPlan::Final,
            2 => StepPlan::ProviderError,
            _ => {
                let calls = tc.draw(gs::integers::<usize>().min_value(1).max_value(4));
                StepPlan::Tools((0..calls).map(|_| ToolKind::ALL[draw_index(tc, 3)]).collect())
            }
        })
        .collect();
    let concurrency = tc.draw(gs::integers::<usize>().min_value(1).max_value(4));
    let call_ids: Vec<String> = steps
        .iter()
        .enumerate()
        .flat_map(|(s, step)| match step {
            StepPlan::Tools(kinds) => (0..kinds.len()).map(|c| call_id(s, c)).collect(),
            _ => Vec::new(),
        })
        .collect();
    let stop = match draw_index(tc, 3) {
        0 => Stop::None,
        1 => Stop::JournalFailsAfter(draw_index(tc, 24)),
        _ => {
            let kind = [StopKind::Cancel, StopKind::Close, StopKind::Shutdown][draw_index(tc, 2)];
            let at = if !call_ids.is_empty() && tc.draw(gs::booleans()) {
                StopAt::InTool(call_ids[draw_index(tc, call_ids.len() - 1)].clone())
            } else {
                StopAt::AfterAppend(tc.draw(gs::integers::<usize>().min_value(1).max_value(12)))
            };
            Stop::At(kind, at)
        }
    };
    Plan { steps, concurrency, stop }
}

fn script(steps: &[StepPlan], first: usize) -> Vec<Step> {
    steps
        .iter()
        .enumerate()
        .map(|(i, step)| {
            let s = first + i;
            match step {
                StepPlan::Final => Step::text(format!("final {s}")),
                StepPlan::ProviderError => Step::error("scripted failure"),
                StepPlan::Tools(kinds) => {
                    Step::tool_uses(kinds.iter().enumerate().map(|(c, k)| {
                        let id = call_id(s, c);
                        (id.clone(), k.name(), json!({ "tag": id }))
                    }))
                }
            }
        })
        .collect()
}

/// How a script run from its start ends when nothing stops it: with a final reply, or with a
/// provider error (a scripted one, or the script running out).
fn ends_with_final(steps: &[StepPlan]) -> bool {
    for step in steps {
        match step {
            StepPlan::Final => return true,
            StepPlan::ProviderError => return false,
            StepPlan::Tools(_) => {}
        }
    }
    false
}

#[derive(Debug, Serialize, Deserialize)]
struct Checkpoint {
    tag: String,
}

impl CustomEvent for Checkpoint {
    const KIND: &'static str = "durability_properties.checkpoint";
}

/// State shared by one run's policy, tools, journal, and driver: the pending stop, what the
/// agent looked like when it stopped, and the checkpoints its tools journaled.
struct Probe {
    stop: Mutex<Option<(StopKind, StopAt)>>,
    /// The stop fired, before the agent's `AgentFinished` was journaled.
    fired: AtomicBool,
    /// The agent's parent; cancelling it cancels the agent from outside.
    parent: OnceLock<Cx>,
    /// Stops the driver performs: close and shutdown.
    to_driver: mpsc::UnboundedSender<StopKind>,
    /// The driver has closed the agent's inbox.
    released: Notify,
    /// The agent's cancel token, once its policy has started.
    agent_token: Mutex<Option<CancellationToken>>,
    /// A driver-performed stop fired before the policy started, so the policy waits for it.
    pause_at_start: AtomicBool,
    recorded: Mutex<Vec<String>>,
    live: Mutex<Option<Vec<Arc<Message>>>>,
    lineage: Mutex<Option<(Lineage, u32)>>,
}

impl Probe {
    fn new(stop: Option<(StopKind, StopAt)>) -> (Arc<Self>, mpsc::UnboundedReceiver<StopKind>) {
        let (to_driver, from_probe) = mpsc::unbounded_channel();
        let probe = Arc::new(Self {
            stop: Mutex::new(stop),
            fired: AtomicBool::new(false),
            parent: OnceLock::new(),
            to_driver,
            released: Notify::new(),
            agent_token: Mutex::new(None),
            pause_at_start: AtomicBool::new(false),
            recorded: Mutex::new(Vec::new()),
            live: Mutex::new(None),
            lineage: Mutex::new(None),
        });
        (probe, from_probe)
    }

    /// Takes the pending stop if it is due at `here`.
    fn due(&self, here: impl Fn(&StopAt) -> bool) -> Option<StopKind> {
        let mut stop = self.stop.lock().unwrap();
        let kind = stop.as_ref().filter(|(_, at)| here(at)).map(|(kind, _)| *kind)?;
        *stop = None;
        self.fired.store(true, Ordering::SeqCst);
        Some(kind)
    }

    /// Hands a close or shutdown to the driver and holds the agent still until it has landed:
    /// until the driver has closed the agent's inbox, or the agent's token is cancelled.
    async fn hand_to_driver(&self, kind: StopKind, token: Option<CancellationToken>) {
        self.to_driver.send(kind).unwrap();
        match token {
            Some(token) => wait_for_driver(&self.released, &token).await,
            None => self.pause_at_start.store(true, Ordering::SeqCst),
        }
    }
}

async fn wait_for_driver(released: &Notify, token: &CancellationToken) {
    tokio::select! {
        _ = released.notified() => {}
        _ = token.cancelled() => {}
    }
}

/// Calls the model and dispatches tool calls until the model answers, stopping between
/// steps once its inbox is closed. Records its lineage and, when it returns, its history in the
/// probe.
struct Loop {
    probe: Arc<Probe>,
    concurrency: NonZeroUsize,
}

#[async_trait]
impl Policy for Loop {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "Loop".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        let cx = session.cx().clone();
        *self.probe.lineage.lock().unwrap() = Some((cx.lineage().clone(), cx.lineage().depth()));
        *self.probe.agent_token.lock().unwrap() = Some(cx.cancel_token());
        if self.probe.pause_at_start.load(Ordering::SeqCst) {
            wait_for_driver(&self.probe.released, &cx.cancel_token()).await;
        }
        let result = drive(session, self.concurrency).await;
        *self.probe.live.lock().unwrap() = Some(session.history().to_vec());
        result
    }
}

async fn drive(session: &mut Session, concurrency: NonZeroUsize) -> Result<Arc<Message>> {
    loop {
        if matches!(session.try_recv(), Err(Error::Closed)) {
            return Ok(session
                .last_reply()
                .map(|reply| reply.outcome.message.clone())
                .unwrap_or_else(|| Arc::new(Message::assistant(""))));
        }
        let request = session.build_request().await?;
        let outcome = session.step(request, concurrency).await?;
        if outcome.stop == StopReason::EndTurn {
            return Ok(outcome.message);
        }
    }
}

struct PlanTool {
    kind: ToolKind,
    probe: Arc<Probe>,
}

#[async_trait]
impl DynTool for PlanTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.kind.name().into(),
            description: "A tool of the generated plan.".into(),
            input_schema: json!({"type": "object"}),
        }
    }
    fn output_schema(&self) -> Value {
        json!({})
    }
    async fn invoke(&self, input: Value, cx: Cx) -> Result<ToolValue, ToolError> {
        let tag = input["tag"].as_str().expect("a tag").to_string();
        match self.probe.due(|at| *at == StopAt::InTool(tag.clone())) {
            Some(StopKind::Cancel) => cx.cancel(cx.agent_id()).expect("the agent is running"),
            Some(kind) => self.probe.hand_to_driver(kind, Some(cx.cancel_token())).await,
            None => {}
        }
        let text = match self.kind {
            ToolKind::Ok => "ok",
            ToolKind::Fail => return Err(ToolError::message("failed")),
            ToolKind::Wait => {
                tokio::time::sleep(Duration::from_secs(60)).await;
                "waited"
            }
            ToolKind::Record => {
                cx.record(&Checkpoint { tag: tag.clone() }).await?;
                self.probe.recorded.lock().unwrap().push(tag);
                "recorded"
            }
        };
        Ok(ToolValue::text(text))
    }
}

fn agent(provider: Arc<ScriptedProvider>, probe: &Arc<Probe>, concurrency: NonZeroUsize) -> Agent {
    let mut agent = Agent::new(provider, Arc::new(Loop { probe: probe.clone(), concurrency }));
    for kind in ToolKind::ALL {
        agent = agent.tool(Arc::new(PlanTool { kind, probe: probe.clone() }));
    }
    agent
}

/// A [`MemoryJournal`] that fires the probe's stop after a given append and counts appends.
struct StopJournal {
    inner: Arc<MemoryJournal>,
    probe: Arc<Probe>,
    attempts: AtomicUsize,
}

#[async_trait]
impl Journal for StopJournal {
    async fn append(&self, events: &[Arc<Event>]) -> Result<()> {
        let n = self.attempts.fetch_add(1, Ordering::SeqCst) + 1;
        self.inner.append(events).await?;
        // The agent goes on while an attempt is written, so a stop after that has no fixed place in
        // what it does.
        if events.iter().any(|e| {
            matches!(e.as_ref(), Event::AgentFinished(_) | Event::ModelAttemptDiscarded(_))
        }) {
            return Ok(());
        }
        match self.probe.due(|at| *at == StopAt::AfterAppend(n)) {
            Some(StopKind::Cancel) => {
                let parent = self.probe.parent.get().expect("the parent is set");
                parent.cancel(parent.agent_id()).expect("the parent is running");
            }
            Some(kind) => {
                let token = self.probe.agent_token.lock().unwrap().clone();
                self.probe.hand_to_driver(kind, token).await;
            }
            None => {}
        }
        Ok(())
    }

    fn load(&self, agent: AgentId) -> BoxStream<'static, Result<Record>> {
        self.inner.load(agent)
    }

    fn agents(&self) -> BoxStream<'static, Result<AgentId>> {
        self.inner.agents()
    }
}

async fn journaled_history(journal: &MemoryJournal, id: AgentId) -> Vec<Arc<Message>> {
    harness_testing::transcript(journal.load(id).try_collect::<Vec<_>>().await.unwrap())
}

fn as_json(messages: &[Arc<Message>]) -> Vec<Value> {
    messages.iter().map(|m| serde_json::to_value(&**m).unwrap()).collect()
}

fn results_of(message: &Message) -> Vec<&ToolResult> {
    message.content.iter().filter_map(Block::as_tool_result).collect()
}

/// Consecutive tool messages answer their assistant's calls exactly once by ID. A failed
/// journal may leave only the final batch partially answered.
fn check_pairing(
    messages: &[Arc<Message>],
    allow_unanswered_tail: bool,
) -> std::result::Result<(), String> {
    let mut pending = Vec::new();
    for (i, message) in messages.iter().enumerate() {
        if !pending.is_empty() && message.role != Role::Tool {
            return Err(format!("message {i} follows unanswered calls {pending:?}"));
        }
        for call in message.tool_uses() {
            if message.role != Role::Assistant || pending.contains(&call.id.as_str()) {
                return Err(format!("message {i} has a misplaced or duplicate call {}", call.id));
            }
            pending.push(call.id.as_str());
        }
        let results = results_of(message);
        if message.role == Role::Tool {
            if results.is_empty() || results.len() != message.content.len() {
                return Err(format!("tool message {i} contains non-result or empty content"));
            }
            for result in results {
                let Some(index) = pending.iter().position(|id| *id == result.id) else {
                    return Err(format!(
                        "tool message {i} has orphaned or duplicate result {}",
                        result.id
                    ));
                };
                pending.remove(index);
            }
        } else if !results.is_empty() {
            return Err(format!("message {i} ({:?}) holds tool results", message.role));
        }
    }
    if !pending.is_empty() && !allow_unanswered_tail {
        return Err(format!("history ends with unanswered calls {pending:?}"));
    }
    Ok(())
}

/// Each tool result reads as its tool returns it, or is an error result that the runtime wrote:
/// `cancelled` in the batch ending at `cancelled_at` (the dispatch a cancel stopped),
/// `unknown outcome` where a shutdown stopped a dispatch or in a resume's repair, or a journal
/// error when the journal failed. Only the first two have a kind.
fn check_results(
    messages: &[Arc<Message>],
    cancelled_at: Option<usize>,
    journal_failed: bool,
) -> std::result::Result<(), String> {
    let cancelled_batch = cancelled_at.map(|last| {
        let first = messages[..last].iter().rposition(|m| m.role == Role::Assistant).unwrap() + 1;
        first..=last
    });
    for (i, message) in messages.iter().enumerate().filter(|(_, m)| m.role == Role::Tool) {
        let assistant = messages[..i].iter().rev().find(|m| m.role == Role::Assistant).unwrap();
        let uses = assistant.tool_uses();
        for result in results_of(message) {
            let tool_use = uses.iter().find(|call| call.id == result.id).expect("paired result");
            let text = render_text(&result.content);
            let kind = match (text.as_str(), result.is_error) {
                ("cancelled", true) => Some(ToolErrorKind::Cancelled),
                (common::UNKNOWN_OUTCOME, true) => Some(ToolErrorKind::UnknownOutcome),
                _ => None,
            };
            let ok = match (text.as_str(), result.is_error) {
                ("cancelled", true) => {
                    cancelled_batch.as_ref().is_some_and(|range| range.contains(&i))
                }
                (t, true) if t == common::UNKNOWN_OUTCOME => true,
                (t, true) if t.starts_with("journal error") => {
                    journal_failed && ToolKind::named(&tool_use.name) == ToolKind::Record
                }
                (t, is_error) => {
                    let expected = match ToolKind::named(&tool_use.name) {
                        ToolKind::Ok => ("ok", false),
                        ToolKind::Fail => ("failed", true),
                        ToolKind::Wait => ("waited", false),
                        ToolKind::Record => ("recorded", false),
                    };
                    (t, is_error) == expected
                }
            };
            if !ok || result.error_kind != kind {
                return Err(format!(
                    "message {i}: result {:?} ({text:?}, is_error {}, {:?}) of `{}`",
                    result.id, result.is_error, result.error_kind, tool_use.name
                ));
            }
        }
    }
    Ok(())
}

/// Every checkpoint lies after the message holding the tool use that recorded it and before the
/// tool message answering that use. Returns the checkpoint tags in journal order.
fn check_checkpoints(events: &[Arc<Event>]) -> std::result::Result<Vec<String>, String> {
    let position = |found: &dyn Fn(&Message) -> bool| {
        events
            .iter()
            .position(|e| matches!(e.as_ref(), Event::MessageAppended(m) if found(&m.message)))
    };
    let mut tags = Vec::new();
    for (i, event) in events.iter().enumerate() {
        let checkpoint = match event.as_ref() {
            Event::Custom(c) => c.parse(),
            _ => None,
        };
        let Some(Ok(Checkpoint { tag })) = checkpoint else { continue };
        let asked = position(&|m| m.tool_uses().iter().any(|u| u.id == tag));
        let answered = position(&|m| results_of(m).iter().any(|r| r.id == tag));
        if asked.is_none_or(|a| a >= i) || answered.is_some_and(|a| a < i) {
            return Err(format!(
                "checkpoint {tag} at {i}: tool use at {asked:?}, tool result at {answered:?}"
            ));
        }
        tags.push(tag);
    }
    Ok(tags)
}

/// The tool message a resume appends for tool uses left unanswered at the end of `history`.
fn repair(history: &[Arc<Message>]) -> Option<Message> {
    let last = history.iter().rposition(|message| message.role == Role::Assistant)?;
    let mut pending = history[last].tool_uses();
    for message in &history[last + 1..] {
        for result in results_of(message) {
            pending.retain(|call| call.id != result.id);
        }
    }
    if pending.is_empty() {
        return None;
    }
    let results = pending
        .into_iter()
        .map(|u| {
            let text: harness_core::Block = Block::text(common::UNKNOWN_OUTCOME);
            let error_kind = Some(ToolErrorKind::UnknownOutcome);
            ToolResult { id: u.id.clone(), content: vec![text], is_error: true, error_kind }
        })
        .collect();
    Some(Message::tool_results(results))
}

fn finished_of(events: &[Arc<Event>]) -> Vec<&AgentFinished> {
    events
        .iter()
        .filter_map(|e| match e.as_ref() {
            Event::AgentFinished(e) => Some(e),
            _ => None,
        })
        .collect()
}

fn describe(result: &Result<Arc<Message>>) -> String {
    match result {
        Ok(m) => format!("Ok({:?})", m.text()),
        Err(e) => format!("Err({e:?})"),
    }
}

/// `result` is the final reply that ends `live`.
fn is_final_reply(result: &Result<Arc<Message>>, live: &[Arc<Message>]) -> bool {
    let Ok(message) = result else { return false };
    let Some(last) = live.last() else { return false };
    last.role == Role::Assistant && last.tool_uses().is_empty() && same(message, last)
}

fn same(a: &Message, b: &Message) -> bool {
    serde_json::to_value(a).unwrap() == serde_json::to_value(b).unwrap()
}

async fn run_case(plan: Plan) {
    let memory = Arc::new(MemoryJournal::new());
    let trigger = match &plan.stop {
        Stop::At(kind, at) => Some((*kind, at.clone())),
        _ => None,
    };
    let fail_after = match plan.stop {
        Stop::JournalFailsAfter(n) => Some(n),
        _ => None,
    };
    if let Some(n) = fail_after {
        memory.fail_after(n);
    }
    let (probe, mut from_probe) = Probe::new(trigger.clone());
    let journal =
        Arc::new(StopJournal { inner: memory.clone(), probe: probe.clone(), attempts: 0.into() });
    let concurrency = NonZeroUsize::new(plan.concurrency).unwrap();
    let harness = Harness::builder(journal.clone()).build();
    let provider = Arc::new(ScriptedProvider::new(script(&plan.steps, 0)));

    let parent = probe.parent.get_or_init(|| Cx::for_test(&harness));
    let lineage = parent.lineage().child(parent.agent_id());
    let spawned = parent
        .spawn(agent(provider.clone(), &probe, concurrency), Lifetime::Agent)
        .prompt("go")
        .execute()
        .await;
    if fail_after == Some(0) {
        assert!(matches!(spawned, Err(Error::Journal(_))), "spawn: {:?}", spawned.err());
        assert!(memory.records().is_empty());
        harness.shutdown().await;
        return;
    }
    let handle = spawned.unwrap();
    let id = handle.id();
    let join = handle.join();
    tokio::pin!(join);
    let result = loop {
        tokio::select! {
            result = &mut join => break result,
            Some(kind) = from_probe.recv() => match kind {
                StopKind::Close => {
                    parent.close_inbox(id).unwrap();
                    probe.released.notify_one();
                }
                StopKind::Shutdown => harness.shutdown().await,
                StopKind::Cancel => unreachable!("cancels are synchronous"),
            },
        }
    };
    harness.shutdown().await;

    let fired = probe.fired.load(Ordering::SeqCst).then(|| trigger.as_ref().unwrap().0);
    let journal_failed = fail_after.is_some_and(|n| journal.attempts.load(Ordering::SeqCst) > n);
    let live = probe.live.lock().unwrap().clone().expect("the policy ran");
    let events = memory.events_of(id);
    let history = journaled_history(&memory, id).await;
    let outcome = describe(&result);

    // The journal holds exactly the live history, whether or not a write failed.
    assert_eq!(as_json(&history), as_json(&live), "journal vs live history; result {outcome}");
    if journal_failed {
        assert!(matches!(result, Err(Error::Journal(_))), "a failed write is loud: {outcome}");
        assert!(finished_of(&events).is_empty(), "AgentFinished cannot be journaled");
    }

    // Valid provider input in memory and in the journal.
    let cancelled = matches!(fired, Some(StopKind::Cancel | StopKind::Shutdown));
    let last_tool = live.iter().rposition(|m| m.role == Role::Tool);
    check_pairing(&live, journal_failed).unwrap();
    check_results(&live, last_tool.filter(|_| cancelled), journal_failed).unwrap();

    // The cancel cause and the result.
    if !journal_failed {
        let finished = finished_of(&events);
        assert_eq!(finished.len(), 1);
        let finished = finished[0];
        assert!(
            matches!(events.last().unwrap().as_ref(), Event::AgentFinished(_)),
            "AgentFinished is last"
        );
        assert_eq!(finished.error, result.as_ref().err().map(|e| e.to_string()));
        let expected_cause = match fired {
            Some(StopKind::Cancel) => Some(harness_core::CancelCause::Cancelled),
            Some(StopKind::Shutdown) => Some(harness_core::CancelCause::ShutDown),
            _ => None,
        };
        assert_eq!(finished.cancel_cause, expected_cause, "result {outcome}");
        let expected = match fired {
            Some(StopKind::Cancel) => {
                matches!(result, Err(Error::Cancelled)) || is_final_reply(&result, &live)
            }
            Some(StopKind::Shutdown) => {
                matches!(result, Err(Error::ShutDown)) || is_final_reply(&result, &live)
            }
            Some(StopKind::Close) => match &result {
                Ok(m) => match live.iter().rev().find(|m| m.role == Role::Assistant) {
                    Some(last) => same(m, last),
                    None => m.text().is_empty(),
                },
                Err(_) => false,
            },
            None if ends_with_final(&plan.steps) => is_final_reply(&result, &live),
            None => matches!(result, Err(Error::Provider(_))),
        };
        assert!(expected, "stop {fired:?}: result {outcome}");
    }

    // Resume on a fresh runtime from the shared journal, continuing the script.
    memory.fail_after(usize::MAX);
    let consumed = provider.calls().min(plan.steps.len());
    let rest = &plan.steps[consumed..];
    let resumed_provider = Arc::new(ScriptedProvider::new(
        script(rest, consumed).into_iter().chain([Step::text("resumed final")]),
    ));
    let (resumed_probe, _) = Probe::new(None);
    let harness = Harness::builder(memory.clone()).build();
    let resumed = harness
        .resume(id, agent(resumed_provider.clone(), &resumed_probe, concurrency))
        .execute()
        .await
        .unwrap();
    assert_eq!(resumed.id(), id);
    let resumed_result = resumed.join().await;
    harness.shutdown().await;

    let mut expected_first: Vec<Arc<Message>> = history.clone();
    expected_first.extend(repair(&history).map(Arc::new));
    assert_eq!(
        as_json(&resumed_provider.requests()[0].messages),
        as_json(&expected_first),
        "the resumed agent's first request is its journaled history, repaired"
    );
    assert_eq!(*resumed_probe.lineage.lock().unwrap(), Some((lineage.clone(), 2)));

    let events = memory.events_of(id);
    let spawns: Vec<(Lineage, bool)> = events
        .iter()
        .filter_map(|e| match e.as_ref() {
            Event::AgentSpawned(e) => Some(e),
            _ => None,
        })
        .map(|s| (s.lineage.clone(), s.resumed))
        .collect();
    assert_eq!(spawns, vec![(lineage.clone(), false), (lineage, true)]);

    let resumed_live = resumed_probe.live.lock().unwrap().clone().unwrap();
    let full = journaled_history(&memory, id).await;
    assert_eq!(as_json(&full), as_json(&resumed_live), "journal vs live history after resume");
    check_pairing(&full, false).unwrap();
    let first_run = live.len();
    check_results(&full, last_tool.filter(|_| cancelled), journal_failed).unwrap();
    assert!(
        full[first_run..]
            .iter()
            .all(|m| results_of(m).iter().all(|r| render_text(&r.content) != "cancelled")),
        "nothing is cancelled after the resume"
    );
    let resumed_script: Vec<StepPlan> = rest.iter().cloned().chain([StepPlan::Final]).collect();
    let expected = if ends_with_final(&resumed_script) {
        is_final_reply(&resumed_result, &resumed_live)
    } else {
        matches!(resumed_result, Err(Error::Provider(_)))
    };
    assert!(expected, "resumed result {}", describe(&resumed_result));
    let finished = finished_of(&events);
    assert!(finished.last().unwrap().cancel_cause.is_none());

    // Checkpoints sit between their tool use and its result. Every `Cx::record` that returned
    // Ok is journaled, in that order. A call aborted by a cancel while its journal append was in
    // flight may have been journaled without returning.
    let checkpoints = check_checkpoints(&events).unwrap();
    let mut recorded = probe.recorded.lock().unwrap().clone();
    recorded.extend(resumed_probe.recorded.lock().unwrap().iter().cloned());
    let (returned, aborted): (Vec<String>, Vec<String>) =
        checkpoints.iter().cloned().partition(|tag| recorded.contains(tag));
    assert_eq!(returned, recorded);
    let cancelled_calls: Vec<&str> = full
        .iter()
        .flat_map(|m| results_of(m))
        .filter(|r| {
            r.is_error
                && ["cancelled", common::UNKNOWN_OUTCOME]
                    .contains(&render_text(&r.content).as_str())
        })
        .map(|r| r.id.as_str())
        .collect();
    assert!(
        aborted.iter().all(|tag| cancelled_calls.contains(&tag.as_str())),
        "checkpoints {aborted:?} were journaled for calls that were not cancelled"
    );
}

/// 1000 cases run in under a second in a debug build.
#[hegel::test(test_cases = 1000)]
fn journal_and_history_survive_any_stop(tc: TestCase) {
    let plan = draw_plan(&tc);
    tc.note(&format!("{plan:#?}"));
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .unwrap();
    rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(3600), run_case(plan))
            .await
            .expect("the run finishes");
    });
}
