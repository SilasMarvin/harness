//! Property test: it makes no difference to an agent's state how its work is divided into runs, nor
//! what else its journal holds. The same operations are run in one run of the agent and in one run
//! each. What a resume finds of the first is compared with the live state, also in a journal with
//! events of a later build and in one without the records a checkpoint supersedes.

mod common;

use std::sync::Arc;
use std::sync::Mutex;

use common::ONE;
use common::check_settled;
use common::ok_tool;
use common::policy;
use futures::FutureExt;
use futures::StreamExt;
use futures::TryStreamExt;
use futures::stream::BoxStream;
use harness_core::Agent;
use harness_core::AgentId;
use harness_core::AgentUsage;
use harness_core::Block;
use harness_core::CustomBlock;
use harness_core::Error;
use harness_core::Event;
use harness_core::Harness;
use harness_core::Journal;
use harness_core::Message;
use harness_core::ModelParams;
use harness_core::ModelRequest;
use harness_core::Outcome;
use harness_core::Provider;
use harness_core::ProviderEvent;
use harness_core::Record;
use harness_core::Result;
use harness_core::Role;
use harness_core::Session;
use harness_core::StopReason;
use harness_core::ToolResult;
use harness_core::ToolUse;
use harness_core::Usage;
use harness_core::event::AgentSpawned;
use harness_core::event::CustomEvent;
use harness_core::text_content;
use harness_testing::MemoryJournal;
use hegel::TestCase;
use hegel::generators as gs;
use serde_json::Value;
use serde_json::json;

#[derive(serde::Serialize, serde::Deserialize)]
struct Mark(usize);

impl CustomEvent for Mark {
    const KIND: &'static str = "runs.mark";
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Cite {
    number: usize,
}

impl CustomBlock for Cite {
    const TAG: &'static str = "runs.cite";
}

fn tokens(input_tokens: u64) -> Usage {
    Usage { input_tokens, output_tokens: 1, ..Usage::default() }
}

/// Calls the tool `ok` and one that does not exist if a request asks for it, and answers otherwise.
struct Model;

/// The request field that has [`Model`] call tools, with ids that end in its value.
const CALLS: &str = "calls";

impl Provider for Model {
    fn model(&self) -> &str {
        "model"
    }

    fn complete(&self, request: ModelRequest) -> BoxStream<'static, ProviderEvent> {
        let done = match request.params.extra.get(CALLS) {
            Some(number) => {
                let tool_use = |name: &str| ToolUse {
                    id: format!("{name}{number}"),
                    name: name.into(),
                    input: json!({}),
                };
                let content = vec![tool_use("ok").into(), tool_use("missing").into()];
                ProviderEvent::Done { content, stop: StopReason::ToolUse, usage: tokens(100) }
            }
            None => ProviderEvent::Done {
                content: vec![Block::text(format!("after {}", request.messages.len()))],
                stop: StopReason::EndTurn,
                usage: tokens(7),
            },
        };
        futures::stream::iter([done]).boxed()
    }
}

#[derive(Clone, Copy, Debug)]
enum Act {
    PushUser,
    PushAssistant,
    PushCustomBlock,
    Call,
    Step,
    AnswerByHand,
    Sample,
    AppendNew,
    AppendSample,
    AppendLastReply,
    SampleWithOpenCalls,
    KeepTheLastMessage,
    Summarize,
    Record,
    Interrupt,
    InterruptWithNote,
    InterruptOpenCalls,
}

const ACTS: [Act; 17] = [
    Act::PushUser,
    Act::PushAssistant,
    Act::PushCustomBlock,
    Act::Call,
    Act::Step,
    Act::AnswerByHand,
    Act::Sample,
    Act::AppendNew,
    Act::AppendSample,
    Act::AppendLastReply,
    Act::SampleWithOpenCalls,
    Act::KeepTheLastMessage,
    Act::Summarize,
    Act::Record,
    Act::Interrupt,
    Act::InterruptWithNote,
    Act::InterruptOpenCalls,
];

/// A request for the history, whose reply calls tools with ids that end in `number`.
async fn calling(session: &mut Session, number: usize) -> Result<ModelRequest> {
    let mut request = session.build_request().await?;
    request.params.extra.insert(CALLS.into(), json!(number));
    Ok(request)
}

fn interrupt(session: &Session, note: Option<usize>) -> Result<()> {
    let note = note.map(|number| text_content(format!("note {number}")));
    session.cx().interrupt(session.cx().agent_id(), note)
}

/// Do `act`, the `number`th of its agent, which leaves every tool use answered.
async fn run(session: &mut Session, act: Act, number: usize) -> Result<()> {
    match act {
        Act::PushUser => session.push(Message::user(format!("user {number}"))).await?,
        Act::PushAssistant => session.push(Message::assistant(format!("own {number}"))).await?,
        Act::PushCustomBlock => {
            let block = Block::custom(&Cite { number })?;
            session.push(Message::new(Role::User, vec![block])).await?;
        }
        Act::Call => {
            let request = session.build_request().await?;
            session.call(request).await?;
        }
        Act::Step => {
            let request = calling(session, number).await?;
            session.step(request, ONE).await?;
        }
        Act::AnswerByHand => {
            let request = calling(session, number).await?;
            session.call(request).await?;
            for ToolUse { id, .. } in session.unanswered_tool_uses() {
                let result = ToolResult {
                    id,
                    content: text_content("by hand"),
                    is_error: false,
                    error_kind: None,
                };
                session.push(Message::tool_results(vec![result])).await?;
            }
        }
        Act::Sample => {
            let request = session.build_request().await?;
            session.sample(request).await?;
        }
        Act::AppendNew => {
            let message = Arc::new(Message::assistant(format!("elsewhere {number}")));
            let made = Outcome::new(message, StopReason::MaxTokens, tokens(1_000));
            session.append_reply(made).await?;
        }
        Act::AppendSample => {
            let request = session.build_request().await?;
            let sampled = session.sample(request).await?;
            session.append_reply(sampled).await?;
        }
        Act::AppendLastReply => {
            let last = session.last_reply().map(|reply| reply.outcome.clone());
            if let Some(last) = last.filter(|last| last.tool_uses().is_empty()) {
                session.append_reply(last).await?;
            }
        }
        Act::SampleWithOpenCalls => {
            // The id is that of another call in every run of this.
            let call = ToolUse { id: "same".into(), name: "ok".into(), input: json!({}) };
            let message = Arc::new(Message::new(Role::Assistant, vec![call.into()]));
            let made = Outcome::new(message, StopReason::ToolUse, tokens(10));
            session.append_reply(made).await?;
            let messages = vec![Arc::new(Message::user("aside"))];
            let aside = ModelRequest { messages, tools: Vec::new(), params: ModelParams::new() };
            session.sample(aside).await?;
            session.dispatch(ONE).await?;
        }
        Act::KeepTheLastMessage => {
            let history = session.history();
            let last = history.last().filter(|m| !matches!(m.role, Role::Tool | Role::System));
            if let Some(last) = last.cloned() {
                session.checkpoint_context(vec![history[0].clone(), last]).await?;
            }
        }
        Act::Summarize => {
            let history = session.history();
            let mut summary = vec![history[0].clone(), Arc::new(Message::user("summary"))];
            if history.last().is_some_and(|last| last.role == Role::Assistant) {
                summary.push(Arc::new(Message::assistant(format!("rewritten {number}"))));
            }
            session.checkpoint_context(summary).await?;
        }
        Act::Record => session.cx().clone().record(&Mark(number)).await?,
        Act::Interrupt | Act::InterruptWithNote => {
            interrupt(session, matches!(act, Act::InterruptWithNote).then_some(number))?;
            assert!(matches!(session.build_request().await, Err(Error::Interrupted)));
        }
        Act::InterruptOpenCalls => {
            let request = calling(session, number).await?;
            session.call(request).await?;
            interrupt(session, Some(number))?;
            assert!(matches!(session.dispatch(ONE).await, Err(Error::Interrupted)));
        }
    }
    Ok(())
}

/// What a policy reads of its agent.
#[derive(Clone, Debug, PartialEq)]
struct State {
    history: Value,
    turn: u32,
    last_reply: Option<Value>,
    /// How many results the history holds of the last reply's calls.
    results: usize,
    interrupted: bool,
    marks: usize,
}

async fn state(session: &Session) -> State {
    let last_reply = session.last_reply().map(|reply| &reply.outcome);
    let records: Vec<Record> = session.records().try_collect().await.unwrap();
    State {
        history: serde_json::to_value(session.history()).unwrap(),
        turn: session.cx().turn(),
        last_reply: last_reply.map(|last| json!([last.message, last.stop, last.usage])),
        results: last_reply.map_or(0, |last| session.tool_results(last).len()),
        interrupted: session.is_interrupted(),
        marks: records.iter().filter_map(Record::custom::<Mark>).filter(|m| m.is_ok()).count(),
    }
}

/// What a run began with and left.
struct Ran {
    before: State,
    restored: usize,
    after: State,
    usage: AgentUsage,
}

/// Run `acts` with a new agent, or in another run of `id`.
async fn run_agent(
    harness: &Harness,
    id: Option<AgentId>,
    acts: &[(usize, Act)],
) -> (AgentId, Ran) {
    let ran = Arc::new(Mutex::new(None));
    let (tell, acts) = (ran.clone(), acts.to_vec());
    let policy = policy(move |session| {
        let (tell, acts) = (tell.clone(), acts.clone());
        async move {
            let (before, restored) = (state(session).await, session.restored_len());
            for (number, act) in acts {
                run(session, act, number).await?;
            }
            *tell.lock().unwrap() = Some((before, restored, state(session).await));
            Ok(Arc::new(Message::assistant("done")))
        }
        .boxed()
    });
    let agent = Agent::new(Arc::new(Model), policy).tool(ok_tool()).instructions("be brief");
    let handle = match id {
        None => harness.spawn(agent).prompt("go").execute().await.unwrap(),
        Some(id) => harness.resume(id, agent).execute().await.unwrap(),
    };
    handle.join().await.unwrap();
    let (before, restored, after) = ran.lock().unwrap().take().unwrap();
    assert_eq!(serde_json::to_value(&handle.snapshot().history).unwrap(), after.history);
    (handle.id(), Ran { before, restored, after, usage: handle.usage() })
}

async fn load(journal: &MemoryJournal, agent: AgentId) -> Vec<Record> {
    journal.load(agent).try_collect().await.unwrap()
}

/// A journal of `records`, without those a checkpoint supersedes if `removed`, and with an event of
/// a later build after each append if `unknown`.
async fn copied(records: &[Record], removed: bool, unknown: bool) -> Arc<MemoryJournal> {
    let journal = Arc::new(MemoryJournal::new());
    let is_checkpoint = |r: &Record| matches!(&*r.event, Event::ContextCheckpoint(_));
    let newest = records.iter().rposition(is_checkpoint).filter(|_| removed).unwrap_or(0);
    for (at, record) in records.iter().enumerate() {
        let event = match &*record.event {
            Event::MessageAppended(_)
            | Event::AgentInterrupted(_)
            | Event::ContextCheckpoint(_)
                if at < newest =>
            {
                continue;
            }
            // It names a record of the journal it is copied from.
            Event::AgentSpawned(spawned) => Arc::new(Event::from(AgentSpawned {
                agent: spawned.agent,
                lineage: spawned.lineage.clone(),
                policy: spawned.policy.clone(),
                name: spawned.name.clone(),
                resumed: spawned.resumed,
                after: None,
                tool_use: spawned.tool_use.clone(),
                lifetime: spawned.lifetime,
            })),
            _ => record.event.clone(),
        };
        journal.append(&[event]).await.unwrap();
        let next = records.get(at + 1).map(|next| &*next.event);
        if unknown && !matches!(next, Some(Event::ModelCallCompleted(_))) {
            let later = json!({"event": "later", "agent": record.event.agent(), "at": at});
            let later = Event::from_json(&later.to_string()).unwrap();
            journal.append(&[Arc::new(later)]).await.unwrap();
        }
    }
    journal
}

async fn run_case(acts: Vec<(usize, Act)>) {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let (agent, whole) = run_agent(&harness, None, &acts).await;
    let records = load(&journal, agent).await;
    assert_eq!(whole.restored, 0);
    assert_eq!(harness_core::usage(records.clone()), whole.usage);

    for (removed, unknown) in [(false, false), (true, false), (false, true), (true, true)] {
        let journal = copied(&records, removed, unknown).await;
        let harness = Harness::builder(journal.clone()).build();
        let (_, resumed) = run_agent(&harness, Some(agent), &[]).await;
        assert_eq!(resumed.before, whole.after, "removed: {removed}, unknown: {unknown}");
        assert_eq!(resumed.restored, whole.after.history.as_array().unwrap().len());
        assert_eq!(resumed.usage, AgentUsage::default(), "it counts what this run used");
        if !removed {
            assert_eq!(harness_core::usage(load(&journal, agent).await), whole.usage);
        }
    }

    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let (agent, mut last) = run_agent(&harness, None, &[]).await;
    let mut model_calls = 0;
    for act in acts {
        last = run_agent(&harness, Some(agent), &[act]).await.1;
        model_calls += last.usage.model_calls;
    }
    assert_eq!(last.after, whole.after, "in one run each");
    assert_eq!(harness_core::usage(load(&journal, agent).await), whole.usage);
    assert_eq!(model_calls, whole.usage.model_calls);
    check_settled(&harness, &journal).await;
}

#[hegel::test(test_cases = 300)]
fn an_agents_state_is_the_same_however_its_work_is_divided_into_runs(tc: TestCase) {
    let below = |end: usize| tc.draw(gs::integers::<usize>().min_value(0).max_value(end - 1));
    let acts = (0..1 + below(8)).map(|number| (number, ACTS[below(ACTS.len())])).collect();
    tc.note(&format!("{acts:?}"));
    let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
    rt.block_on(run_case(acts));
}
