//! How an agent's last run stands in the journal, and which agents a program has to go on with.

mod common;

use std::sync::Arc;
use std::sync::Mutex;

use async_trait::async_trait;
use common::Fault;
use common::FaultyJournal;
use common::calls;
use common::looping;
use common::policy;
use common::provider;
use common::starts;
use common::tool;
use futures::FutureExt;
use futures::TryStreamExt;
use harness_core::*;
use harness_testing::MemoryJournal;
use harness_testing::Step;
use serde_json::Value;
use serde_json::json;

/// An agent whose policy ends with `result`.
fn ends_with(result: impl Fn() -> Result<&'static str> + Send + Sync + 'static) -> Agent {
    let policy = policy(move |_| {
        let result = result().map(|text| Arc::new(Message::assistant(text)));
        async move { result }.boxed()
    });
    Agent::new(provider(Vec::<Step>::new()), policy)
}

/// An agent that runs until something stops it.
fn waits() -> Agent {
    let policy = policy(|session| {
        async move {
            loop {
                session.recv().await?;
            }
        }
        .boxed()
    });
    Agent::new(provider(Vec::<Step>::new()), policy)
}

async fn left(journal: &dyn Journal) -> Vec<AgentId> {
    journal.agents_with_work_left().try_collect().await.unwrap()
}

#[tokio::test]
async fn a_policy_that_cannot_read_its_own_store_has_work_left() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let down = || Error::Journal("the queue cannot be read".into());
    let handle = harness.spawn(ends_with(move || Err(down()))).execute().await.unwrap();
    let id = handle.id();
    assert!(matches!(handle.join().await, Err(Error::Journal(_))));
    let run = journal.last_run(id).await.unwrap();
    assert!(matches!(&run, Some(LastRun::Ended(RunEnd::Lost(_)))), "{run:?}");
    assert_eq!(left(&*journal).await, [id]);

    let handle = harness.resume(id, ends_with(|| Ok("done"))).execute().await.unwrap();
    handle.join().await.unwrap();
    let run = journal.last_run(id).await.unwrap();
    assert!(matches!(&run, Some(LastRun::Ended(RunEnd::Done(_)))), "{run:?}");
    assert!(left(&*journal).await.is_empty());
    harness.shutdown().await;
}

#[tokio::test]
async fn an_agent_that_was_cut_short_is_listed_until_it_is_abandoned() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let handle = harness.spawn(waits()).execute().await.unwrap();
    let id = handle.id();
    assert_eq!(left(&*journal).await, [id], "one that runs is listed too");
    handle.cancel();
    handle.join().await.unwrap_err();
    assert_eq!(left(&*journal).await, [id]);

    harness.abandon(id).await.unwrap();
    assert!(left(&*journal).await.is_empty());
    let again = harness.abandon(id).await;
    assert!(matches!(again, Err(Error::AlreadyFinished(a)) if a == id), "{again:?}");

    let failed = harness.spawn(ends_with(|| Err(Error::Failed("no".into())))).execute().await;
    let failed = failed.unwrap();
    failed.join().await.unwrap_err();
    assert!(left(&*journal).await.is_empty(), "a failure is an end");
    let refused = harness.abandon(failed.id()).await;
    assert!(matches!(refused, Err(Error::AlreadyFinished(_))), "{refused:?}");
    harness.shutdown().await;
}

#[tokio::test]
async fn a_start_the_journal_fails_leaves_an_agent_that_never_ran() {
    let memory = Arc::new(MemoryJournal::new());
    let journal = FaultyJournal::new(&memory, |_, events| starts(events).then_some(Fault::Fail));
    let harness = Harness::builder(journal).build();
    harness.spawn(waits()).execute().await.map(drop).unwrap_err();
    let agents: Vec<AgentId> = memory.agents().try_collect().await.unwrap();
    assert_eq!(agents.len(), 1, "its end is journaled");
    assert_eq!(memory.last_run(agents[0]).await.unwrap(), None);
    assert!(left(&*memory).await.is_empty());
    harness.shutdown().await;
}

#[tokio::test]
async fn sub_agents_are_listed_only_if_nothing_they_ran_under_decides_on_them() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let started = Arc::new(Mutex::new(Vec::new()));
    let ids = started.clone();
    let spawns = tool("spawns", move |_, cx| {
        let ids = ids.clone();
        async move {
            for lifetime in [Lifetime::Call, Lifetime::Agent, Lifetime::Detached] {
                let handle = cx.spawn(waits(), lifetime).execute().await?;
                ids.lock().unwrap().push((lifetime, handle.id()));
            }
            Ok(ToolValue::text("spawned"))
        }
        .boxed()
    });
    let parent = looping([calls("spawns", &["a"]), Step::text("done")]).tool(spawns);
    let parent = harness.spawn(parent).prompt("go").execute().await.unwrap();
    parent.join().await.unwrap();
    let started = started.lock().unwrap().clone();
    for (lifetime, id) in &started {
        let run = journal.last_run(*id).await.unwrap().unwrap();
        assert!(run.has_work_left(), "{lifetime:?}: {run:?}");
    }
    assert_eq!(left(&*journal).await, [started[2].1]);
    harness.shutdown().await;
}

/// Tells in `recover` how the last run of its sub-agent stands.
struct Tells(Arc<Mutex<Vec<Option<LastRun>>>>);

#[async_trait]
impl DynTool for Tells {
    fn spec(&self) -> ToolSpec {
        let input_schema = json!({"type": "object"});
        ToolSpec { name: "tells".into(), description: "Runs a sub-agent.".into(), input_schema }
    }

    fn output_schema(&self) -> Value {
        json!({})
    }

    async fn invoke(&self, _: Value, cx: Cx) -> Result<ToolValue, ToolError> {
        cx.call_agent("", ends_with(|| Ok("said"))).prompt("task").run().await?;
        Ok(ToolValue::text("ran"))
    }

    async fn recover(&self, call: UnansweredCall) -> Option<Result<ToolValue, ToolError>> {
        let run = call.last_run("").await.unwrap();
        self.0.lock().unwrap().push(run);
        None
    }
}

#[tokio::test]
async fn a_recovered_call_learns_how_far_its_sub_agent_came() {
    let whole = Arc::new(MemoryJournal::new());
    let told = Arc::new(Mutex::new(Vec::new()));
    let agent = || {
        let script = [calls("tells", &["a"]), Step::text("done")];
        looping(script).tool(Arc::new(Tells(told.clone())))
    };
    let harness = Harness::builder(whole.clone()).build();
    let handle = harness.spawn(agent()).prompt("go").execute().await.unwrap();
    handle.join().await.unwrap();
    harness.shutdown().await;

    let id = handle.id();
    for records in 1..whole.records().len() {
        let journal = Arc::new(MemoryJournal::new());
        for record in whole.records().into_iter().take(records) {
            journal.append(&[record.event]).await.unwrap();
        }
        let harness = Harness::builder(journal).build();
        harness.resume(id, agent()).execute().await.unwrap().join().await.unwrap();
        harness.shutdown().await;
    }
    let mut told = told.lock().unwrap().clone();
    told.dedup();
    let [None, Some(LastRun::Open), Some(LastRun::Ended(RunEnd::Done(said)))] = &told[..] else {
        panic!("{told:?}");
    };
    assert_eq!(said.text(), "said");
}
