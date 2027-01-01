//! Sub-agents resumed through a `Cx`: whose they are, and what a tool call that a resumed agent
//! runs again makes of the one it started before.

mod common;

use std::future::pending;
use std::sync::Arc;
use std::sync::Mutex;

use async_trait::async_trait;
use common::Fault;
use common::FaultyJournal;
use common::Gate;
use common::ONE;
use common::brief;
use common::calls;
use common::check_settled;
use common::looping;
use common::policy;
use common::provider;
use common::tool;
use common::waiting;
use common::yields;
use futures::FutureExt;
use futures::StreamExt;
use futures::TryStreamExt;
use futures::stream::BoxStream;
use harness_core::*;
use harness_testing::MemoryJournal;
use harness_testing::ScriptedProvider;
use harness_testing::Step;
use serde_json::Value;
use serde_json::json;

fn chosen() -> AgentId {
    AgentId::from(uuid::Uuid::new_v4())
}

fn user(text: &str) -> Vec<Arc<Message>> {
    vec![Arc::new(Message::user(text))]
}

/// Answers the open calls first, and returns the answer it finds.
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

/// An agent whose model calls `name` with the id `call`, and answers `text` once it has a result.
fn caller(call: &str, name: &str, text: &str) -> Agent {
    let scripts = [("User", [calls(name, &[call])]), ("Tool", [Step::text(text)])];
    let last = |request: &ModelRequest| format!("{:?}", request.messages.last().unwrap().role);
    Agent::new(Arc::new(ScriptedProvider::keyed(last, scripts)), chat()).keep_parked_calls()
}

/// Goes on with the sub-agent `id`, or starts it, and returns its answer.
struct Delegate {
    id: AgentId,
    agent: Agent,
}

#[async_trait]
impl DynTool for Delegate {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "delegate".into(),
            description: "Runs a sub-agent.".into(),
            input_schema: json!({"type": "object"}),
        }
    }

    fn output_schema(&self) -> Value {
        json!({})
    }

    async fn invoke(&self, _: Value, cx: Cx) -> Result<ToolValue, ToolError> {
        let run = async {
            let resume = cx.resume(self.id, self.agent.clone(), Lifetime::Call);
            resume.or_spawn(user("the task")).execute().await?.join().await
        };
        let answer = cx.parked(run).await??;
        Ok(ToolValue::text(answer.text()))
    }

    async fn recover(&self, call: UnansweredCall) -> Option<Result<ToolValue, ToolError>> {
        let records: Vec<_> = call.journal().load(self.id).try_collect().await.ok()?;
        records.iter().rev().find_map(|record| match &*record.event {
            Event::AgentFinished(finished) => {
                finished.message.as_ref().map(|answer| Ok(ToolValue::text(answer.text())))
            }
            _ => None,
        })
    }
}

/// An agent whose call `a` runs `child` as the sub-agent `id`.
fn parent(id: AgentId, child: Agent) -> Agent {
    caller("a", "delegate", "done").tool(Arc::new(Delegate { id, agent: child }))
}

/// A tool named `work` that never ends.
fn endless() -> Arc<dyn DynTool> {
    tool("work", |_, _| pending().boxed())
}

fn quick() -> Arc<dyn DynTool> {
    tool("work", |_, _| async { Ok(ToolValue::text("worked")) }.boxed())
}

fn starts(journal: &MemoryJournal, agent: AgentId) -> Vec<event::AgentSpawned> {
    let events = journal.events_of(agent);
    let starts = events.iter().filter_map(|event| match &**event {
        Event::AgentSpawned(spawned) => Some(spawned.clone()),
        _ => None,
    });
    starts.collect()
}

fn of(journal: &MemoryJournal, agent: AgentId) -> Vec<String> {
    brief(&journal.events_of(agent))
}

/// Wait until the last event of `agent` is `event`.
async fn until(journal: &MemoryJournal, agent: AgentId, event: &str) {
    let last = || of(journal, agent).pop().unwrap_or_default();
    for _ in 0..10_000 {
        if last().starts_with(event) {
            return;
        }
        tokio::task::yield_now().await;
    }
    panic!("the last event is {}, and not {event}", last());
}

/// A journal a shutdown left, with the ids of the agent and its sub-agent, which was at work.
async fn shut_down() -> (Arc<MemoryJournal>, AgentId, AgentId) {
    let journal = Arc::new(MemoryJournal::new());
    let (id, child) = (chosen(), chosen());
    let harness = Harness::builder(journal.clone()).build();
    let agent = parent(child, caller("w", "work", "the answer").tool(endless()));
    let handle = harness.resume(id, agent).or_spawn(user("go")).execute().await.unwrap();
    until(&journal, child, "model_call_completed").await;
    harness.shutdown().await;
    assert!(matches!(handle.join().await, Err(Error::ShutDown)));
    (journal, id, child)
}

#[tokio::test]
async fn a_call_goes_on_with_its_sub_agent_after_a_shutdown() {
    let (journal, id, child) = shut_down().await;
    assert_eq!(of(&journal, child).last().unwrap(), "finished ShutDown");
    assert_eq!(of(&journal, id)[4..], ["tool_call_parked", "finished ShutDown"]);

    let harness = Harness::builder(journal.clone()).build();
    let agent = parent(child, caller("w", "work", "the answer").tool(quick()));
    let handle = harness.resume(id, agent).execute().await.unwrap();
    assert_eq!(handle.join().await.unwrap().text(), "done");
    assert!(of(&journal, id).contains(&r#"tool a="the answer""#.to_string()));
    let usage = (handle.usage().model_calls, handle.usage_with_descendants().model_calls);
    assert_eq!(usage, (1, 2), "the sub-agent counts toward its parent");

    let [spawned, resumed] = &starts(&journal, child)[..] else { panic!("it runs twice") };
    assert!(!spawned.resumed && resumed.resumed);
    for start in [spawned, resumed] {
        assert_eq!(start.lineage.ancestors(), [id]);
        assert_eq!(start.lifetime, Some(Lifetime::Call));
        assert_eq!(start.tool_use.as_deref(), Some("a"));
    }
    check_settled(&harness, &journal).await;
}

#[tokio::test]
async fn what_stops_the_call_after_a_restart_stops_its_sub_agent() {
    for interrupt in [false, true] {
        let (journal, id, child) = shut_down().await;
        let harness = Harness::builder(journal.clone()).build();
        let waits = Agent::new(provider([]), waiting());
        let handle = harness.resume(id, parent(child, waits)).execute().await.unwrap();
        until(&journal, child, "resumed").await;
        let stopped = if interrupt {
            handle.interrupt(None).unwrap();
            handle.join().await
        } else {
            handle.cancel();
            handle.join().await
        };
        let error = stopped.unwrap_err();
        assert_eq!(matches!(error, Error::Interrupted), interrupt, "{error}");
        assert_eq!(of(&journal, child).last().unwrap(), "finished Cancelled");
        let result = journal.events_of(id).iter().rev().find_map(|event| match &**event {
            Event::MessageAppended(m) => {
                m.message.content.iter().find_map(|b| b.as_tool_result()).cloned()
            }
            _ => None,
        });
        assert_eq!(result.unwrap().error_kind, Some(ToolErrorKind::Cancelled));
        check_settled(&harness, &journal).await;
    }
}

/// A journal that holds the first `records` of `from`.
async fn cut(from: &MemoryJournal, records: usize) -> Arc<MemoryJournal> {
    let journal = Arc::new(MemoryJournal::new());
    for record in from.records().into_iter().take(records) {
        journal.append(&[record.event]).await.unwrap();
    }
    journal
}

/// Starts the agent `id`, or goes on with it, on `journal` until it ends, and returns how many
/// records the journal held before and after each of its appends.
async fn run(journal: &Arc<MemoryJournal>, id: AgentId, child: AgentId) -> Vec<usize> {
    let held = Arc::new(Mutex::new(vec![journal.records().len()]));
    let counting = held.clone();
    let counted = FaultyJournal::new(journal, move |_, events| {
        let mut held = counting.lock().unwrap();
        let before = *held.last().unwrap();
        held.push(before + events.len());
        None
    });
    let harness = Harness::builder(counted).build();
    let agent = parent(child, caller("w", "work", "the answer").tool(quick()));
    let handle = harness.resume(id, agent).or_spawn(user("go")).execute().await.unwrap();
    assert_eq!(handle.join().await.unwrap().text(), "done");
    harness.shutdown().await;
    held.lock().unwrap().clone()
}

#[tokio::test]
async fn a_process_killed_at_any_write_and_again_at_any_later_one_loses_no_reply() {
    let (id, child) = (chosen(), chosen());
    let first = Arc::new(MemoryJournal::new());
    for held in run(&first, id, child).await {
        let second = cut(&first, held).await;
        for held in run(&second, id, child).await {
            let third = cut(&second, held).await;
            run(&third, id, child).await;
            let (parent, child) = (of(&third, id), of(&third, child));
            let count = |events: &[String], what| events.iter().filter(|e| *e == what).count();
            assert_eq!(count(&parent, "assistant calls a"), 1, "{parent:?}");
            let answered = count(&parent, r#"tool a="the answer""#);
            if child.is_empty() {
                // It was killed before the call parked, so it did nothing that could be lost.
                assert_eq!(answered, 0, "{parent:?}");
                continue;
            }
            assert_eq!(answered, 1, "{parent:?} {child:?}");
            for reply in ["assistant calls w", r#"assistant "the answer""#] {
                assert_eq!(count(&child, reply), 1, "{child:?}");
            }
        }
    }
}

#[tokio::test]
async fn a_later_call_gives_an_earlier_sub_agent_a_new_prompt() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let child = chosen();
    let ask = tool("ask", move |_, cx| {
        async move {
            let agent = looping([Step::text("ok")]);
            let resume = cx.resume(child, agent, Lifetime::Call).or_spawn(Vec::new());
            let answer = resume.prompt("a question").execute().await?.join().await?;
            Ok(ToolValue::text(answer.text()))
        }
        .boxed()
    });
    let steps = [calls("ask", &["a"]), calls("ask", &["b"]), Step::text("done")];
    let handle = harness.spawn(looping(steps).tool(ask)).prompt("go").execute().await.unwrap();
    handle.join().await.unwrap();
    let starts = starts(&journal, child);
    let tool_uses: Vec<_> = starts.iter().map(|start| start.tool_use.as_deref()).collect();
    assert_eq!(tool_uses, [Some("a"), Some("b")]);
    let history = common::brief_history(&common::journaled(&journal, child).await);
    assert_eq!(history, [r#"user "a question""#, r#"assistant "ok""#].repeat(2));
    check_settled(&harness, &journal).await;
}

#[tokio::test]
async fn only_a_sub_agent_of_this_agent_is_resumed_under_it() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let (mine, other) = (Cx::for_test(&harness), Cx::for_test(&harness));
    let answers = || looping([Step::text("ok")]);
    let root = harness.spawn(answers()).prompt("go").execute().await.unwrap();
    let others = other.spawn(answers(), Lifetime::Call).prompt("go").execute().await.unwrap();
    let own = mine.spawn(answers(), Lifetime::Call).prompt("go").execute().await.unwrap();
    for handle in [&root, &others, &own] {
        handle.join().await.unwrap();
    }
    let records = journal.records().len();
    for id in [root.id(), others.id()] {
        let resume = mine.resume(id, answers(), Lifetime::Call).or_spawn(user("first"));
        let refused = resume.prompt("more").execute().await.err();
        assert!(matches!(refused, Some(Error::InvalidSpawn(_))), "got: {refused:?}");
    }
    let unknown = mine.resume(chosen(), answers(), Lifetime::Call).execute().await.err();
    assert!(matches!(unknown, Some(Error::NotJournaled(_))), "got: {unknown:?}");
    assert_eq!(journal.records().len(), records, "nothing is journaled");
    let resume = mine.resume(own.id(), answers(), Lifetime::Call).prompt("more");
    resume.execute().await.unwrap().join().await.unwrap();
    harness.shutdown().await;
}

#[tokio::test]
async fn a_lifetime_says_what_ends_a_resumed_sub_agent() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    for lifetime in [Lifetime::Call, Lifetime::Agent, Lifetime::Detached] {
        let cx = Cx::for_test(&harness);
        let waits = || Agent::new(provider([]), waiting());
        let first = cx.spawn(waits(), lifetime).execute().await.unwrap();
        first.close_inbox();
        first.join().await.unwrap_err();
        let handle = cx.resume(first.id(), waits(), lifetime).execute().await.unwrap();
        let live = harness.live_agents();
        let agent = live.iter().find(|agent| agent.id == first.id()).unwrap();
        assert_eq!((agent.lifetime, agent.lineage.parent()), (lifetime, Some(cx.agent_id())));
        drop(cx);
        if lifetime == Lifetime::Detached {
            yields().await;
            assert!(harness.live_agents().iter().any(|agent| agent.id == first.id()));
            handle.cancel();
        }
        assert!(matches!(handle.join().await, Err(Error::Cancelled)));
    }

    let own = policy(|session| {
        async move {
            let resume = session.cx().resume(chosen(), looping([]), Lifetime::Call);
            resume.or_spawn(user("first")).execute().await.map(|_| unreachable!("it is refused"))
        }
        .boxed()
    });
    let handle = harness.spawn(Agent::new(provider([]), own)).prompt("").execute().await.unwrap();
    assert!(matches!(handle.join().await, Err(Error::InvalidSpawn(_))));
    harness.shutdown().await;
}

/// A journal in which reading a resumed agent is held.
struct HeldReads {
    memory: MemoryJournal,
    gate: Arc<Gate>,
}

#[async_trait]
impl Journal for HeldReads {
    async fn append(&self, events: &[Arc<Event>]) -> Result<()> {
        self.memory.append(events).await
    }

    fn load(&self, agent: AgentId) -> BoxStream<'static, Result<Record>> {
        let (gate, records) = (self.gate.clone(), self.memory.load(agent));
        async move { gate.hold().await }
            .into_stream()
            .flat_map(|()| futures::stream::empty())
            .chain(records)
            .boxed()
    }

    fn agents(&self) -> BoxStream<'static, Result<AgentId>> {
        self.memory.agents()
    }
}

#[tokio::test]
async fn a_stop_of_the_call_ends_a_resume_that_reads_the_journal() {
    let gate = Gate::new();
    let journal = Arc::new(HeldReads { memory: MemoryJournal::new(), gate: gate.clone() });
    let harness = Harness::builder(journal.clone()).build();
    let child = chosen();
    let agent = parent(child, looping([]));
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    gate.reached().await;
    handle.cancel();
    assert!(matches!(handle.join().await, Err(Error::Cancelled)));
    assert!(journal.memory.events_of(child).is_empty());
    drop(harness.reserve_inbox_at(child).expect("its id is free again"));
    harness.shutdown().await;
}

#[tokio::test]
async fn a_sub_agent_whose_start_was_not_written_is_started_again() {
    let memory = Arc::new(MemoryJournal::new());
    let journal = FaultyJournal::new(&memory, |append, _| (append == 1).then_some(Fault::Fail));
    let harness = Harness::builder(journal).build();
    let (cx, child) = (Cx::for_test(&harness), chosen());
    let start = async || {
        let agent = looping([Step::text("ok")]);
        cx.resume(child, agent, Lifetime::Call).or_spawn(user("first")).execute().await
    };
    assert!(matches!(start().await, Err(Error::Journal(_))));
    assert_eq!(of(&memory, child), ["finished"]);
    start().await.unwrap().join().await.unwrap();
    assert_eq!(starts(&memory, child)[0].lineage.ancestors(), [cx.agent_id()]);
    let history = common::brief_history(&common::journaled(&memory, child).await);
    assert_eq!(history, [r#"user "first""#, r#"assistant "ok""#]);
    harness.shutdown().await;
}
