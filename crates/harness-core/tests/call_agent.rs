//! The sub-agents a tool call runs with `Cx::call_agent`: which call has which, and that one runs
//! to its end once, wherever the process stops.

mod common;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering::SeqCst;

use async_trait::async_trait;
use common::FaultyJournal;
use common::ONE;
use common::calls;
use common::check_settled;
use common::looping;
use common::policy;
use common::provider;
use common::tool;
use common::waiting;
use futures::FutureExt;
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
