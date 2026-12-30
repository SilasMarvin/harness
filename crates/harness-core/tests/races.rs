//! Races inside one `cancel` or `shutdown`: what it wakes first acts before it has told the rest.
//! The [`Eager`] executor makes that happen every time.

mod common;

use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use common::Eager;
use common::Gate;
use common::brief;
use common::calls;
use common::check_settled;
use common::looping;
use common::policy;
use common::provider;
use common::tool;
use common::waiting;
use futures::FutureExt;
use futures::executor::block_on;
use harness_core::Agent;
use harness_core::AgentId;
use harness_core::CancelCause;
use harness_core::Error;
use harness_core::Event;
use harness_core::Harness;
use harness_core::Lifetime;
use harness_core::Message;
use harness_core::ToolValue;
use harness_core::text_content;
use harness_testing::MemoryJournal;
use harness_testing::Step;

/// How often a race is run. Each run tries another order of the agents.
const ROUNDS: usize = 10;

fn harness() -> (Harness, Arc<MemoryJournal>) {
    let journal = Arc::new(MemoryJournal::new());
    (Harness::builder(journal.clone()).executor(Arc::new(Eager)).build(), journal)
}

fn silent() -> Step {
    Step::text("never").after(std::future::pending())
}

/// Wait until `agents` agents run, all of them waiting for input.
fn wait_for_waiting(harness: &Harness, agents: usize) {
    loop {
        let live = harness.live_agents();
        if live.iter().filter(|agent| agent.waiting_for_input).count() == agents {
            return;
        }
        std::thread::sleep(Duration::from_micros(200));
    }
}

/// The cause and error each agent finished with.
fn finishes(journal: &MemoryJournal) -> Vec<(AgentId, Option<CancelCause>, Option<String>)> {
    let records = journal.records();
    let finishes = records.iter().filter_map(|record| match &*record.event {
        Event::AgentFinished(f) => Some((f.agent, f.cancel_cause, f.error.clone())),
        _ => None,
    });
    finishes.collect()
}

#[track_caller]
fn check_causes(journal: &MemoryJournal, agents: usize, cause: CancelCause) {
    let finishes = finishes(journal);
    assert_eq!(finishes.len(), agents, "{finishes:?}");
    assert!(finishes.iter().all(|finish| finish.1 == Some(cause)), "not {cause:?}: {finishes:?}");
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Stop {
    Cancel,
    ShutDown,
}

/// Stop an agent in the operation its policy is in, and return the error of that.
fn stop_during(stop: Stop, operation: &'static str) -> (Option<Error>, Vec<String>) {
    let (harness, journal) = harness();
    let seen = Arc::new(Mutex::new(None));
    let reached = Gate::new();
    let (saw, held) = (seen.clone(), reached.clone());
    let policy = policy(move |session| {
        let (saw, held) = (saw.clone(), held.clone());
        async move {
            let result = match operation {
                "recv" => {
                    let recv = session.recv();
                    held.open();
                    recv.await.map(drop)
                }
                _ => {
                    let request = session.build_request().await?;
                    held.open();
                    match operation {
                        "call" => session.call(request).await.map(drop),
                        _ => session.sample(request).await.map(drop),
                    }
                }
            };
            let error = result.expect_err("nothing but the stop ends it");
            *saw.lock().unwrap() = Some(error.clone());
            Err(error)
        }
        .boxed()
    });
    let agent = Agent::new(provider([silent()]), policy);
    let events = block_on(async {
        let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
        reached.hold().await;
        std::thread::sleep(Duration::from_millis(2));
        match stop {
            Stop::Cancel => handle.cancel(),
            Stop::ShutDown => harness.shutdown().await,
        }
        let _ = handle.join().await;
        brief(&journal.events_of(handle.id()))
    });
    let error = seen.lock().unwrap().take();
    (error, events)
}

#[test]
fn a_stop_is_never_reported_as_an_interrupt_or_a_failure() {
    for stop in [Stop::Cancel, Stop::ShutDown] {
        for operation in ["call", "sample", "recv"] {
            for _ in 0..ROUNDS {
                let (error, events) = stop_during(stop, operation);
                assert!(matches!(error, Some(Error::Cancelled)), "{stop:?} {operation}: {error:?}");
                assert!(!events.contains(&"interrupted".into()), "{events:?}");
                let cause = match stop {
                    Stop::Cancel => "finished Cancelled",
                    Stop::ShutDown => "finished ShutDown",
                };
                assert_eq!(events.last().unwrap(), cause);
            }
        }
    }
}

/// An agent that spawns `children` sub-agents, each of which does the same `depth - 1` levels down,
/// then waits for input.
fn tree(children: usize, depth: usize) -> Agent {
    let policy = policy(move |session| {
        async move {
            for _ in 0..if depth == 0 { 0 } else { children } {
                let child = tree(children, depth - 1);
                session.cx().spawn(child, Lifetime::Agent).execute().await?;
            }
            session.recv().await.map(|_| Arc::new(Message::assistant("received")))
        }
        .boxed()
    });
    Agent::new(provider([]), policy)
}

#[test]
fn a_tree_that_is_shut_down_finishes_as_shut_down() {
    for _ in 0..ROUNDS {
        let (harness, journal) = harness();
        block_on(async {
            for _ in 0..2 {
                harness.spawn(tree(2, 1)).execute().await.unwrap();
            }
            wait_for_waiting(&harness, 6);
            harness.shutdown().await;
        });
        check_causes(&journal, 6, CancelCause::ShutDown);
        let finishes = finishes(&journal);
        let shut_down = Error::ShutDown.to_string();
        assert!(finishes.iter().all(|f| f.2.as_deref() == Some(&*shut_down)), "{finishes:?}");
    }
}

#[test]
fn a_tree_that_is_cancelled_finishes_as_cancelled() {
    for _ in 0..ROUNDS {
        let (harness, journal) = harness();
        block_on(async {
            let root = harness.spawn(tree(2, 2)).execute().await.unwrap();
            wait_for_waiting(&harness, 7);
            root.cancel();
            assert!(matches!(root.join().await, Err(Error::Cancelled)));
        });
        check_causes(&journal, 7, CancelCause::Cancelled);
    }
}

/// An agent that joins a sub-agent, which waits for input, in a tool call.
fn joining(lifetime: Lifetime) -> Agent {
    let join = tool("join", move |_, cx| {
        async move {
            let child = Agent::new(provider([]), waiting());
            cx.spawn(child, lifetime).execute().await?.join().await?;
            Ok(ToolValue::text("joined"))
        }
        .boxed()
    });
    looping([calls("join", &["a", "b", "c", "d"])]).tool(join)
}

#[test]
fn a_shutdown_stops_the_sub_agents_of_a_call_as_shut_down() {
    for _ in 0..ROUNDS {
        let (harness, journal) = harness();
        block_on(async {
            for _ in 0..4 {
                harness.spawn(joining(Lifetime::Call)).prompt("go").execute().await.unwrap();
            }
            wait_for_waiting(&harness, 16);
            harness.shutdown().await;
        });
        check_causes(&journal, 20, CancelCause::ShutDown);
    }
}

#[test]
fn an_agent_spawned_as_its_parent_is_cancelled_finishes_before_it() {
    for _ in 0..ROUNDS {
        let (harness, journal) = harness();
        block_on(async {
            let policy = policy(|session| {
                async move {
                    let cx = session.cx().clone();
                    std::thread::spawn(move || {
                        let child = Agent::new(provider([]), waiting());
                        let _ = block_on(cx.spawn(child, Lifetime::Agent).execute());
                    });
                    session.recv().await.map(|_| Arc::new(Message::assistant("received")))
                }
                .boxed()
            });
            let parent = Agent::new(provider([]), policy);
            let parent = harness.spawn(parent).execute().await.unwrap();
            parent.cancel();
            let _ = parent.join().await;
            let last = journal.records().pop().unwrap();
            assert_eq!(last.event.agent(), Some(parent.id()));
            assert!(matches!(&*last.event, Event::AgentFinished(_)));
            check_settled(&harness, &journal).await;
        });
    }
}

#[test]
fn an_interrupt_a_cancel_and_a_shutdown_at_once_leave_a_valid_history() {
    for _ in 0..ROUNDS {
        let (harness, journal) = harness();
        let handle = block_on(async {
            let slow = tool("slow", |_, _| {
                async {
                    std::thread::sleep(Duration::from_micros(300));
                    Ok(ToolValue::text("slow"))
                }
                .boxed()
            });
            let agent = looping([calls("slow", &["a", "b"]), Step::text("done")]).tool(slow);
            harness.spawn(agent).prompt("go").execute().await.unwrap()
        });
        std::thread::scope(|scope| {
            scope.spawn(|| _ = handle.interrupt(Some(text_content("note"))));
            scope.spawn(|| handle.cancel());
            scope.spawn(|| block_on(harness.shutdown()));
        });
        block_on(async {
            let _ = handle.join().await;
            let journaled = common::journaled(&journal, handle.id()).await;
            let live = handle.snapshot();
            assert_eq!(common::brief_history(&journaled), common::brief_history(&live.history));
            check_settled(&harness, &journal).await;
        });
        assert_eq!(finishes(&journal).len(), 1);
    }
}
