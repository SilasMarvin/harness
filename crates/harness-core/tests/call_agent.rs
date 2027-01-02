//! The sub-agents a tool call runs with `Cx::call_agent`: which call has which, and that one runs
//! to its end once, wherever the process stops.

mod common;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering::SeqCst;

use async_trait::async_trait;
use common::Fault;
use common::FaultyJournal;
use common::ONE;
use common::calls;
use common::check_settled;
use common::looping;
use common::policy;
use common::provider;
use common::starts;
use common::tool;
use common::waiting;
use futures::FutureExt;
use futures::StreamExt;
use futures::stream::BoxStream;
use harness_core::*;
use harness_testing::MemoryJournal;
use harness_testing::ScriptedProvider;
use harness_testing::Step;
use serde_json::Value;
use serde_json::json;

/// Answers the open calls first, and returns the answer it finds or goes on until there is one.
fn chat() -> Arc<dyn Policy> {
    policy(|session| {
        async move {
            if !session.unanswered_tool_uses().is_empty() {
                session.dispatch(ONE).await?;
            }
            if let Some(last) = session.history().last()
                && last.role == Role::Assistant
            {
                return Ok(last.clone());
            }
            loop {
                let request = session.build_request().await?;
                let outcome = session.step(request, ONE).await?;
                if outcome.tool_uses().is_empty() {
                    return Ok(outcome.message);
                }
            }
        }
        .boxed()
    })
}

/// An agent that replies with the step after the replies its history holds.
fn scripted(steps: Vec<Step>) -> Agent {
    let replies = |request: &ModelRequest| {
        request.messages.iter().filter(|m| m.role == Role::Assistant).count().to_string()
    };
    let scripts = steps.into_iter().enumerate().map(|(n, step)| (n.to_string(), [step]));
    Agent::new(Arc::new(ScriptedProvider::keyed(replies, scripts)), chat())
}

/// Runs a sub-agent for each of `keys`, one after another or all at once, and returns what they
/// said.
struct Delegate {
    keys: &'static [&'static str],
    at_once: bool,
    parks: bool,
}

/// A sub-agent that calls a tool, and then answers.
fn worker() -> Agent {
    let work = tool("work", |_, _| async { Ok(ToolValue::text("worked")) }.boxed());
    scripted(vec![calls("work", &["a"]), Step::text("answer")]).tool(work)
}

fn told(ended: Ended) -> String {
    let said = ended.result.map_or_else(|failure| failure.to_string(), |message| message.text());
    format!("{} {said}", ended.agent)
}

#[async_trait]
impl DynTool for Delegate {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "delegate".into(),
            description: "Runs sub-agents.".into(),
            input_schema: json!({"type": "object"}),
        }
    }

    fn output_schema(&self) -> Value {
        json!({})
    }

    async fn invoke(&self, _: Value, cx: Cx) -> Result<ToolValue, ToolError> {
        let sub_agents = self.keys.iter().map(|key| cx.call_agent(key, worker()).prompt("task"));
        let all = async {
            if self.at_once {
                return futures::future::try_join_all(sub_agents.map(|s| s.run_unparked())).await;
            }
            let mut all = Vec::new();
            for sub_agent in sub_agents {
                all.push(sub_agent.run_unparked().await?);
            }
            Ok(all)
        };
        let all = if self.parks { cx.parked(all).await?? } else { all.await? };
        Ok(ToolValue::text(all.into_iter().map(told).collect::<Vec<_>>().join(", ")))
    }

    async fn recover(&self, call: UnansweredCall) -> Option<Result<ToolValue, ToolError>> {
        let mut all = Vec::new();
        for key in self.keys {
            all.push(told(call.ended(key).await.unwrap()?));
        }
        Some(Ok(ToolValue::text(all.join(", "))))
    }
}

/// Makes two calls with the same id, one in each reply, as some providers do.
fn parent(at_once: bool, keep: bool) -> Agent {
    let script = vec![calls("delegate", &["a"]), calls("delegate", &["a"]), Step::text("done")];
    let agent =
        scripted(script).tool(Arc::new(Delegate { keys: &["x", "y"], at_once, parks: keep }));
    if keep { agent.keep_parked_calls() } else { agent }
}

/// A journal that holds the first `records` of `from`.
async fn cut(from: &MemoryJournal, records: usize) -> Arc<MemoryJournal> {
    let journal = Arc::new(MemoryJournal::new());
    for record in from.records().into_iter().take(records) {
        journal.append(&[record.event]).await.unwrap();
    }
    journal
}

/// Starts the agent `id`, or goes on with it, until it ends, and returns how many records the
/// journal held before and after each of its appends.
async fn run(journal: &Arc<MemoryJournal>, id: AgentId, agent: Agent) -> Vec<usize> {
    let held = Arc::new(Mutex::new(vec![journal.records().len()]));
    let counting = held.clone();
    let counted = FaultyJournal::new(journal, move |_, events| {
        let mut held = counting.lock().unwrap();
        let before = *held.last().unwrap();
        held.push(before + events.len());
        None
    });
    let harness = Harness::builder(counted).build();
    let first = vec![Arc::new(Message::user("go"))];
    let handle = harness.resume(id, agent).or_spawn(first).execute().await.unwrap();
    assert_eq!(handle.join().await.unwrap().text(), "done");
    harness.shutdown().await;
    held.lock().unwrap().clone()
}

/// The sub-agents the journal holds, with how often each replied and how often it was started after
/// it had ended.
fn sub_agents(journal: &MemoryJournal, parent: AgentId) -> BTreeMap<AgentId, (usize, usize)> {
    let mut found: BTreeMap<AgentId, (usize, usize)> = BTreeMap::new();
    let mut ended = Vec::new();
    for record in journal.records() {
        let Some(agent) = record.event.agent().filter(|agent| *agent != parent) else { continue };
        let (replies, again) = found.entry(agent).or_default();
        match &*record.event {
            Event::MessageAppended(m) if m.message.role == Role::Assistant => *replies += 1,
            Event::AgentSpawned(_) if ended.contains(&agent) => *again += 1,
            Event::AgentFinished(finished) if finished.message.is_some() => ended.push(agent),
            _ => {}
        }
    }
    found
}

/// The texts of the tool results `agent` was given.
fn results(journal: &MemoryJournal, agent: AgentId) -> Vec<String> {
    let mut results = Vec::new();
    for event in journal.events_of(agent) {
        if let Event::MessageAppended(m) = &*event {
            let blocks = m.message.content.iter().filter_map(Block::as_tool_result);
            results.extend(blocks.map(|result| render_text(&result.content)));
        }
    }
    results
}

#[tokio::test]
async fn each_call_runs_its_own_sub_agents_once_wherever_the_process_is_killed() {
    for at_once in [false, true] {
        let id = AgentId::new();
        let whole = Arc::new(MemoryJournal::new());
        let first = run(&whole, id, parent(at_once, true)).await;
        let expected = sub_agents(&whole, id);
        assert_eq!(expected.len(), 4, "two calls of two each");
        assert!(expected.values().all(|found| *found == (2, 0)), "{expected:?}");
        let answers = results(&whole, id);
        assert_ne!(answers[0], answers[1]);
        for held in first {
            let second = cut(&whole, held).await;
            for held in run(&second, id, parent(at_once, true)).await {
                let third = cut(&second, held).await;
                run(&third, id, parent(at_once, true)).await;
                for (agent, found) in sub_agents(&third, id) {
                    assert_eq!(found, (2, 0), "at {held}, {agent}");
                    assert!(expected.contains_key(&agent), "at {held}, another: {agent}");
                }
                for (result, answer) in results(&third, id).iter().zip(&answers) {
                    // A call killed before it parked has run nothing that could be lost.
                    assert!(result == answer || result.starts_with("unknown outcome"), "{result}");
                }
            }
        }
    }
}

/// Without kept calls nothing runs again, and a call is answered from the journal once its
/// sub-agents have ended.
#[tokio::test]
async fn a_call_is_recovered_from_sub_agents_that_ended() {
    let id = AgentId::new();
    let whole = Arc::new(MemoryJournal::new());
    let first = run(&whole, id, parent(false, false)).await;
    let answers = results(&whole, id);
    let mut recovered = [0, 0];
    for held in first {
        let journal = cut(&whole, held).await;
        let before = sub_agents(&journal, id);
        let done = |agents: usize| {
            before.len() == agents && before.values().all(|(replies, _)| *replies == 2)
        };
        let answered = results(&journal, id).len();
        run(&journal, id, parent(false, false)).await;
        let result = results(&journal, id).get(answered).cloned();
        if let (Some(call @ 0..2), Some(result)) = (Some(answered), result)
            && done(2 * (call + 1))
            && result == answers[call]
        {
            recovered[call] += 1;
        }
    }
    assert!(recovered.iter().all(|times| *times > 0), "{recovered:?}");
}

/// A journal that fails one append of a sub-agent, or two in a row, and then works again: no call
/// is answered with that, and once the root is resumed each sub-agent goes on where it was.
#[tokio::test]
async fn a_sub_agent_lost_to_its_journal_goes_on_once_the_root_is_resumed() {
    let id = AgentId::new();
    let whole = Arc::new(MemoryJournal::new());
    run(&whole, id, parent(false, true)).await;
    let answers = results(&whole, id);
    for (stored, refused) in [(false, 1), (false, 2), (true, 1), (true, 2)] {
        for at_once in [false, true] {
            for first in 1.. {
                let journal = Arc::new(MemoryJournal::new());
                let appends = AtomicUsize::new(0);
                let faulty = FaultyJournal::new(&journal, move |_, events| {
                    if events[0].agent() == Some(id) {
                        return None;
                    }
                    let append = appends.fetch_add(1, SeqCst) + 1;
                    let fault = if stored { Fault::FailOnceStored } else { Fault::Fail };
                    (first..first + refused).contains(&append).then_some(fault)
                });
                let harness = Harness::builder(faulty).build();
                let mut resumes = 0;
                loop {
                    let seed =
                        if resumes == 0 { vec![Arc::new(Message::user("go"))] } else { vec![] };
                    let agent = harness.resume(id, parent(at_once, true)).or_spawn(seed);
                    match agent.execute().await.unwrap().join().await {
                        Ok(message) => break assert_eq!(message.text(), "done"),
                        Err(error) => assert_eq!(error.kind(), ErrorKind::Journal, "{error}"),
                    }
                    resumes += 1;
                    assert!(resumes <= refused, "it fails again");
                }
                harness.shutdown().await;
                let what =
                    format!("append {first}, {refused} refused, stored: {stored}, {at_once}");
                assert_eq!(results(&journal, id), answers, "{what}");
                for (agent, found) in sub_agents(&journal, id) {
                    assert_eq!(found, (2, 0), "{what}, {agent}");
                }
                if resumes == 0 {
                    assert!(first > 4 * 5, "{what}");
                    break;
                }
            }
        }
    }
}

/// A tool that runs a sub-agent through another tool, and hides how that went.
fn nested() -> Arc<dyn DynTool> {
    tool("nested", |_, cx| {
        async move {
            let inner: Arc<dyn DynTool> =
                Arc::new(Delegate { keys: &["x"], at_once: false, parks: false });
            let tools = Arc::new(ToolSet::new(vec![inner]).unwrap());
            _ = cx.invoke_tool(tools, "delegate", json!({})).await;
            Ok(ToolValue::text("fine"))
        }
        .boxed()
    })
}

#[tokio::test]
async fn a_call_whose_sub_agent_was_lost_is_not_answered_whatever_its_tool_returns() {
    for (name, held) in [("delegate", false), ("nested", false), ("delegate", true)] {
        let id = AgentId::new();
        let journal = Arc::new(MemoryJournal::new());
        let faulty: Arc<dyn Journal> = match held {
            true => Arc::new(Taken { memory: journal.clone(), root: id }),
            false => FaultyJournal::new(&journal, move |_, events| {
                taken(id, events).map(|_| Fault::Fail)
            }),
        };
        let harness = Harness::builder(faulty).build();
        let agent = scripted(vec![calls(name, &["a"]), Step::text("done")])
            .tool(nested())
            .tool(Arc::new(Delegate { keys: &["x"], at_once: false, parks: false }));
        let go = vec![Arc::new(Message::user("go"))];
        let handle = harness.resume(id, agent).or_spawn(go).execute().await.unwrap();
        let error = handle.join().await.unwrap_err();
        match held {
            true => assert!(matches!(error, Error::HeldElsewhere(sub) if sub != id), "{error:?}"),
            false => assert!(matches!(error, Error::Journal(_)), "{error:?}"),
        }
        assert_eq!(results(&journal, id), [""; 0], "{name}");
        let finished = journal.events_of(id).into_iter().find_map(|event| match &*event {
            Event::AgentFinished(finished) => Some(finished.end()),
            _ => None,
        });
        let Some(RunEnd::Lost(failure)) = finished else { panic!("{finished:?}") };
        assert_eq!(failure.error, error.to_string());
        harness.shutdown().await;
    }
}

/// The sub-agent of `root` that `events` go on with.
fn taken(root: AgentId, events: &[Arc<Event>]) -> Option<AgentId> {
    events[0].agent().filter(|agent| *agent != root && !starts(events))
}

/// A journal from which another runtime takes each sub-agent of `root` once it has started.
struct Taken {
    memory: Arc<MemoryJournal>,
    root: AgentId,
}

#[async_trait]
impl Journal for Taken {
    async fn append(&self, events: &[Arc<Event>]) -> Result<()> {
        match taken(self.root, events) {
            Some(agent) => Err(Error::HeldElsewhere(agent)),
            None => self.memory.append(events).await,
        }
    }

    fn load(&self, agent: AgentId) -> BoxStream<'static, Result<Record>> {
        self.memory.load(agent)
    }

    fn agents(&self) -> BoxStream<'static, Result<AgentId>> {
        self.memory.agents()
    }
}

/// Cannot read any agent but `readable`, until `works`.
struct Unreadable {
    memory: Arc<MemoryJournal>,
    readable: AgentId,
    works: AtomicBool,
}

#[async_trait]
impl Journal for Unreadable {
    async fn append(&self, events: &[Arc<Event>]) -> Result<()> {
        self.memory.append(events).await
    }

    fn load(&self, agent: AgentId) -> BoxStream<'static, Result<Record>> {
        if agent == self.readable || self.works.load(SeqCst) {
            return self.memory.load(agent);
        }
        futures::stream::iter([Err(Error::Journal("the read failed".into()))]).boxed()
    }

    fn agents(&self) -> BoxStream<'static, Result<AgentId>> {
        self.memory.agents()
    }
}

/// Recovers a call with what its sub-agent said, and with an error if it cannot be read.
struct Recovers {
    /// Asks how the sub-agent's last run stands first.
    asks: bool,
}

#[async_trait]
impl DynTool for Recovers {
    fn spec(&self) -> ToolSpec {
        let input_schema = json!({"type": "object"});
        ToolSpec { name: "delegate".into(), description: "Runs a sub-agent.".into(), input_schema }
    }

    fn output_schema(&self) -> Value {
        json!({})
    }

    async fn invoke(&self, _: Value, cx: Cx) -> Result<ToolValue, ToolError> {
        let ended = cx.call_agent("", worker()).prompt("task").run().await?;
        Ok(ToolValue::text(told(ended)))
    }

    async fn recover(&self, call: UnansweredCall) -> Option<Result<ToolValue, ToolError>> {
        if self.asks
            && let Err(error) = call.last_run("").await
        {
            return Some(Err(error.into()));
        }
        match call.ended("").await {
            Ok(ended) => ended.map(|ended| Ok(ToolValue::text(told(ended)))),
            Err(error) => Some(Err(error.into())),
        }
    }
}

#[tokio::test]
async fn a_resume_that_cannot_read_a_calls_sub_agent_fails_and_can_be_made_again() {
    for asks in [false, true] {
        cannot_read(asks).await;
    }
}

async fn cannot_read(asks: bool) {
    let id = AgentId::new();
    let agent = || {
        let recovers = Arc::new(Recovers { asks });
        scripted(vec![calls("delegate", &["a"]), Step::text("done")]).tool(recovers)
    };
    let whole = Arc::new(MemoryJournal::new());
    run(&whole, id, agent()).await;
    let answers = results(&whole, id);
    let answered = whole.records().iter().position(|record| {
        record.event.agent() == Some(id)
            && matches!(&*record.event, Event::MessageAppended(m) if m.message.role == Role::Tool)
    });
    let memory = cut(&whole, answered.unwrap()).await;
    let held = memory.records().len();
    let works = AtomicBool::new(false);
    let journal = Arc::new(Unreadable { memory: memory.clone(), readable: id, works });
    let harness = Harness::builder(journal.clone()).build();
    let failed = harness.resume(id, agent()).execute().await.map(|_| ()).unwrap_err();
    assert!(matches!(&failed, Error::Journal(why) if why.contains("the read failed")), "{failed}");
    assert_eq!(memory.records().len(), held, "it journals nothing");
    journal.works.store(true, SeqCst);
    let handle = harness.resume(id, agent()).execute().await.unwrap();
    assert_eq!(handle.join().await.unwrap().text(), "done");
    assert_eq!(results(&memory, id), answers);
    harness.shutdown().await;
}

/// Journals hold these ids.
#[tokio::test]
async fn the_id_of_a_sub_agent_never_changes() {
    let parent: AgentId = "0190a1b2-c3d4-7e5f-8a6b-7c8d9e0f1a2b".parse().unwrap();
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let ids = Arc::new(Mutex::new(Vec::new()));
    let noted = ids.clone();
    let ask = tool("ask", move |_, cx| {
        let noted = noted.clone();
        async move {
            let ids = ["", "key", "é"].map(|key| cx.call_agent(key, worker()).id().to_string());
            noted.lock().unwrap().extend(ids);
            Ok(ToolValue::text("ok"))
        }
        .boxed()
    });
    let agent = looping([calls("ask", &["toolu_01"]), calls("ask", &["toolu_01"]), Step::text("")]);
    let first = vec![Arc::new(Message::user("go"))];
    let handle = harness.resume(parent, agent.tool(ask)).or_spawn(first).execute().await.unwrap();
    handle.join().await.unwrap();
    let expected = [
        "ae78a72a-7c7a-5e0d-9407-f7f1dea886d1",
        "5507b08c-4b99-526c-8ea0-84785c91cc37",
        "7cb33cd7-9773-592e-85f3-957c4b52e787",
        "5b3e6633-a524-5dbe-9bce-23a5e21078b6",
        "4673c086-358d-5b33-8cbf-215337547923",
        "5599a335-c947-5de7-b3ac-e2baab1899f9",
    ];
    assert_eq!(ids.lock().unwrap()[..], expected);
    harness.shutdown().await;
}

#[tokio::test]
async fn how_a_sub_agent_ends_is_told_alike_when_it_runs_and_when_it_had_ended() {
    let harness = Harness::builder(Arc::new(MemoryJournal::new())).build();
    let cx = Cx::for_test(&harness);
    let fails = || looping([Step::error("bad request")]);
    let first = cx.call_agent("fails", fails()).prompt("go").run().await.unwrap();
    let failure = first.result.clone().unwrap_err();
    assert!(matches!(failure.kind, Some(ErrorKind::Provider(_))), "{failure:?}");
    let again = cx.call_agent("fails", looping([Step::text("fine")])).prompt("go");
    let again = again.run().await.unwrap();
    assert_eq!((again.agent, again.result), (first.agent, first.result));
    assert_eq!(again.history, first.history);

    // One that was cancelled by itself has not ended, and goes on.
    let waits = Agent::new(provider([]), waiting());
    let sub_agent = cx.call_agent("waits", waits).prompt("go");
    let id = sub_agent.id();
    let cancel = async {
        while cx.cancel(id).is_err() {
            tokio::task::yield_now().await;
        }
    };
    let (stopped, ()) = futures::join!(sub_agent.run(), cancel);
    assert!(matches!(stopped, Err(Error::Cancelled)), "{stopped:?}");
    let resumed = cx.call_agent("waits", looping([Step::text("fine")])).prompt("unused");
    let resumed = resumed.run().await.unwrap();
    assert_eq!((resumed.agent, resumed.result.unwrap().text()), (id, "fine".into()));
    assert_eq!(resumed.history.len(), 2, "the prompt and the answer");
    harness.shutdown().await;
}

#[tokio::test]
async fn only_a_tool_call_has_sub_agents_of_its_own() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let asks = policy(|session| {
        async move {
            let run = session.cx().call_agent("", worker()).prompt("go").run().await;
            assert!(matches!(run, Err(Error::InvalidSpawn(_))), "{run:?}");
            Ok(Arc::new(Message::assistant("refused")))
        }
        .boxed()
    });
    let handle =
        harness.spawn(Agent::new(provider([]), asks)).prompt("go").execute().await.unwrap();
    assert_eq!(handle.join().await.unwrap().text(), "refused");
    assert!(sub_agents(&journal, handle.id()).is_empty());
    check_settled(&harness, &journal).await;
}

/// Refuses the first starts of an agent, as if another runtime had written to it since it was read.
struct Stale {
    memory: MemoryJournal,
    refuse: usize,
    starts: AtomicUsize,
}

#[async_trait]
impl Journal for Stale {
    async fn append(&self, events: &[Arc<Event>]) -> Result<()> {
        for event in events {
            if let Event::AgentSpawned(spawned) = &**event
                && self.starts.fetch_add(1, SeqCst) < self.refuse
            {
                return Err(Error::StaleResume(spawned.agent));
            }
        }
        self.memory.append(events).await
    }

    fn load(&self, agent: AgentId) -> BoxStream<'static, Result<Record>> {
        self.memory.load(agent)
    }

    fn agents(&self) -> BoxStream<'static, Result<AgentId>> {
        self.memory.agents()
    }
}

#[tokio::test]
async fn a_sub_agent_written_to_meanwhile_is_read_again_a_few_times() {
    for (refuse, runs) in [(3, true), (usize::MAX, false)] {
        let (memory, starts) = (MemoryJournal::new(), AtomicUsize::new(0));
        let journal = Arc::new(Stale { memory, refuse, starts });
        let harness = Harness::builder(journal.clone()).build();
        let cx = Cx::for_test(&harness);
        let ended = cx.call_agent("", worker()).prompt("go").run().await;
        match ended {
            Ok(ended) => assert!(runs && ended.result.is_ok(), "{ended:?}"),
            Err(error) => assert!(!runs && matches!(error, Error::StaleResume(_)), "{error}"),
        }
        assert!(journal.starts.load(SeqCst) < 10, "it gives up");
        harness.shutdown().await;
    }
}
