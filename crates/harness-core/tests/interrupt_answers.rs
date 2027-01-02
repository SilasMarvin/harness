//! What an interrupt's future says became of the work, and that it holds once the process is gone.

mod common;

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use common::Fault;
use common::FaultyJournal;
use common::Gate;
use common::ONE;
use common::SOON;
use common::calls;
use common::policy;
use common::provider;
use common::tool;
use common::yields;
use futures::FutureExt;
use futures::poll;
use harness_core::*;
use harness_testing::MemoryJournal;
use harness_testing::Step;
use serde_json::Value;
use serde_json::json;
use tokio::time::timeout;

async fn soon<T>(what: impl Future<Output = T>) -> T {
    timeout(SOON, what).await.expect("it ends soon")
}

fn is_interrupt(event: &Arc<Event>) -> bool {
    matches!(&**event, Event::AgentInterrupted(_))
}

fn interrupts(memory: &MemoryJournal, agent: AgentId) -> usize {
    memory.events_of(agent).iter().filter(|event| is_interrupt(event)).count()
}

/// A journal that holds or fails the append of an interrupt.
fn at_interrupt(
    memory: &Arc<MemoryJournal>,
    fault: impl Fn() -> Fault + Send + Sync + 'static,
) -> Arc<FaultyJournal> {
    FaultyJournal::new(memory, move |_, events| events.iter().any(is_interrupt).then(&fault))
}

/// A tool named `hang` that is held at the gate returned, and then runs until it is stopped.
fn hang() -> (Arc<dyn DynTool>, Arc<Gate>) {
    let started = Gate::new();
    let held = started.clone();
    let hang = tool("hang", move |_, _| {
        let held = held.clone();
        async move {
            held.hold().await;
            std::future::pending().await
        }
        .boxed()
    });
    (hang, started)
}

/// Steps until the model answers, and returns the error of a step that fails.
fn steps() -> Arc<dyn Policy> {
    policy(|session| {
        async move {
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

/// An agent in a call that hangs.
async fn hanging(harness: &Harness) -> AgentHandle {
    let (hang, started) = hang();
    let agent = Agent::new(provider([calls("hang", &["c1"])]), steps()).tool(hang);
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    started.reached().await;
    handle
}

#[tokio::test]
async fn it_says_stopped_once_the_interrupt_is_durable() {
    let memory = Arc::new(MemoryJournal::new());
    let gate = Gate::new();
    let held = gate.clone();
    let journal = at_interrupt(&memory, move || Fault::Hold(held.clone()));
    let harness = Harness::builder(journal).build();
    let handle = hanging(&harness).await;
    let mut stop = handle.interrupt(Some(text_content("enough")));
    let mut again = handle.interrupt(Some(text_content("again")));
    soon(gate.reached()).await;
    yields().await;
    assert!(poll!(&mut stop).is_pending());
    assert!(poll!(&mut again).is_pending(), "the second is told before the first is durable");
    gate.open();
    assert_eq!(soon(stop).await.unwrap(), Interrupt::Stopped);
    assert_eq!(soon(again).await.unwrap(), Interrupt::Stopped);

    let events = common::brief(&memory.events_of(handle.id()));
    assert!(events.iter().any(|event| event.contains("enough")), "{events:?}");
    assert!(!events.iter().any(|event| event.contains("again")), "{events:?}");
    assert_eq!(interrupts(&memory, handle.id()), 1);
}

/// The process is gone as soon as the caller hears: another reads the journal as it is then.
#[tokio::test]
async fn a_resume_after_it_says_stopped_finds_the_work_stopped() {
    let memory = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(memory.clone()).build();
    let handle = hanging(&harness).await;
    assert_eq!(soon(handle.interrupt(None)).await.unwrap(), Interrupt::Stopped);
    let _ = soon(handle.join()).await;
    harness.shutdown().await;

    let resumed = Harness::builder(memory.clone()).build();
    let reads = policy(|session| {
        async move {
            assert!(session.is_interrupted());
            // Would run a call left unanswered, which hangs.
            session.dispatch(ONE).await?;
            Ok(Arc::new(Message::assistant("heeded")))
        }
        .boxed()
    });
    let (hang, _) = hang();
    let agent = Agent::new(provider([]), reads).tool(hang);
    let handle = resumed.resume(handle.id(), agent).execute().await.unwrap();
    assert_eq!(soon(handle.join()).await.unwrap().text(), "heeded");
}

#[tokio::test]
async fn dropping_it_takes_nothing_back() {
    let memory = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(memory.clone()).build();
    let handle = hanging(&harness).await;
    drop(handle.interrupt(None));
    assert!(matches!(soon(handle.join()).await, Err(Error::Interrupted)));
    assert_eq!(interrupts(&memory, handle.id()), 1);
}

#[tokio::test]
async fn it_says_already_over_for_an_agent_that_waits_for_input() {
    let memory = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(memory.clone()).build();
    let agent = Agent::new(provider([]), common::waiting());
    let handle = harness.spawn(agent).execute().await.unwrap();
    while !harness.live_agents()[0].waiting_for_input {
        yields().await;
    }
    assert_eq!(soon(handle.interrupt(None)).await.unwrap(), Interrupt::AlreadyOver);
    assert_eq!(interrupts(&memory, handle.id()), 0);
}

/// The interrupt finds the policy between two session calls, and the policy then ends the work
/// without another.
#[tokio::test]
async fn it_says_already_over_once_the_work_ends_without_a_report() {
    for finishes in [true, false] {
        let memory = Arc::new(MemoryJournal::new());
        let harness = Harness::builder(memory.clone()).build();
        let working = Gate::new();
        let held = working.clone();
        let works = policy(move |session| {
            let held = held.clone();
            async move {
                held.hold().await;
                if !finishes {
                    session.recv().await?;
                }
                Ok(Arc::new(Message::assistant("done")))
            }
            .boxed()
        });
        let agent = Agent::new(provider([]), works);
        let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
        working.reached().await;
        let mut stop = handle.interrupt(None);
        yields().await;
        assert!(poll!(&mut stop).is_pending(), "the work goes on");
        working.open();
        assert_eq!(soon(stop).await.unwrap(), Interrupt::AlreadyOver, "finishes: {finishes}");
        assert_eq!(interrupts(&memory, handle.id()), 0);
        handle.cancel();
    }
}

/// The message the policy returned is not durable yet, and a resume would go on without it.
#[tokio::test]
async fn it_says_already_over_only_once_the_finish_is_durable() {
    let memory = Arc::new(MemoryJournal::new());
    let gate = Gate::new();
    let held = gate.clone();
    let journal = FaultyJournal::new(&memory, move |_, events| {
        let finishes = events.iter().any(|e| matches!(&**e, Event::AgentFinished(_)));
        finishes.then(|| Fault::Hold(held.clone()))
    });
    let harness = Harness::builder(journal).build();
    let agent = Agent::new(provider([Step::text("done")]), steps());
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    soon(gate.reached()).await;
    let mut stop = handle.interrupt(None);
    yields().await;
    assert!(poll!(&mut stop).is_pending());
    gate.open();
    assert_eq!(soon(stop).await.unwrap(), Interrupt::AlreadyOver);
    let gone = handle.interrupt(None);
    assert_eq!(soon(gone).await.unwrap(), Interrupt::AlreadyOver, "the agent has finished");
}

#[tokio::test]
async fn it_fails_with_what_ended_the_agent_first() {
    for shuts_down in [true, false] {
        let memory = Arc::new(MemoryJournal::new());
        let harness = Harness::builder(memory.clone()).build();
        let working = Gate::new();
        let held = working.clone();
        let works = policy(move |session| {
            let held = held.clone();
            async move {
                held.hold().await;
                let request = session.build_request().await?;
                Ok(session.call(request).await?.message)
            }
            .boxed()
        });
        let agent = Agent::new(provider([Step::text("unasked")]), works);
        let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
        working.reached().await;
        let stop = handle.interrupt(None);
        let shutdown = async {
            match shuts_down {
                true => harness.shutdown().await,
                false => handle.cancel(),
            }
        };
        let opens = async {
            yields().await;
            working.open();
        };
        let (stopped, ..) = soon(async { tokio::join!(stop, shutdown, opens) }).await;
        match shuts_down {
            true => assert!(matches!(stopped, Err(Error::ShutDown)), "{stopped:?}"),
            false => assert!(matches!(stopped, Err(Error::Cancelled)), "{stopped:?}"),
        }
        assert_eq!(interrupts(&memory, handle.id()), 0);
        let late = soon(handle.interrupt(None)).await;
        assert!(late.is_err(), "the work goes on once the agent is resumed: {late:?}");
    }
}

/// Once it is durable an interrupt holds, whatever then ends the agent.
#[tokio::test]
async fn a_shutdown_does_not_take_back_an_interrupt_being_journaled() {
    let memory = Arc::new(MemoryJournal::new());
    let gate = Gate::new();
    let held = gate.clone();
    let journal = at_interrupt(&memory, move || Fault::Hold(held.clone()));
    let harness = Harness::builder(journal).build();
    let handle = hanging(&harness).await;
    let first = handle.interrupt(None);
    soon(gate.reached()).await;
    handle.cancel();
    let second = handle.interrupt(None);
    gate.open();
    assert_eq!(soon(first).await.unwrap(), Interrupt::Stopped);
    assert_eq!(soon(second).await.unwrap(), Interrupt::Stopped);
}

#[tokio::test]
async fn it_fails_with_the_journals_error_if_its_write_fails() {
    for stored in [false, true] {
        let memory = Arc::new(MemoryJournal::new());
        let fault = move || if stored { Fault::FailOnceStored } else { Fault::Fail };
        let harness = Harness::builder(at_interrupt(&memory, fault)).build();
        let handle = hanging(&harness).await;
        let (first, second) = (handle.interrupt(None), handle.interrupt(None));
        for stopped in [soon(first).await, soon(second).await, soon(handle.interrupt(None)).await] {
            assert!(matches!(stopped, Err(Error::Journal(_))), "stored: {stored}, {stopped:?}");
        }
    }
}

#[tokio::test]
async fn it_fails_with_the_error_the_policy_returned_first() {
    let harness = Harness::builder(Arc::new(MemoryJournal::new())).build();
    let working = Gate::new();
    let held = working.clone();
    let fails = policy(move |_| {
        let held = held.clone();
        async move {
            held.hold().await;
            Err(Error::Failed("of its own".into()))
        }
        .boxed()
    });
    let handle =
        harness.spawn(Agent::new(provider([]), fails)).prompt("go").execute().await.unwrap();
    working.reached().await;
    let stop = handle.interrupt(None);
    working.open();
    let stopped = soon(stop).await;
    assert!(matches!(&stopped, Err(Error::Failed(why)) if why == "of its own"), "{stopped:?}");
}

/// The policy drops the step an interrupt stopped and waits for input, so the agent rests while the
/// interrupt is still being journaled. If that write never lands, a resume goes on with the work.
#[tokio::test]
async fn it_says_already_over_only_once_the_interrupt_that_ended_the_work_is_durable() {
    for named in [false, true] {
        let memory = Arc::new(MemoryJournal::new());
        let gate = Gate::new();
        let held = gate.clone();
        let journal = at_interrupt(&memory, move || Fault::Hold(held.clone()));
        let harness = Harness::builder(journal).build();
        let (hang, started) = hang();
        let gives_up = Gate::new();
        let held = gives_up.clone();
        let drops = policy(move |session| {
            let held = held.clone();
            async move {
                let first = session.recv().await?;
                session.push(Message::user(first.text())).await?;
                let request = session.build_request().await?;
                tokio::select! {
                    _ = session.step(request, ONE) => {}
                    () = held.hold() => {}
                }
                session.recv().await?;
                Ok(Arc::new(Message::assistant("done")))
            }
            .boxed()
        });
        let agent = Agent::new(provider([calls("hang", &["c1"])]), drops).tool(hang);
        let handle = harness.spawn(agent).execute().await.unwrap();
        let first = harness.endpoint().send(handle.id(), text_content("go")).unwrap();
        started.reached().await;
        let stop = handle.interrupt(None);
        soon(gate.reached()).await;
        gives_up.open();
        while !harness.live_agents()[0].waiting_for_input {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        let mut again = match named {
            true => handle.interrupt_delivery(first, None),
            false => handle.interrupt(None),
        };
        yields().await;
        assert!(poll!(&mut again).is_pending(), "named: {named}");
        gate.open();
        assert_eq!(soon(stop).await.unwrap(), Interrupt::Stopped);
        assert_eq!(soon(again).await.unwrap(), Interrupt::AlreadyOver, "named: {named}");
        handle.cancel();
    }
}

#[tokio::test]
async fn one_for_a_delivery_waits_until_the_agent_receives_it() {
    let memory = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(memory.clone()).build();
    let working = Gate::new();
    let held = working.clone();
    let serves = policy(move |session| {
        let held = held.clone();
        async move {
            held.hold().await;
            session.recv().await?;
            let request = session.build_request().await?;
            Ok(session.call(request).await?.message)
        }
        .boxed()
    });
    let agent = Agent::new(provider([Step::text("unasked")]), serves);
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    working.reached().await;
    let delivery = harness.endpoint().send(handle.id(), text_content("more")).unwrap();
    let mut stop = handle.interrupt_delivery(delivery, None);
    let mut again = handle.interrupt_delivery(delivery, None);
    yields().await;
    assert!(poll!(&mut stop).is_pending() && poll!(&mut again).is_pending());
    working.open();
    assert_eq!(soon(stop).await.unwrap(), Interrupt::Stopped);
    assert_eq!(soon(again).await.unwrap(), Interrupt::Stopped);
    assert_eq!(interrupts(&memory, handle.id()), 1);
}

/// The journal may hold the input that follows an interrupt although its write failed, and a resume
/// then goes on with that.
#[tokio::test]
async fn an_earlier_interrupt_does_not_answer_for_input_whose_write_failed() {
    let memory = Arc::new(MemoryJournal::new());
    let journal = FaultyJournal::new(&memory, |_, events| {
        let goes_on = common::brief(events).iter().any(|event| event.contains("go on"));
        goes_on.then_some(Fault::FailOnceStored)
    });
    let harness = Harness::builder(journal).build();
    let (hang, started) = hang();
    let goes_on = policy(|session| {
        async move {
            let request = session.build_request().await?;
            assert!(matches!(session.step(request, ONE).await, Err(Error::Interrupted)));
            session.push(Message::user("go on")).await?;
            unreachable!("the write fails")
        }
        .boxed()
    });
    let agent = Agent::new(provider([calls("hang", &["c1"])]), goes_on).tool(hang);
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    started.reached().await;
    assert_eq!(soon(handle.interrupt(None)).await.unwrap(), Interrupt::Stopped);
    let _ = soon(handle.join()).await;
    let stopped = soon(handle.interrupt(None)).await;
    assert!(matches!(stopped, Err(Error::Journal(_))), "{stopped:?}");
}

/// A tool named `hang`, whose recovery of a call is held.
struct Recovers(Arc<Gate>);

#[async_trait]
impl DynTool for Recovers {
    fn spec(&self) -> ToolSpec {
        let input_schema = json!({"type": "object"});
        ToolSpec { name: "hang".into(), description: "Hangs.".into(), input_schema }
    }

    fn output_schema(&self) -> Value {
        json!({})
    }

    async fn invoke(&self, _: Value, _: Cx) -> Result<ToolValue, ToolError> {
        unreachable!("no model calls it")
    }

    async fn recover(&self, _: UnansweredCall) -> Option<Result<ToolValue, ToolError>> {
        self.0.hold().await;
        None
    }
}

/// The resume never comes to run, so nobody has a handle whose join would say why.
#[tokio::test]
async fn it_says_what_ended_an_agent_that_was_still_being_resumed() {
    for ends in ["write", "shutdown", "drop"] {
        let memory = Arc::new(MemoryJournal::new());
        let crashed = Arc::new(MemoryJournal::new());
        let first = Harness::builder(crashed.clone()).build();
        let id = hanging(&first).await.id();
        memory.append(&crashed.events_of(id)).await.unwrap();
        first.shutdown().await;

        let gate = Gate::new();
        let held = gate.clone();
        let journal = FaultyJournal::new(&memory, move |_, events| {
            let fault = if ends == "write" { Fault::Fail } else { Fault::Hold(held.clone()) };
            common::starts(events).then_some(fault)
        });
        let harness = Harness::builder(journal).build();
        let recovering = Gate::new();
        let agent = Agent::new(provider([]), steps()).tool(Arc::new(Recovers(recovering.clone())));
        let mut resume = Box::pin(harness.resume(id, agent).execute());
        soon(async {
            tokio::select! {
                _ = &mut resume => panic!("its call is being recovered"),
                () = recovering.reached() => {}
            }
        })
        .await;
        let stop = harness.endpoint().interrupt(id, None);
        let stopped = match ends {
            "write" => {
                recovering.open();
                assert!(soon(resume).await.is_err());
                soon(stop).await
            }
            "shutdown" => {
                let (stopped, resumed, ()) =
                    soon(async { tokio::join!(stop, resume, harness.shutdown()) }).await;
                assert!(matches!(resumed, Err(Error::ShutDown)));
                stopped
            }
            _ => {
                drop(resume);
                soon(stop).await
            }
        };
        let right = match ends {
            "write" => matches!(stopped, Err(Error::Journal(_))),
            "shutdown" => matches!(stopped, Err(Error::ShutDown)),
            _ => matches!(stopped, Err(Error::Cancelled)),
        };
        assert!(right, "{ends}: {stopped:?}");
    }
}
