//! Spawning into a reserved inbox: who may, what a failed spawn leaves of it, and when an id is
//! free again.

mod common;

use std::sync::Arc;
use std::sync::Mutex;
use std::task::Context;
use std::task::Wake;
use std::task::Waker;
use std::time::Duration;

use common::calls;
use common::cap;
use common::looping;
use common::on_a_thread;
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
use harness_core::Role;
use harness_core::ToolResult;
use harness_core::ToolValue;
use harness_core::text_content;
use harness_testing::MemoryJournal;
use harness_testing::Step;

#[test]
fn spawning_into_the_spawners_own_reservation_fails() {
    on_a_thread("the spawn", || {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let spawned = rt.block_on(async {
            let harness = Harness::builder(Arc::new(NoopJournal)).build();
            let inbox = Arc::new(harness.reserve_inbox());
            let own = inbox.clone();
            let spawns = policy(move |session| {
                let own = own.clone();
                async move {
                    let child = Agent::new(provider([]), waiting());
                    let spawn = session.cx().spawn(child, Lifetime::Agent).inbox(&own);
                    match spawn.execute().await {
                        Err(Error::InvalidSpawn(_)) => Ok(Arc::new(Message::assistant("refused"))),
                        other => panic!("{:?}", other.map(drop)),
                    }
                }
                .boxed()
            });
            let agent = Agent::new(provider([]), spawns);
            let handle = harness.spawn(agent).inbox(&inbox).execute().await.unwrap();
            handle.join().await
        });
        assert_eq!(spawned.unwrap().text(), "refused");
    });
}

/// Cancels `rounds` agents, each while its sub-agent spawns into a reservation that an agent has
/// already taken: the parent's own, or that of an agent outside the tree.
fn spawns_into_a_taken_reservation(rounds: usize, parents_own: bool) {
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        for _ in 0..rounds {
            let harness = Harness::builder(Arc::new(NoopJournal)).build();
            let own = Arc::new(harness.reserve_inbox());
            let others = Arc::new(harness.reserve_inbox());
            let other = Agent::new(provider([]), waiting());
            harness.spawn(other).inbox(&others).execute().await.unwrap();
            let taken = if parents_own { own.clone() } else { others.clone() };
            let running = Arc::new(tokio::sync::Notify::new());
            let started = running.clone();
            let parent = policy(move |session| {
                let (taken, started) = (taken.clone(), started.clone());
                let spawns = policy(move |session| {
                    let taken = taken.clone();
                    async move {
                        for _ in 0..200 {
                            let agent = Agent::new(provider([]), waiting());
                            let spawn = session.cx().spawn(agent, Lifetime::Agent).inbox(&taken);
                            assert!(spawn.execute().await.is_err());
                        }
                        Ok(Arc::new(Message::assistant("done")))
                    }
                    .boxed()
                });
                async move {
                    let child = Agent::new(provider([]), spawns);
                    session.cx().spawn(child, Lifetime::Agent).execute().await?;
                    started.notify_one();
                    session.cx().cancel_token().cancelled().await;
                    Err(Error::Cancelled)
                }
                .boxed()
            });
            let parent = Agent::new(provider([]), parent);
            let handle = harness.spawn(parent).inbox(&own).execute().await.unwrap();
            running.notified().await;
            handle.cancel();
            assert!(handle.join().await.is_err());
            harness.shutdown().await;
        }
    });
}

#[test]
fn spawning_into_an_ancestors_reservation_does_not_deadlock_with_its_cancel() {
    on_a_thread("into another agent's", || spawns_into_a_taken_reservation(100, false));
    on_a_thread("into the parent's", || spawns_into_a_taken_reservation(100, true));
}

/// Siblings, each spawning into the inbox the other runs in.
#[test]
fn spawning_into_each_others_reservations_fails() {
    on_a_thread("the spawns", || {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let harness = Harness::builder(Arc::new(NoopJournal)).build();
            let inboxes = Arc::new([harness.reserve_inbox(), harness.reserve_inbox()]);
            let both = Arc::new(tokio::sync::Barrier::new(2));
            let mut handles = Vec::new();
            for own in 0..2 {
                let (all, both) = (inboxes.clone(), both.clone());
                let spawns = policy(move |session| {
                    let (all, both) = (all.clone(), both.clone());
                    async move {
                        both.wait().await;
                        for _ in 0..2_000 {
                            let child = Agent::new(provider([]), waiting());
                            let spawn = session.cx().spawn(child, Lifetime::Agent);
                            let spawned = spawn.inbox(&all[1 - own]).execute().await;
                            assert!(matches!(spawned, Err(Error::InvalidSpawn(_))));
                        }
                        Ok(Arc::new(Message::assistant("refused")))
                    }
                    .boxed()
                });
                let agent = Agent::new(provider([]), spawns);
                handles.push(harness.spawn(agent).inbox(&inboxes[own]).execute().await.unwrap());
            }
            for handle in handles {
                assert_eq!(handle.join().await.unwrap().text(), "refused");
            }
        });
    });
}

#[tokio::test]
async fn a_failed_spawn_does_not_make_the_next_agent_keep_parked_calls() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let inbox = harness.reserve_inbox();
    let result = ToolResult {
        id: "nobody".into(),
        content: text_content("x"),
        is_error: false,
        error_kind: None,
    };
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

/// What the first spawn brought is gone, and what had reached the inbox is still there.
#[tokio::test]
async fn a_failed_spawn_leaves_its_reservation_as_it_was() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let sender = harness.endpoint();
    let inbox = harness.reserve_inbox();
    let first = sender.send(inbox.id(), text_content("first")).unwrap();
    for failures in 1..4 {
        let result = ToolResult {
            id: "x".into(),
            content: text_content("x"),
            is_error: false,
            error_kind: None,
        };
        let orphan = Arc::new(Message::new(Role::Tool, vec![Block::from(result)]));
        let agent = looping([]).instructions("others").name("other").keep_parked_calls();
        let refused = harness.spawn(agent).seed(vec![orphan]).inbox(&inbox).execute().await;
        assert!(matches!(refused, Err(Error::InvalidSpawn(_))), "{failures}");
        assert!(harness.live_agents().is_empty());
    }
    let second = sender.send(inbox.id(), text_content("second")).unwrap();
    let receives = policy(move |session| {
        async move {
            assert_eq!((session.cx().turn(), session.history().len()), (0, 0));
            assert_eq!(session.recv().await?.id(), first);
            assert_eq!(session.recv().await?.id(), second);
            Ok(Arc::new(Message::assistant("done")))
        }
        .boxed()
    });
    let agent = Agent::new(provider([]), receives);
    let handle = harness.spawn(agent).inbox(&inbox).execute().await.unwrap();
    assert_eq!(handle.join().await.unwrap().text(), "done");
    assert_eq!(handle.name(), None);
    let tags: Vec<String> = journal.records().iter().map(|r| r.event.tag().into()).collect();
    assert_eq!(tags, ["agent_spawned", "agent_finished"]);
}

/// The agent it failed under is told of a cancel, which the one that takes the inbox is not to hear
/// of.
#[tokio::test]
async fn a_failed_spawn_does_not_tie_its_reservation_to_the_spawner() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let inbox = Arc::new(harness.reserve_inbox());
    let own = inbox.clone();
    let spawner = policy(move |session| {
        let own = own.clone();
        async move {
            let result = ToolResult {
                id: "x".into(),
                content: text_content("x"),
                is_error: false,
                error_kind: None,
            };
            let orphan = Arc::new(Message::new(Role::Tool, vec![Block::from(result)]));
            let spawn = session.cx().spawn(looping([]), Lifetime::Agent).seed(vec![orphan]);
            assert!(matches!(spawn.inbox(&own).execute().await, Err(Error::InvalidSpawn(_))));
            session.recv().await.map(|_| unreachable!("nothing is sent"))
        }
        .boxed()
    });
    let spawner = Agent::new(provider([]), spawner);
    let spawner = Arc::new(Mutex::new(Some(spawner)));
    let kept = Arc::new(Mutex::new(None));
    let keeps = kept.clone();
    let root = policy(move |session| {
        let (spawner, keeps) = (spawner.lock().unwrap().take().unwrap(), keeps.clone());
        async move {
            let handle = session.cx().spawn(spawner, Lifetime::Agent).execute().await?;
            *keeps.lock().unwrap() = Some(handle);
            session.recv().await.map(|_| unreachable!("nothing is sent"))
        }
        .boxed()
    });
    let root = harness.spawn(Agent::new(provider([]), root)).execute().await.unwrap();
    while harness.live_agents().iter().filter(|agent| agent.waiting_for_input).count() < 2 {
        tokio::task::yield_now().await;
    }
    let other = Agent::new(provider([]), waiting());
    let other = harness.spawn(other).inbox(&inbox).execute().await.unwrap();
    root.cancel();
    assert!(root.join().await.is_err());
    harness.shutdown().await;
    assert!(matches!(other.join().await, Err(Error::ShutDown)));
    drop(kept);
}

/// The call it was to run under has ended, which does not end the reservation.
#[tokio::test]
async fn a_reservation_outlives_the_call_a_spawn_into_it_was_refused_under() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let kept: Arc<Mutex<Option<Cx>>> = Arc::default();
    let keeps = kept.clone();
    let keep = tool("keep", move |_, cx| {
        *keeps.lock().unwrap() = Some(cx);
        async { Ok(ToolValue::text("kept")) }.boxed()
    });
    let agent = looping([calls("keep", &["a"]), Step::text("done")]).tool(keep);
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    handle.join().await.unwrap();
    let cx = kept.lock().unwrap().take().unwrap();
    let inbox = harness.reserve_inbox();
    let child = || looping([Step::text("child")]);
    let refused = cx.spawn(child(), Lifetime::Call).prompt("go").inbox(&inbox).execute().await;
    assert!(matches!(refused, Err(Error::Cancelled)));
    let spawned = harness.spawn(child()).prompt("go").inbox(&inbox).execute().await.unwrap();
    assert_eq!((spawned.id(), spawned.join().await.unwrap().text()), (inbox.id(), "child".into()));
}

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

#[tokio::test]
async fn a_reservation_from_another_harness_is_an_invalid_spawn() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let other = Harness::builder(Arc::new(NoopJournal)).build();
    let inbox = other.reserve_inbox();
    let agent = || looping([Step::text("done")]);
    let refused = harness.spawn(agent()).prompt("go").inbox(&inbox).execute().await;
    let Err(Error::InvalidSpawn(why)) = refused.map(drop) else { panic!("it was spawned") };
    assert!(why.contains("another harness"), "{why}");
    let handle = other.spawn(agent()).prompt("go").inbox(&inbox).execute().await.unwrap();
    assert_eq!(handle.join().await.unwrap().text(), "done");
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

#[tokio::test]
async fn an_agent_whose_abandonment_a_subscriber_sees_has_released_its_id() {
    let journal = Arc::new(MemoryJournal::new());
    journal.fail_after(1);
    let crashes = Harness::builder(journal.clone()).build();
    let handle = crashes.spawn(Agent::new(provider([]), waiting())).execute().await.unwrap();
    handle.cancel();
    assert!(handle.join().await.is_err());
    journal.fail_after(usize::MAX);
    let harness = Arc::new(Harness::builder(journal).build());
    let mut events = harness.subscribe(cap(64));
    let woken = TakesId { harness: harness.clone(), id: handle.id(), taken: Mutex::new(None) };
    let woken = Arc::new(woken);
    let waker = Waker::from(woken.clone());
    assert!(events.next().poll_unpin(&mut Context::from_waker(&waker)).is_pending());
    harness.abandon(handle.id()).await.unwrap();
    assert_eq!(*woken.taken.lock().unwrap(), Some(true), "its id is still registered");
}

/// While an agent's end is being published, the next agent starts at its id: as soon as a
/// subscriber sees the end, or as soon as the id is free. The runs do not mix.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_next_run_at_an_id_follows_the_finish_of_the_last() {
    const RUNS: usize = 300;
    for sees_finish in [true, false] {
        let harness = Harness::builder(Arc::new(NoopJournal)).build();
        let id = AgentId::new();
        let (mut acts, mut sees) = (harness.subscribe(cap(64)), harness.subscribe(cap(4 * RUNS)));
        for run in 0..RUNS {
            if sees_finish && run > 0 {
                loop {
                    match acts.try_recv().unwrap() {
                        Some(event) if matches!(&*event, Event::AgentFinished(_)) => break,
                        Some(_) => {}
                        None => std::hint::spin_loop(),
                    }
                }
            }
            let inbox = loop {
                match harness.reserve_inbox_at(id) {
                    Ok(inbox) => break inbox,
                    Err(_) if !sees_finish => std::hint::spin_loop(),
                    Err(error) => panic!("the run before has finished: {error}"),
                }
            };
            let runs = policy(|_| async { Ok(Arc::new(Message::assistant("done"))) }.boxed());
            let agent = Agent::new(provider([]), runs);
            harness.spawn(agent).inbox(&inbox).execute().await.unwrap();
        }
        harness.shutdown().await;
        for run in 0..RUNS {
            let (spawned, finished) = (sees.recv().await.unwrap(), sees.recv().await.unwrap());
            assert!(matches!(&*spawned, Event::AgentSpawned(_)), "run {run}: {spawned:?}");
            assert!(matches!(&*finished, Event::AgentFinished(_)), "run {run}: {finished:?}");
        }
        assert!(sees.recv().await.is_err());
    }
}
