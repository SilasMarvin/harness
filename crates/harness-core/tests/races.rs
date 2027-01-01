//! Races inside one `cancel` or `shutdown`: what it wakes first acts before it has told the rest.
//! The [`Eager`] executor makes that happen every time.

mod common;

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::mpsc;
use std::task::Context;
use std::task::Wake;
use std::task::Waker;
use std::time::Duration;

use async_trait::async_trait;
use common::Eager;
use common::Gate;
use common::SOON;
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
use futures::future::Either;
use harness_core::Agent;
use harness_core::AgentId;
use harness_core::CancelCause;
use harness_core::Error;
use harness_core::Event;
use harness_core::Harness;
use harness_core::Lifetime;
use harness_core::Message;
use harness_core::Outcome;
use harness_core::ToolValue;
use harness_core::middleware::Middleware;
use harness_core::middleware::ModelCall;
use harness_core::middleware::ModelCallReq;
use harness_core::middleware::Next;
use harness_core::text_content;
use harness_testing::MemoryJournal;
use harness_testing::Step;
use tokio_util::sync::CancellationToken;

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

/// Whichever comes first at an agent is what stops all below it.
#[test]
fn a_cancel_and_a_shutdown_at_once_leave_no_cancelled_agent_below_a_shut_down_one() {
    for round in 0..5 * ROUNDS {
        let (harness, journal) = harness();
        let root = block_on(harness.spawn(tree(2, 2)).execute()).unwrap();
        wait_for_waiting(&harness, 7);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_micros(10 * (round as u64 % 10)));
                root.cancel();
            });
            scope.spawn(|| block_on(harness.shutdown()));
        });
        let causes: HashMap<_, _> = finishes(&journal).into_iter().map(|f| (f.0, f.1)).collect();
        assert_eq!(causes.len(), 7);
        for record in journal.records() {
            if let Event::AgentSpawned(spawned) = &*record.event
                && let Some(parent) = spawned.lineage.parent()
                && causes[&parent] == Some(CancelCause::ShutDown)
            {
                assert_eq!(causes[&spawned.agent], Some(CancelCause::ShutDown), "{causes:?}");
            }
        }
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

/// The call ends as soon as the shutdown has stopped the sub-agent it joins, and so stops the
/// others, which the shutdown may not have reached.
#[test]
fn a_call_that_a_shutdown_ends_stops_its_other_sub_agents_as_shut_down() {
    for _ in 0..ROUNDS {
        let (harness, journal) = harness();
        block_on(async {
            let join = tool("join", |_, cx| {
                async move {
                    let child = || Agent::new(provider([]), waiting());
                    let joined = cx.spawn(child(), Lifetime::Call).execute().await?;
                    for _ in 0..3 {
                        cx.spawn(child(), Lifetime::Call).execute().await?;
                    }
                    joined.join().await?;
                    Ok(ToolValue::text("joined"))
                }
                .boxed()
            });
            let agent = looping([calls("join", &["a"])]).tool(join);
            harness.spawn(agent).prompt("go").execute().await.unwrap();
            wait_for_waiting(&harness, 4);
            harness.shutdown().await;
        });
        check_causes(&journal, 5, CancelCause::ShutDown);
    }
}

/// The policy drops its model call as soon as the shutdown has stopped the sub-agent it joins.
#[test]
fn a_call_dropped_in_a_shutdown_stops_its_sub_agents_as_shut_down() {
    struct Spawns;

    #[async_trait]
    impl Middleware<ModelCall> for Spawns {
        async fn handle(
            &self,
            req: ModelCallReq,
            _: Next<ModelCall>,
        ) -> harness_core::Result<Outcome> {
            for _ in 0..3 {
                let child = Agent::new(provider([]), waiting());
                req.cx.spawn(child, Lifetime::Call).execute().await?;
            }
            std::future::pending().await
        }
    }

    for _ in 0..ROUNDS {
        let (harness, journal) = harness();
        block_on(async {
            let policy = policy(|session| {
                async move {
                    let request = session.build_request().await?;
                    let child = Agent::new(provider([]), waiting());
                    let child = session.cx().spawn(child, Lifetime::Agent).execute().await?;
                    let call = session.call(request).boxed();
                    let error = match futures::future::select(child.join().boxed(), call).await {
                        Either::Left((joined, _)) => joined.unwrap_err(),
                        Either::Right(_) => unreachable!("it never ends"),
                    };
                    Err(error)
                }
                .boxed()
            });
            let agent = Agent::new(provider([]), policy).layer_model(Arc::new(Spawns));
            harness.spawn(agent).prompt("go").execute().await.unwrap();
            wait_for_waiting(&harness, 4);
            harness.shutdown().await;
        });
        check_causes(&journal, 5, CancelCause::ShutDown);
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

/// An agent that hands `tokens` its cancel token, spawns `child` and waits to be stopped.
fn hands_token(tokens: &mpsc::Sender<(AgentId, CancellationToken)>, child: Option<Agent>) -> Agent {
    let (tokens, child) = (tokens.clone(), Mutex::new(child));
    let policy = policy(move |session| {
        let child = child.lock().unwrap().take();
        tokens.send((session.cx().agent_id(), session.cx().cancel_token())).unwrap();
        async move {
            if let Some(child) = child {
                session.cx().spawn(child, Lifetime::Agent).execute().await?;
            }
            session.recv().await.map(|_| Arc::new(Message::assistant("received")))
        }
        .boxed()
    });
    Agent::new(provider([]), policy)
}

/// Tells that it is woken, and holds whoever wakes it until it is let go.
struct Holds(mpsc::Sender<()>, Mutex<mpsc::Receiver<()>>);

impl Wake for Holds {
    fn wake(self: Arc<Self>) {
        self.0.send(()).unwrap();
        self.1.lock().unwrap().recv_timeout(SOON).unwrap();
    }
}

/// Whoever cancels the child is held as it wakes the first task it has to, and has cancelled the
/// token of no other agent by then. The grandchild stays as it is meanwhile: as it went on, it
/// would find that it is stopped, and could end.
#[test]
fn a_cancel_cancels_the_tokens_below_an_agent_that_another_is_stopping() {
    let (harness, _) = harness();
    let (give, tokens) = mpsc::channel();
    let (gate, hand) = (Gate::new(), give.clone());
    let grandchild = policy({
        let gate = gate.clone();
        move |session| {
            hand.send((session.cx().agent_id(), session.cx().cancel_token())).unwrap();
            let gate = gate.clone();
            async move {
                gate.hold().await;
                Ok(Arc::new(Message::assistant("let go")))
            }
            .boxed()
        }
    });
    let grandchild = Agent::new(provider([]), grandchild);
    let parent = hands_token(&give, Some(hands_token(&give, Some(grandchild))));
    let parent = block_on(harness.spawn(parent).execute()).unwrap();
    let [_, (child, child_token), (_, token)] =
        [(); 3].map(|()| tokens.recv_timeout(SOON).unwrap());
    block_on(gate.reached());
    let (woken, is_woken) = mpsc::channel();
    let (let_go, goes_on) = mpsc::channel();
    let waker = Waker::from(Arc::new(Holds(woken, Mutex::new(goes_on))));
    let mut cancelled = Box::pin(child_token.cancelled());
    assert!(cancelled.poll_unpin(&mut Context::from_waker(&waker)).is_pending());
    std::thread::scope(|scope| {
        let endpoint = harness.endpoint();
        scope.spawn(move || endpoint.cancel(child).unwrap());
        is_woken.recv_timeout(SOON).unwrap();
        assert!(!token.is_cancelled());
        let cancels = scope.spawn(|| {
            parent.cancel();
            token.is_cancelled()
        });
        // It waits for the other, or else has returned long before this.
        std::thread::sleep(Duration::from_millis(50));
        let_go.send(()).unwrap();
        assert!(cancels.join().unwrap(), "it returned before the token was cancelled");
    });
    gate.open();
    block_on(harness.shutdown());
}

/// Each of two agents is cancelled by a task that waits for the other's token, and which its waker
/// polls on the spot.
#[test]
fn agents_that_cancel_each_other_as_their_tokens_wake_them_do_not_deadlock() {
    common::on_a_thread("two cancels", || {
        for _ in 0..ROUNDS {
            let (harness, _) = harness();
            let (give, tokens) = mpsc::channel();
            let agents = [(); 2]
                .map(|()| block_on(harness.spawn(hands_token(&give, None)).execute()).unwrap());
            let agents = agents.map(Arc::new);
            for _ in 0..2 {
                let (id, token) = tokens.recv_timeout(SOON).unwrap();
                let all = agents.clone();
                common::run_inline(async move {
                    token.cancelled().await;
                    all.iter().filter(|agent| agent.id() != id).for_each(|agent| agent.cancel());
                    all.iter().for_each(|agent| agent.cancel());
                });
            }
            std::thread::scope(|scope| {
                agents.iter().for_each(|agent| _ = scope.spawn(|| agent.cancel()));
            });
            block_on(harness.shutdown());
        }
    });
}
