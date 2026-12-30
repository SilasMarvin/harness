//! Every public async method, dropped after each number of polls: whatever it had done stays whole,
//! the agent goes on, and nothing is left open.

#[allow(dead_code)]
mod common;

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering::SeqCst;
use std::time::Duration;

use async_trait::async_trait;
use common::ONE;
use common::brief;
use common::brief_history;
use common::calls;
use common::check_settled;
use common::check_settled_after;
use common::drop_after;
use common::looping;
use common::ok_tool;
use common::policy;
use common::provider;
use common::tool;
use futures::FutureExt;
use futures::stream::BoxStream;
use harness_core::Agent;
use harness_core::AgentId;
use harness_core::Block;
use harness_core::Error;
use harness_core::Event;
use harness_core::Harness;
use harness_core::Journal;
use harness_core::Message;
use harness_core::Outcome;
use harness_core::Record;
use harness_core::Result;
use harness_core::Session;
use harness_core::StopReason;
use harness_core::ToolUse;
use harness_core::ToolValue;
use harness_core::Usage;
use harness_core::event::CustomEvent;
use harness_core::middleware::ContextUpdate;
use harness_core::middleware::ContextUpdateReq;
use harness_core::middleware::Middleware;
use harness_core::middleware::Next;
use harness_core::text_content;
use harness_testing::MemoryJournal;
use harness_testing::Step;
use serde_json::json;

/// More polls than any operation here takes.
const POLLS: usize = 40;

/// A [`MemoryJournal`] that takes several polls to append, before and after it stores.
struct Slow(Arc<MemoryJournal>);

async fn yields() {
    for _ in 0..2 {
        tokio::task::yield_now().await;
    }
}

#[async_trait]
impl Journal for Slow {
    async fn append(&self, events: &[Arc<Event>]) -> Result<()> {
        yields().await;
        self.0.append(events).await?;
        yields().await;
        Ok(())
    }

    fn load(&self, agent: AgentId) -> BoxStream<'static, Result<Record>> {
        self.0.load(agent)
    }

    fn agents(&self) -> BoxStream<'static, Result<AgentId>> {
        self.0.agents()
    }
}

fn harness(memory: &Arc<MemoryJournal>) -> Harness {
    Harness::builder(Arc::new(Slow(memory.clone()))).build()
}

/// Replaces the history once, taking several polls.
struct Compacts(AtomicBool);

#[async_trait]
impl Middleware<ContextUpdate> for Compacts {
    async fn handle(
        &self,
        req: ContextUpdateReq,
        _: Next<ContextUpdate>,
    ) -> Result<Vec<Arc<Message>>> {
        yields().await;
        if self.0.swap(true, SeqCst) {
            return Ok(req.history);
        }
        Ok(vec![Arc::new(Message::user("compacted"))])
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Mark;

impl CustomEvent for Mark {
    const KIND: &'static str = "mark";
}

fn reply() -> Outcome {
    let tool_use = ToolUse { id: "elsewhere".into(), name: "ok".into(), input: json!({}) };
    let message = Message::new(harness_core::Role::Assistant, vec![Block::from(tool_use)]);
    Outcome::new(Arc::new(message), StopReason::ToolUse, Usage::default())
}

const OPERATIONS: [&str; 11] = [
    "push",
    "checkpoint_context",
    "build_request",
    "call",
    "append_reply",
    "sample",
    "step",
    "dispatch",
    "recv",
    "wait_for_delivery",
    "record",
];

/// Run `operation` of `session`, dropped after `polls` polls. Whether it returned.
async fn run(session: &mut Session, operation: &str, polls: usize) -> Result<bool> {
    let request = session.build_request();
    if operation == "build_request" {
        return drop_after(polls, request).await.transpose().map(|request| request.is_some());
    }
    let request = request.await?;
    let summary = vec![Arc::new(Message::user("summary"))];
    let cx = session.cx().clone();
    if operation == "dispatch" {
        session.call(request.clone()).await?;
    }
    let returned = match operation {
        "push" => drop_after(polls, session.push(Message::user("pushed"))).await,
        "checkpoint_context" => drop_after(polls, session.checkpoint_context(summary)).await,
        "call" => drop_after(polls, session.call(request)).await.map(|r| r.map(drop)),
        "append_reply" => drop_after(polls, session.append_reply(reply())).await,
        "sample" => drop_after(polls, session.sample(request)).await.map(|r| r.map(drop)),
        "step" => drop_after(polls, session.step(request, ONE)).await.map(|r| r.map(drop)),
        "dispatch" => drop_after(polls, session.dispatch(ONE)).await,
        "recv" => drop_after(polls, session.recv()).await.map(|r| r.map(drop)),
        "wait_for_delivery" => drop_after(polls, cx.wait_for_delivery()).await,
        "record" => drop_after(polls, cx.record(&Mark)).await,
        _ => unreachable!(),
    };
    returned.transpose().map(|returned| returned.is_some())
}

#[tokio::test]
async fn a_session_goes_on_after_any_dropped_operation() {
    for operation in OPERATIONS {
        let mut returned = false;
        for polls in 0..POLLS {
            let what = format!("{operation} dropped after {polls} polls");
            let journal = Arc::new(MemoryJournal::new());
            let harness = harness(&journal);
            let ended = Arc::new(AtomicBool::new(false));
            let end = ended.clone();
            let run = policy(move |session| {
                let end = end.clone();
                async move {
                    end.store(run(session, operation, polls).await?, SeqCst);
                    session.dispatch(ONE).await?;
                    session.push(Message::user("after")).await?;
                    Ok(Arc::new(Message::assistant("done")))
                }
                .boxed()
            });
            let slow = tool("ok", |_, _| {
                async {
                    yields().await;
                    Ok(ToolValue::text("ok"))
                }
                .boxed()
            });
            let agent = Agent::new(provider([calls("ok", &["a", "b"])]), run)
                .tool(slow)
                .layer_context(Arc::new(Compacts(AtomicBool::new(operation != "build_request"))));
            let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
            harness.endpoint().send(handle.id(), text_content("hello")).unwrap();
            let joined = tokio::time::timeout(Duration::from_secs(10), handle.join()).await;
            joined.expect(&what).expect(&what);
            let live = brief_history(&handle.snapshot().history);
            assert_eq!(live.last().unwrap(), r#"user "after""#, "{what}");
            let journaled = common::journaled(&journal, handle.id()).await;
            assert_eq!(brief_history(&journaled), live, "{what}");
            check_settled(&harness, &journal).await;
            returned |= ended.load(SeqCst);
        }
        assert!(returned, "{operation} takes more than {POLLS} polls");
    }
}

#[tokio::test]
async fn a_dropped_spawn_leaves_a_finished_agent_or_none() {
    let mut returned = false;
    for polls in 0..POLLS {
        let journal = Arc::new(MemoryJournal::new());
        let harness = harness(&journal);
        let reservation = harness.reserve_inbox();
        let agent = Agent::new(provider([]), common::waiting());
        let spawn = harness.spawn(agent).prompt("go").inbox(&reservation).execute();
        returned |= drop_after(polls, spawn).await.is_some();
        check_settled(&harness, &journal).await;
        let events = brief(&journal.events_of(reservation.id()));
        assert!(events.is_empty() || events.last().unwrap() == "finished ShutDown", "{events:?}");
    }
    assert!(returned);
}

/// A journal with an agent whose call `a` a crash left unanswered.
async fn crashed() -> (Arc<MemoryJournal>, AgentId) {
    let journal = Arc::new(MemoryJournal::new());
    journal.fail_after(2);
    let harness = Harness::builder(journal.clone()).build();
    let agent = looping([calls("ok", &["a"])]).tool(ok_tool());
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    assert!(handle.join().await.is_err());
    journal.fail_after(usize::MAX);
    (journal, handle.id())
}

#[tokio::test]
async fn a_run_after_a_dropped_resume_or_abandon_follows_it() {
    for abandon in [true, false] {
        let mut returned = false;
        for polls in 0..POLLS {
            let what = format!("abandon: {abandon}, dropped after {polls} polls");
            let (journal, id) = crashed().await;
            let harness = harness(&journal);
            let mut events = harness.subscribe(std::num::NonZeroUsize::new(1000).unwrap());
            let agent = || looping([Step::text("done")]).tool(ok_tool());
            if abandon {
                returned |= drop_after(polls, harness.abandon(id)).await.is_some();
            } else {
                let resume = harness.resume(id, agent()).prompt("first").execute();
                returned |= drop_after(polls, resume).await.is_some();
            }
            let handle = loop {
                match harness.resume(id, agent()).prompt("second").execute().await {
                    Err(Error::DuplicateAgent(_)) => tokio::task::yield_now().await,
                    resumed => break resumed.expect(&what),
                }
            };
            handle.join().await.expect(&what);
            let journaled = common::journaled(&journal, id).await;
            let live = &handle.snapshot().history;
            assert_eq!(brief_history(&journaled), brief_history(live), "{what}");
            check_settled_after(usize::from(!abandon || polls == 0), &harness, &journal).await;
            // A subscriber sees what was journaled since the crash, in that order.
            let mut seen = Vec::new();
            while let Ok(event) = events.recv().await {
                seen.push(event);
            }
            let all = brief(&journal.events_of(id));
            assert_eq!(brief(&seen), all[all.len() - brief(&seen).len()..], "{what}");
            assert_eq!(all.len() - brief(&seen).len(), 4, "{what}");
        }
        assert!(returned);
    }
}

#[tokio::test]
async fn a_dropped_shutdown_still_stops_every_agent() {
    for polls in 1..POLLS {
        let journal = Arc::new(MemoryJournal::new());
        let harness = harness(&journal);
        let agent = Agent::new(provider([]), common::waiting());
        let handle = harness.spawn(agent).execute().await.unwrap();
        drop_after(polls, harness.shutdown()).await;
        assert!(matches!(handle.join().await, Err(Error::ShutDown)));
        check_settled(&harness, &journal).await;
    }
}
