//! Review findings: promises broken without anything hanging. Each test fails on 74b2c2f.

mod common;

use std::sync::Arc;
use std::sync::Mutex;
use std::task::Context;
use std::task::Wake;
use std::task::Waker;
use std::time::Duration;

use async_trait::async_trait;
use common::ONE;
use common::calls;
use common::looping;
use common::policy;
use common::provider;
use common::tool;
use common::waiting;
use futures::FutureExt;
use futures::StreamExt;
use harness_core::Agent;
use harness_core::AgentId;
use harness_core::Block;
use harness_core::Cx;
use harness_core::Error;
use harness_core::Event;
use harness_core::Harness;
use harness_core::Lifetime;
use harness_core::Message;
use harness_core::NoopJournal;
use harness_core::Policy;
use harness_core::Role;
use harness_core::Session;
use harness_core::ToolResult;
use harness_core::ToolValue;
use harness_core::text_content;
use harness_testing::MemoryJournal;
use harness_testing::Step;

fn cap(n: usize) -> std::num::NonZeroUsize {
    std::num::NonZeroUsize::new(n).unwrap()
}

/// `Inner::launch` only ever turns `keep_parked` on, so a spawn that failed validation decides it
/// for the next agent spawned into the reservation.
#[tokio::test]
async fn a_failed_spawn_does_not_make_the_next_agent_keep_parked_calls() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let inbox = harness.reserve_inbox();
    let result = ToolResult { id: "nobody".into(), content: text_content("x"), is_error: false };
    let orphan = Arc::new(Message::new(Role::Tool, vec![Block::from(result)]));
    let keeps = looping([]).keep_parked_calls();
    let refused = harness.spawn(keeps).seed(vec![orphan]).inbox(&inbox).execute().await;
    assert!(matches!(refused, Err(Error::InvalidSpawn(_))));

    let parks = tool("parks", |_, cx| {
        async move {
            let parked = cx.parked(async {}).await;
            Ok(ToolValue::text(format!("{}", parked.is_ok())))
        }
        .boxed()
    });
    // It does not keep parked calls, so `Cx::parked` is to fail.
    let agent = looping([calls("parks", &["a"]), Step::text("done")]).tool(parks);
    let handle = harness.spawn(agent).prompt("go").inbox(&inbox).execute().await.unwrap();
    handle.join().await.unwrap();
    let history = common::brief_history(&handle.snapshot().history);
    assert!(history.contains(&"tool a=\"false\"".to_string()), "{history:?}");
}

/// Stops only a while after it is cancelled.
fn lingering() -> Agent {
    let policy = policy(|session| {
        async move {
            session.cx().cancel_token().cancelled().await;
            tokio::time::sleep(Duration::from_millis(300)).await;
            Err(Error::Cancelled)
        }
        .boxed()
    });
    Agent::new(provider([]), policy)
}

struct PanicsOnDrop;

impl Drop for PanicsOnDrop {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            panic!("this guard panics when dropped");
        }
    }
}

/// A call whose task dies outside `run_tool_chain`'s `catch_unwind` skips `scope.close()`, and
/// `CallGuard::drop` reports its end while its sub-agents run.
#[tokio::test]
async fn an_interrupted_call_whose_future_panics_when_dropped_waits_for_its_sub_agents() {
    let harness = Arc::new(Harness::builder(Arc::new(NoopJournal)).build());
    let child: Arc<Mutex<Option<AgentId>>> = Arc::default();
    let spawned = child.clone();
    let spawns = tool("spawns", move |_, cx: Cx| {
        let spawned = spawned.clone();
        async move {
            let _guard = PanicsOnDrop;
            let child = cx.spawn(lingering(), Lifetime::Call).execute().await?;
            *spawned.lock().unwrap() = Some(child.id());
            cx.interrupt(cx.agent_id(), None)?;
            std::future::pending().await
        }
        .boxed()
    });
    let live: Arc<Mutex<Option<bool>>> = Arc::default();
    let seen = live.clone();
    let runs = policy(move |session| {
        let (child, seen) = (child.clone(), seen.clone());
        async move {
            let request = session.build_request().await?;
            let stepped = session.step(request, ONE).await;
            assert!(matches!(stepped, Err(Error::Interrupted)));
            let child = child.lock().unwrap().expect("the call spawned it");
            let live = session.cx().live_agents();
            *seen.lock().unwrap() = Some(live.iter().any(|agent| agent.id == child));
            Ok(Arc::new(Message::assistant("done")))
        }
        .boxed()
    });
    let agent = Agent::new(provider([calls("spawns", &["a"])]), runs).tool(spawns);
    harness.spawn(agent).prompt("go").execute().await.unwrap().join().await.unwrap();
    // "Either way, the sub-agents of every call have finished when this returns."
    assert_eq!(*live.lock().unwrap(), Some(false), "the call's sub-agent still runs");
}

/// Returns an answer, and panics when it is dropped.
struct AnswersThenPanics(PanicsOnDrop);

#[async_trait]
impl Policy for AnswersThenPanics {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "AnswersThenPanics".into()
    }

    async fn run(&self, _: &mut Session) -> harness_core::Result<Arc<Message>> {
        let _ = &self.0;
        Ok(Arc::new(Message::assistant("the answer")))
    }
}

/// `run_policy` drops the session and the policy after `catch_unwind` and before the result is
/// reported.
#[tokio::test]
async fn a_policy_that_panics_when_dropped_keeps_its_result() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let agent = Agent::new(provider([]), Arc::new(AnswersThenPanics(PanicsOnDrop)));
    let joined = harness.spawn(agent).execute().await.unwrap().join().await;
    assert_eq!(joined.map(|message| message.text()).ok().as_deref(), Some("the answer"));
}

/// Nothing checks that an `InboxReservation` belongs to the harness that spawns into it.
#[tokio::test]
async fn an_agent_does_not_outlive_the_shutdown_of_the_harness_that_spawned_it() {
    let (journal, other_journal) = (Arc::new(MemoryJournal::new()), Arc::new(MemoryJournal::new()));
    let harness = Harness::builder(journal.clone()).build();
    let other = Harness::builder(other_journal.clone()).build();
    let inbox = other.reserve_inbox();
    let agent = Agent::new(provider([]), waiting());
    let Ok(handle) = harness.spawn(agent).inbox(&inbox).execute().await else { return };
    harness.shutdown().await;
    let joined = tokio::time::timeout(Duration::from_millis(500), handle.join()).await;
    assert!(
        joined.is_ok(),
        "it still runs; journaled by the spawning harness: {}, by the other: {}",
        journal.records().len(),
        other_journal.records().len()
    );
}

/// Tries to take an agent's id as soon as it is woken.
struct TakesId {
    harness: Arc<Harness>,
    id: AgentId,
    taken: Mutex<Option<bool>>,
}

impl Wake for TakesId {
    fn wake(self: Arc<Self>) {
        *self.taken.lock().unwrap() = Some(self.harness.reserve_inbox_at(self.id).is_ok());
    }
}

/// `Driver::written` gives subscribers the `AgentFinished` before `Driver::end` frees the id, so a
/// supervisor that resumes an agent on its `AgentFinished` can be refused with `DuplicateAgent`.
#[tokio::test]
async fn an_agent_whose_finish_a_subscriber_sees_has_released_its_id() {
    let harness = Arc::new(Harness::builder(Arc::new(NoopJournal)).build());
    let handle = harness.spawn(Agent::new(provider([]), waiting())).execute().await.unwrap();
    let mut events = harness.subscribe(cap(64));
    let woken = TakesId { harness: harness.clone(), id: handle.id(), taken: Mutex::new(None) };
    let woken = Arc::new(woken);
    let waker = Waker::from(woken.clone());
    assert!(events.next().poll_unpin(&mut Context::from_waker(&waker)).is_pending());
    handle.close_inbox();
    let _ = handle.join().await;
    let first = events.try_recv().unwrap().unwrap();
    assert!(matches!(&*first, Event::AgentFinished(_)), "{first:?}");
    assert_eq!(*woken.taken.lock().unwrap(), Some(true), "its id is still registered");
}

/// `TestAgent::drop` ends the test agent without stopping what runs under it.
#[tokio::test]
async fn a_test_agents_call_sub_agents_end_with_it() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let cx = Cx::for_test(&harness);
    let agent = Agent::new(provider([]), waiting());
    let child = cx.spawn(agent, Lifetime::Call).execute().await.unwrap();
    drop(cx);
    let joined = tokio::time::timeout(Duration::from_millis(500), child.join()).await;
    assert!(joined.is_ok(), "the sub-agent outlives the call and the agent it belongs to");
}
