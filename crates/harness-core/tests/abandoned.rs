//! What is left when a future is dropped, a policy gives up or a write fails: every call is
//! answered, every agent that started finishes, and the next run is not disturbed.

mod common;

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering::SeqCst;
use std::time::Duration;

use async_trait::async_trait;
use common::Fault;
use common::FaultyJournal;
use common::Gate;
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
use common::starts;
use common::tool;
use futures::FutureExt;
use harness_core::Agent;
use harness_core::AgentHandle;
use harness_core::AgentId;
use harness_core::Cx;
use harness_core::DynTool;
use harness_core::Error;
use harness_core::Event;
use harness_core::Harness;
use harness_core::Lifetime;
use harness_core::Message;
use harness_core::ToolError;
use harness_core::ToolSpec;
use harness_core::ToolValue;
use harness_core::UnansweredCall;
use harness_core::event::CustomEvent;
use harness_core::middleware::Middleware;
use harness_core::middleware::Next;
use harness_core::middleware::Spawn;
use harness_core::middleware::SpawnReq;
use harness_core::text_content;
use harness_testing::MemoryJournal;
use harness_testing::Step;
use serde_json::Value;
use serde_json::json;

fn faulty(
    faults: impl Fn(usize, &[Arc<Event>]) -> Option<Fault> + Send + Sync + 'static,
) -> (Harness, Arc<MemoryJournal>) {
    let journal = Arc::new(MemoryJournal::new());
    (Harness::builder(FaultyJournal::new(&journal, faults)).build(), journal)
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

/// Resume `id` as soon as the run before it is over.
async fn resume_soon(harness: &Harness, id: AgentId, agent: impl Fn() -> Agent) -> AgentHandle {
    loop {
        match harness.resume(id, agent()).prompt("again").execute().await {
            Err(Error::DuplicateAgent(_)) => tokio::task::yield_now().await,
            resumed => return resumed.unwrap(),
        }
    }
}

/// What ends the policy between its call and its dispatch.
#[derive(Clone, Copy, Debug)]
enum Between {
    Cancel,
    ShutDown,
    Fail,
    Panic,
    Return,
    /// It drops the call as its reply is being journaled, then returns.
    Drop,
}

#[tokio::test]
async fn the_calls_of_a_reply_are_answered_if_the_policy_never_dispatches_them() {
    use Between::*;
    for between in [Cancel, ShutDown, Fail, Panic, Return, Drop] {
        let gate = Gate::new();
        let hold = gate.clone();
        let (harness, journal) = faulty(move |append, _| {
            (append == 2 && matches!(between, Drop)).then(|| Fault::Hold(hold.clone()))
        });
        let run = policy(move |session| {
            let gate = gate.clone();
            async move {
                let request = session.build_request().await?;
                if matches!(between, Drop) {
                    let mut call = session.call(request).boxed();
                    tokio::select! {
                        biased;
                        _ = &mut call => unreachable!("its write is held"),
                        () = gate.reached() => {}
                    }
                    drop(call);
                    gate.open();
                } else {
                    session.call(request).await?;
                }
                match between {
                    Cancel | ShutDown => session.recv().await.map(|_| unreachable!()),
                    Fail => Err(Error::Failed("no".into())),
                    Panic => panic!("no"),
                    Return | Drop => Ok(Arc::new(Message::assistant("done"))),
                }
            }
            .boxed()
        });
        let agent = Agent::new(provider([calls("ok", &["a", "b"])]), run).tool(ok_tool());
        let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
        while matches!(between, Cancel | ShutDown)
            && !harness.live_agents().iter().any(|agent| agent.waiting_for_input)
        {
            tokio::task::yield_now().await;
        }
        match between {
            Cancel => handle.cancel(),
            ShutDown => harness.shutdown().await,
            _ => {}
        }
        let joined = handle.join().await;
        assert_eq!(joined.is_ok(), matches!(between, Return | Drop), "{between:?}: {joined:?}");
        let live = &handle.snapshot().history;
        let answers = live.iter().flat_map(|m| &m.content).filter_map(|b| b.as_tool_result());
        assert_eq!(answers.count(), 2, "{between:?}: {:?}", brief_history(live));
        check_settled(&harness, &journal).await;
    }
}

#[tokio::test(start_paused = true)]
async fn dropping_a_step_cancels_the_tokens_its_calls_hold() {
    let token = Arc::new(Mutex::new(None));
    let (give, taken) = (token.clone(), token.clone());
    let hold = tool("hold", move |_, cx| {
        *give.lock().unwrap() = Some(cx.cancel_token());
        std::future::pending().boxed()
    });
    let policy = policy(move |session| {
        let taken = taken.clone();
        async move {
            let request = session.build_request().await?;
            let step = tokio::time::timeout(Duration::from_secs(1), session.step(request, ONE));
            assert!(step.await.is_err());
            let token = taken.lock().unwrap().take().unwrap();
            assert!(token.is_cancelled());
            Ok(Arc::new(Message::assistant("done")))
        }
        .boxed()
    });
    let (harness, journal) = faulty(|_, _| None);
    let agent = Agent::new(provider([calls("hold", &["a"])]), policy).tool(hold);
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    handle.join().await.unwrap();
    check_settled(&harness, &journal).await;
}

#[tokio::test]
async fn an_agent_whose_spawn_was_dropped_as_it_was_journaled_finishes() {
    let gate = Gate::new();
    let hold = gate.clone();
    let (harness, journal) =
        faulty(move |_, events| starts(events).then(|| Fault::HoldOnceStored(hold.clone())));
    let mut spawn = harness.spawn(looping([Step::text("never")])).prompt("go").execute().boxed();
    tokio::select! {
        biased;
        _ = &mut spawn => unreachable!("its write is held"),
        () = gate.reached() => {}
    }
    drop(spawn);
    gate.open();
    check_settled(&harness, &journal).await;
    let id = journal.records()[0].event.agent().unwrap();
    assert_eq!(brief(&journal.events_of(id)).last().unwrap(), "finished ShutDown");
}

#[tokio::test]
async fn a_sub_agent_whose_spawn_a_stop_dropped_as_it_was_journaled_finishes() {
    for interrupt in [true, false] {
        let gate = Gate::new();
        let hold = gate.clone();
        let (harness, journal) = faulty(move |_, events| match &*events[0] {
            Event::AgentSpawned(spawned) if spawned.lineage.parent().is_some() => {
                Some(Fault::HoldOnceStored(hold.clone()))
            }
            _ => None,
        });
        let task = tool("task", |_, cx| {
            async move {
                let child = looping([Step::text("never")]);
                cx.spawn(child, Lifetime::Call).prompt("sub").execute().await?.join().await?;
                Ok(ToolValue::text("joined"))
            }
            .boxed()
        });
        let agent = looping([calls("task", &["a"]), Step::text("done")]).tool(task);
        let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
        gate.reached().await;
        if interrupt {
            handle.interrupt(None).unwrap();
        } else {
            handle.cancel();
        }
        tokio::task::yield_now().await;
        gate.open();
        assert!(handle.join().await.is_err());
        // The parent finished, so the sub-agent has, though nobody shut the harness down.
        assert!(harness.live_agents().is_empty());
        let records = journal.records();
        let mut agents = records.iter().filter_map(|record| record.event.agent());
        let child = agents.find(|agent| *agent != handle.id()).unwrap();
        assert_eq!(brief(&journal.events_of(child)).last().unwrap(), "finished Cancelled");
        check_settled(&harness, &journal).await;
    }
}

#[tokio::test]
async fn a_dropped_resume_writes_nothing_into_the_next_run() {
    let (memory, id) = crashed().await;
    let gate = Gate::new();
    let hold = gate.clone();
    let journal = FaultyJournal::new(&memory, move |append, _| {
        (append == 1).then(|| Fault::Hold(hold.clone()))
    });
    let harness = Harness::builder(journal).build();
    let agent = || looping([Step::text("done")]).tool(ok_tool());
    let mut first = harness.resume(id, agent()).prompt("first").execute().boxed();
    tokio::select! {
        biased;
        _ = &mut first => unreachable!("its write is held"),
        () = gate.reached() => {}
    }
    drop(first);
    let busy = harness.resume(id, agent()).prompt("second").execute().await;
    assert!(matches!(busy.err(), Some(Error::DuplicateAgent(_))), "the first is not over");
    gate.open();
    let second = resume_soon(&harness, id, agent).await;
    assert_eq!(second.join().await.unwrap().text(), "done");
    let journaled = brief_history(&common::journaled(&memory, id).await);
    assert_eq!(journaled, brief_history(&second.snapshot().history));
    assert_eq!(journaled.iter().filter(|message| message.starts_with("tool")).count(), 1);
    check_settled_after(1, &harness, &memory).await;
}

#[tokio::test]
async fn a_spawn_whose_write_took_effect_and_failed_leaves_no_open_agent() {
    let (harness, journal) = faulty(|append, _| (append == 1).then_some(Fault::FailOnceStored));
    let spawned = harness.spawn(looping([])).prompt("go").execute().await;
    assert!(matches!(spawned.err(), Some(Error::Journal(_))));
    let id = journal.records()[0].event.agent().unwrap();
    assert_eq!(brief(&journal.events_of(id)), ["agent_spawned", r#"user "go""#, "finished"]);
    check_settled(&harness, &journal).await;
}

#[tokio::test]
async fn a_resume_whose_write_failed_can_be_made_again() {
    for stored in [true, false] {
        let (memory, id) = crashed().await;
        let journal = FaultyJournal::new(&memory, move |append, _| {
            let fault = if stored { Fault::FailOnceStored } else { Fault::Fail };
            (append == 1).then_some(fault)
        });
        let harness = Harness::builder(journal).build();
        let agent = || looping([Step::text("done")]).tool(ok_tool());
        let failed = harness.resume(id, agent()).prompt("more").execute().await;
        assert!(matches!(failed.err(), Some(Error::Journal(_))));
        let handle = harness.resume(id, agent()).prompt("more").execute().await.unwrap();
        assert_eq!(handle.join().await.unwrap().text(), "done");
        let events = brief(&memory.events_of(id));
        assert_eq!(events.last().unwrap(), "finished");
        assert_eq!(
            events.iter().filter(|event| *event == "resumed").count(),
            1 + usize::from(stored)
        );
        let journaled = brief_history(&common::journaled(&memory, id).await);
        assert_eq!(journaled, brief_history(&handle.snapshot().history));
    }
}

#[tokio::test]
async fn a_refused_resume_leaves_the_agent_running_elsewhere_open() {
    let memory = Arc::new(MemoryJournal::new());
    let gate = Gate::new();
    let hold = gate.clone();
    let here = Harness::builder(memory.clone()).build();
    let journal = FaultyJournal::new(&memory, move |_, _| Some(Fault::Hold(hold.clone())));
    let elsewhere = Harness::builder(journal).build();
    let policy = policy(|session| {
        async move {
            let request = session.build_request().await?;
            session.call(request).await?;
            session.recv().await?;
            session.dispatch(ONE).await?;
            session.recv().await?;
            Ok(Arc::new(Message::assistant("done")))
        }
        .boxed()
    });
    let agent = Agent::new(provider([calls("ok", &["a"])]), policy).tool(ok_tool());
    let handle = here.spawn(agent).prompt("go").execute().await.unwrap();
    while !here.live_agents()[0].waiting_for_input {
        tokio::task::yield_now().await;
    }
    let endpoint = here.endpoint();
    let resume = elsewhere.resume(handle.id(), looping([])).execute();
    let write = async {
        gate.reached().await;
        endpoint.send(handle.id(), harness_core::text_content("go on")).unwrap();
        while handle.snapshot().history.len() < 3 {
            tokio::task::yield_now().await;
        }
        gate.open();
    };
    let resumed = futures::join!(resume, write).0;
    assert!(matches!(resumed.err(), Some(Error::StaleResume(_))));
    let events = brief(&memory.events_of(handle.id()));
    assert_eq!(events.last().unwrap(), r#"tool a="ok""#, "{events:?}");
    endpoint.send(handle.id(), harness_core::text_content("go on")).unwrap();
    handle.join().await.unwrap();
    check_settled(&here, &memory).await;
}

#[tokio::test]
async fn an_agent_can_be_reached_once_its_resume_returns() {
    let (memory, id) = crashed().await;
    let harness = Harness::builder(memory.clone()).build();
    let agent = Agent::new(provider([]), common::waiting()).tool(ok_tool());
    let handle = harness.resume(id, agent).execute().await.unwrap();
    assert_eq!(harness.live_agents().len(), 1);
    harness.endpoint().cancel(id).unwrap();
    assert!(matches!(handle.join().await, Err(Error::Cancelled)));
    check_settled_after(1, &harness, &memory).await;
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Mark;

impl CustomEvent for Mark {
    const KIND: &'static str = "mark";
}

#[tokio::test]
async fn no_model_is_called_after_a_failed_write() {
    let provider = provider([Step::text("1"), Step::text("2"), Step::text("3")]);
    let policy = policy(|session| {
        async move {
            let request = session.build_request().await?;
            let recorded = session.cx().record(&Mark).await;
            assert!(matches!(recorded, Err(Error::Journal(_))), "{recorded:?}");
            assert!(matches!(session.sample(request.clone()).await, Err(Error::Journal(_))));
            assert!(matches!(session.call(request).await, Err(Error::Journal(_))));
            assert!(matches!(session.build_request().await, Err(Error::Journal(_))));
            Ok(Arc::new(Message::assistant("done")))
        }
        .boxed()
    });
    let (harness, _) = faulty(|append, _| (append == 2).then_some(Fault::Fail));
    let agent = Agent::new(provider.clone(), policy);
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    assert!(matches!(handle.join().await, Err(Error::Journal(_))));
    assert_eq!(provider.calls(), 0);
}

#[tokio::test(start_paused = true)]
async fn a_wait_during_a_step_does_not_take_the_steps_interrupt() {
    let interrupted = Arc::new(tokio::sync::Notify::new());
    let tell = interrupted.clone();
    let stop = tool("stop", move |_, cx| {
        let tell = tell.clone();
        async move {
            cx.interrupt(cx.agent_id(), None)?;
            tell.notify_one();
            std::future::pending().await
        }
        .boxed()
    });
    let policy = policy(move |session| {
        let interrupted = interrupted.clone();
        async move {
            let cx = session.cx().clone();
            let request = session.build_request().await?;
            let wait = async {
                interrupted.notified().await;
                tokio::time::timeout(Duration::from_millis(20), cx.wait_for_delivery()).await
            };
            let (waited, stepped) = futures::join!(wait, session.step(request, ONE));
            assert!(waited.is_err(), "nothing was delivered");
            assert!(matches!(stepped, Err(Error::Interrupted)));
            assert!(session.is_interrupted());
            Ok(Arc::new(Message::assistant("done")))
        }
        .boxed()
    });
    let (harness, journal) = faulty(|_, _| None);
    let agent = Agent::new(provider([calls("stop", &["a"])]), policy).tool(stop);
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    handle.join().await.unwrap();
    let events = brief(&journal.events_of(handle.id()));
    assert!(events.contains(&"interrupted".into()), "{events:?}");
    check_settled(&harness, &journal).await;
}

/// A tool whose recovery never ends.
struct HangingRecovery(Arc<AtomicBool>);

#[async_trait]
impl DynTool for HangingRecovery {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "ok".into(),
            description: "Never recovers.".into(),
            input_schema: json!({"type": "object"}),
        }
    }

    fn output_schema(&self) -> Value {
        json!({})
    }

    async fn invoke(&self, _: Value, _: Cx) -> Result<ToolValue, ToolError> {
        Ok(ToolValue::text("ok"))
    }

    async fn recover(&self, _: UnansweredCall) -> Option<Result<ToolValue, ToolError>> {
        self.0.store(true, SeqCst);
        std::future::pending().await
    }
}

#[tokio::test]
async fn a_recovery_that_never_ends_ends_with_a_shutdown_or_its_resume() {
    for shutdown in [true, false] {
        let (memory, id) = crashed().await;
        let before = memory.records().len();
        let harness = Harness::builder(memory.clone()).build();
        let recovering = Arc::new(AtomicBool::new(false));
        let agent = looping([]).tool(Arc::new(HangingRecovery(recovering.clone())));
        let stop = async {
            while !recovering.load(SeqCst) {
                tokio::task::yield_now().await;
            }
            if shutdown {
                harness.shutdown().await;
            }
        };
        let resume = harness.resume(id, agent).execute();
        if shutdown {
            let resumed = futures::join!(resume, stop).0;
            assert!(matches!(resumed.err(), Some(Error::ShutDown)));
        } else {
            tokio::select! {
                _ = resume => unreachable!("its recovery never ends"),
                () = stop => {}
            }
        }
        assert_eq!(memory.records().len(), before, "nothing of the resume is journaled");
        let harness = if shutdown { Harness::builder(memory.clone()).build() } else { harness };
        let agent = || looping([Step::text("done")]).tool(ok_tool());
        assert_eq!(resume_soon(&harness, id, agent).await.join().await.unwrap().text(), "done");
    }
}

#[tokio::test]
async fn a_push_after_a_dropped_push_appends_after_it() {
    let gate = Gate::new();
    let hold = gate.clone();
    let (harness, journal) =
        faulty(move |append, _| (append == 2).then(|| Fault::Hold(hold.clone())));
    let policy = policy(move |session| {
        let gate = gate.clone();
        async move {
            assert!(drop_after(3, session.push(Message::user("late"))).await.is_none());
            gate.open();
            session.push(Message::user("next")).await?;
            Ok(Arc::new(Message::assistant("done")))
        }
        .boxed()
    });
    let agent = Agent::new(provider([]), policy);
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    handle.join().await.unwrap();
    let events = brief(&journal.events_of(handle.id()));
    assert_eq!(events[1..4], [r#"user "go""#, r#"user "late""#, r#"user "next""#]);
    check_settled(&harness, &journal).await;
}

/// Panics when dropped.
struct Bomb;

impl Drop for Bomb {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            panic!("dropped");
        }
    }
}

#[tokio::test]
async fn a_failed_spawn_returns_though_dropping_its_policy_panics() {
    let (harness, journal) = faulty(|_, _| Some(Fault::Fail));
    let bomb = Bomb;
    let policy = policy(move |_| {
        let _bomb = &bomb;
        async { unreachable!("it never starts") }.boxed()
    });
    let reservation = harness.reserve_inbox();
    let agent = Agent::new(provider([]), policy);
    let spawn = harness.spawn(agent).prompt("go").inbox(&reservation).execute();
    let spawned = tokio::time::timeout(Duration::from_secs(5), spawn).await.unwrap();
    assert!(matches!(spawned.err(), Some(Error::Journal(_))));
    check_settled(&harness, &journal).await;
}

#[tokio::test]
async fn a_request_to_an_inbox_never_spawned_into_ends_at_shutdown() {
    let (harness, _) = faulty(|_, _| None);
    let reservation = harness.reserve_inbox();
    let endpoint = harness.endpoint();
    let mut request =
        endpoint.request(reservation.id(), text_content("hello?"), Duration::MAX).boxed();
    assert!(futures::poll!(&mut request).is_pending());
    harness.shutdown().await;
    let ended = tokio::time::timeout(Duration::from_secs(5), request).await.unwrap();
    assert!(matches!(ended, Err(Error::NoReply(_))), "{ended:?}");

    let late = harness.reserve_inbox();
    let request = endpoint.request(late.id(), text_content("hello?"), Duration::MAX);
    let ended = tokio::time::timeout(Duration::from_secs(5), request).await.unwrap();
    assert!(matches!(ended, Err(Error::Unreachable(_))), "{ended:?}");
}

/// Spawn middleware that never lets an agent named `held` start.
struct Holds(Arc<Gate>);

#[async_trait]
impl Middleware<Spawn> for Holds {
    async fn handle(&self, req: SpawnReq, next: Next<Spawn>) -> harness_core::Result<AgentHandle> {
        if req.name() == Some("held") {
            self.0.hold().await;
        }
        next.run(req).await
    }
}

#[tokio::test]
async fn a_spawn_held_in_middleware_ends_with_what_would_end_its_agent() {
    let held = || looping([Step::text("never")]).name("held");
    let gate = Gate::new();
    let journal = Arc::new(MemoryJournal::new());
    let layer = Arc::new(Holds(gate.clone()));
    let harness = Harness::builder(journal.clone()).layer_spawn(layer).build();
    let spawner = policy(move |session| {
        async move {
            let spawned = session.cx().spawn(held(), Lifetime::Agent).prompt("go").execute().await;
            Ok(Arc::new(Message::assistant(format!("{:?}", spawned.err()))))
        }
        .boxed()
    });
    let parent = harness.spawn(Agent::new(provider([]), spawner)).execute().await.unwrap();
    gate.reached().await;
    parent.cancel();
    let joined = tokio::time::timeout(Duration::from_secs(5), parent.join()).await.unwrap();
    assert_eq!(joined.unwrap().text(), "Some(Cancelled)");

    let spawn = harness.spawn(held()).prompt("go").execute();
    let shutdown = async {
        gate.reached().await;
        harness.shutdown().await;
    };
    let both = async { tokio::join!(spawn, shutdown).0 };
    let spawned = tokio::time::timeout(Duration::from_secs(5), both).await.unwrap();
    assert!(matches!(spawned.err(), Some(Error::ShutDown)));

    let late = harness.spawn(held()).prompt("go").execute().await;
    assert!(matches!(late.err(), Some(Error::ShutDown)));
    assert!(gate.reached().now_or_never().is_none(), "no middleware sees a spawn after it");
    check_settled(&harness, &journal).await;
}
