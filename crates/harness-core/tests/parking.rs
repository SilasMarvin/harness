//! Tool calls parked while they wait for something outside the agent.

mod common;

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering::SeqCst;

use common::Fault;
use common::FaultyJournal;
use common::ONE;
use common::brief;
use common::calls;
use common::check_settled;
use common::policy;
use common::provider;
use common::tool;
use futures::FutureExt;
use harness_core::Agent;
use harness_core::AgentHandle;
use harness_core::AgentId;
use harness_core::DynTool;
use harness_core::Error;
use harness_core::Event;
use harness_core::Harness;
use harness_core::Message;
use harness_core::Policy;
use harness_core::ToolValue;
use harness_testing::MemoryJournal;
use harness_testing::Step;
use tokio::sync::Semaphore;

/// Answers the open calls first, as a policy of an agent that keeps parked calls must.
fn resuming() -> Arc<dyn Policy> {
    policy(|session| {
        async move {
            if !session.unanswered_tool_uses().is_empty() {
                session.dispatch(ONE).await?;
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

#[derive(Default)]
struct Approval {
    started: AtomicUsize,
    acted: AtomicBool,
}

/// Waits, parked, for a permit of `approved`, then acts.
fn guarded(state: &Arc<Approval>, approved: &Arc<Semaphore>) -> Arc<dyn DynTool> {
    let (state, approved) = (state.clone(), approved.clone());
    tool("guarded", move |_, cx| {
        let (state, approved) = (state.clone(), approved.clone());
        async move {
            state.started.fetch_add(1, SeqCst);
            cx.parked(async { approved.acquire().await.unwrap().forget() }).await?;
            state.acted.store(true, SeqCst);
            Ok(ToolValue::text("acted"))
        }
        .boxed()
    })
}

struct Parked {
    harness: Harness,
    journal: Arc<MemoryJournal>,
    handle: AgentHandle,
    state: Arc<Approval>,
    approved: Arc<Semaphore>,
}

fn is_parked(journal: &MemoryJournal, id: AgentId) -> bool {
    let events = brief(&journal.events_of(id));
    events
        .iter()
        .rev()
        .find(|e| e.starts_with("tool_call_"))
        .is_some_and(|e| e.ends_with("_parked"))
}

/// An agent whose call `a` is parked.
async fn parked(keeps: bool) -> Parked {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let (state, approved) = (Arc::default(), Arc::new(Semaphore::new(0)));
    let steps = [calls("guarded", &["a"]), Step::text("done")];
    let mut agent = Agent::new(provider(steps), resuming()).tool(guarded(&state, &approved));
    if keeps {
        agent = agent.keep_parked_calls();
    }
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    while keeps && !is_parked(&journal, handle.id()) {
        tokio::task::yield_now().await;
    }
    Parked { harness, journal, handle, state, approved }
}

#[tokio::test]
async fn what_a_parked_call_guards_runs_once_it_is_journaled_unparked() {
    let run = parked(true).await;
    tokio::task::yield_now().await;
    assert!(!run.state.acted.load(SeqCst));
    run.approved.add_permits(1);
    assert_eq!(run.handle.join().await.unwrap().text(), "done");
    let events = brief(&run.journal.events_of(run.handle.id()));
    let calls = events.iter().position(|e| e.ends_with("calls a")).unwrap();
    assert_eq!(
        events[calls + 2..calls + 5],
        ["tool_call_parked", "tool_call_unparked", r#"tool a="acted""#]
    );
    check_settled(&run.harness, &run.journal).await;
}

#[tokio::test]
async fn a_parked_call_survives_a_shutdown_and_runs_again() {
    let run = parked(true).await;
    run.harness.shutdown().await;
    let id = run.handle.id();
    let history = common::journaled(&run.journal, id).await;
    assert_eq!(common::brief_message(history.last().unwrap()), "assistant calls a");
    assert!(!run.state.acted.load(SeqCst));

    let harness = Harness::builder(run.journal.clone()).build();
    let agent = || {
        Agent::new(provider([Step::text("done")]), resuming())
            .tool(guarded(&run.state, &run.approved))
    };
    // A seed cannot follow an open call.
    let seeded = harness.resume(id, agent().keep_parked_calls()).prompt("more").execute().await;
    assert!(matches!(seeded.err(), Some(Error::InvalidSpawn(_))));

    run.approved.add_permits(1);
    let handle = harness.resume(id, agent().keep_parked_calls()).execute().await.unwrap();
    assert_eq!(handle.join().await.unwrap().text(), "done");
    assert_eq!(run.state.started.load(SeqCst), 2);
    assert!(run.state.acted.load(SeqCst));
    check_settled(&harness, &run.journal).await;
}

#[tokio::test]
async fn a_resume_that_does_not_keep_parked_calls_answers_them() {
    let run = parked(true).await;
    run.harness.shutdown().await;
    let harness = Harness::builder(run.journal.clone()).build();
    let agent = Agent::new(provider([Step::text("done")]), resuming())
        .tool(guarded(&run.state, &run.approved));
    let handle = harness.resume(run.handle.id(), agent).prompt("more").execute().await.unwrap();
    assert_eq!(handle.join().await.unwrap().text(), "done");
    assert_eq!(run.state.started.load(SeqCst), 1);
    check_settled(&harness, &run.journal).await;
}

#[tokio::test]
async fn a_cancel_or_an_interrupt_answers_a_parked_call() {
    for interrupt in [true, false] {
        let run = parked(true).await;
        if interrupt {
            run.handle.interrupt(None).unwrap();
        } else {
            run.handle.cancel();
        }
        assert!(run.handle.join().await.is_err());
        let events = brief(&run.journal.events_of(run.handle.id()));
        assert!(events.contains(&r#"tool a="cancelled""#.to_string()), "{events:?}");
        assert!(!run.state.acted.load(SeqCst));
        check_settled(&run.harness, &run.journal).await;
    }
}

#[tokio::test]
async fn an_agent_that_does_not_keep_parked_calls_cannot_park_one() {
    let run = parked(false).await;
    assert_eq!(run.handle.join().await.unwrap().text(), "done");
    let history = common::journaled(&run.journal, run.handle.id()).await;
    let results = history.iter().flat_map(|m| &m.content).filter_map(|b| b.as_tool_result());
    assert!(results.map(|result| result.is_error).eq([true]));
    assert!(!run.state.acted.load(SeqCst));
    check_settled(&run.harness, &run.journal).await;
}

#[tokio::test]
async fn a_call_whose_park_or_unpark_is_not_journaled_does_not_act() {
    for lost in ["tool_call_parked", "tool_call_unparked"] {
        let journal = Arc::new(MemoryJournal::new());
        let faulty = FaultyJournal::new(&journal, move |_, events: &[Arc<Event>]| {
            (events[0].tag() == lost).then_some(Fault::Fail)
        });
        let harness = Harness::builder(faulty).build();
        let (state, approved) = (Arc::default(), Arc::new(Semaphore::new(1)));
        let agent = Agent::new(provider([calls("guarded", &["a"])]), resuming())
            .tool(guarded(&state, &approved))
            .keep_parked_calls();
        let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
        assert!(matches!(handle.join().await, Err(Error::Journal(_))), "{lost}");
        assert!(!state.acted.load(SeqCst), "{lost}");
    }
}

#[tokio::test]
async fn a_parked_call_whose_dispatch_is_dropped_is_answered_before_the_next_operation() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let gives_up = policy(|session| {
        async move {
            let request = session.build_request().await?;
            session.call(request).await?;
            assert!(common::drop_after(20, session.dispatch(ONE)).await.is_none());
            session.push(Message::user("it took too long")).await?;
            let request = session.build_request().await?;
            Ok(session.call(request).await?.message)
        }
        .boxed()
    });
    let steps = [calls("guarded", &["a"]), Step::text("done")];
    let state = Arc::default();
    let agent = Agent::new(provider(steps), gives_up)
        .tool(guarded(&state, &Arc::new(Semaphore::new(0))))
        .keep_parked_calls();
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    assert_eq!(handle.join().await.unwrap().text(), "done");
    let events = brief(&journal.events_of(handle.id()));
    assert!(events.contains(&"tool_call_parked".to_string()), "{events:?}");
    let answer = events.iter().position(|event| event == r#"tool a="cancelled""#);
    let pushed = events.iter().position(|event| event == r#"user "it took too long""#);
    assert!(answer.is_some() && answer < pushed, "{events:?}");
    assert!(!state.acted.load(SeqCst));
    check_settled(&harness, &journal).await;
}

#[tokio::test]
async fn dropping_a_park_unparks_its_call() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let twice = tool("twice", |_, cx| {
        async move {
            let first = cx.parked(std::future::pending::<()>());
            assert!(common::drop_after(5, first).await.is_none());
            cx.parked(async {}).await?;
            let nested = cx.parked(cx.parked(async {})).await?;
            assert!(matches!(nested, Err(Error::Failed(_))), "it was parked already");
            Ok(ToolValue::text("waited"))
        }
        .boxed()
    });
    let steps = [calls("twice", &["a"]), Step::text("done")];
    let agent = Agent::new(provider(steps), resuming()).tool(twice).keep_parked_calls();
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    assert_eq!(handle.join().await.unwrap().text(), "done");
    let events = brief(&journal.events_of(handle.id()));
    let parks = events.iter().filter(|event| event.starts_with("tool_call_"));
    let pair = ["tool_call_parked", "tool_call_unparked"];
    assert!(parks.eq([pair, pair, pair].as_flattened()), "{events:?}");
    assert!(events.contains(&r#"tool a="waited""#.to_string()), "{events:?}");
    check_settled(&harness, &journal).await;
}
