//! Property test: whatever a policy drops, however its journal fails and whenever it is stopped, a
//! harness leaves a good state. The journal replays to the live history, which is valid provider
//! input; every agent that started has finished once, last, or can be resumed; nothing is left
//! running or waiting; and a subscriber has seen each agent's durable events in journal order.
//!
//! Each case runs on its own current-thread Tokio runtime with paused time, so it replays exactly.

mod common;

use std::collections::BTreeMap;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering::SeqCst;
use std::time::Duration;

use common::Compacts;
use common::Fault;
use common::FaultyJournal;
use common::Gate;
use common::ONE;
use common::OPERATIONS;
use common::brief;
use common::brief_history;
use common::calls;
use common::operate;
use common::policy;
use common::provider;
use common::tool;
use common::yields;
use futures::FutureExt;
use harness_core::Agent;
use harness_core::AgentId;
use harness_core::CancelCause;
use harness_core::DynTool;
use harness_core::Error;
use harness_core::Event;
use harness_core::Harness;
use harness_core::Lifetime;
use harness_core::Message;
use harness_core::ToolValue;
use harness_core::text_content;
use harness_testing::MemoryJournal;
use harness_testing::Step;
use harness_testing::check_tool_pairing;
use hegel::TestCase;
use hegel::generators as gs;

#[derive(Clone, Copy, Debug)]
enum Act {
    Interrupt {
        note: bool,
    },
    Cancel,
    ShutDown,
    CloseInbox,
    Send,
    /// Ask the agent for a reply, and wait for the end of that.
    Request,
}

#[derive(Clone, Copy, Debug)]
enum Trouble {
    Fail,
    FailOnceStored,
    /// It is held until some time after it was asked for.
    Slow,
}

/// What a sub-agent's life is tied to, and whether whoever starts it waits for it.
#[derive(Clone, Copy, Debug)]
struct Sub {
    lifetime: Lifetime,
    joined: bool,
}

#[derive(Clone, Debug)]
struct Plan {
    /// Each operation of the policy, and after how many polls it is dropped.
    operations: Vec<(&'static str, usize)>,
    /// How many calls each reply of the model makes.
    replies: Vec<usize>,
    /// Which appends of the whole run go wrong.
    troubles: BTreeMap<usize, Trouble>,
    /// What others do, and at which millisecond.
    acts: Vec<(u64, Act)>,
    sub: Option<Sub>,
    /// The policy goes on after an error rather than return it.
    ignores_errors: bool,
}

fn below(tc: &TestCase, end: usize) -> usize {
    tc.draw(gs::integers::<usize>().min_value(0).max_value(end - 1))
}

fn draw_plan(tc: &TestCase) -> Plan {
    let operations = (0..1 + below(tc, 6))
        .map(|_| {
            // Many drops come early, where most awaits are.
            let polls = if tc.draw(gs::booleans()) { 1000 } else { below(tc, 24) };
            (OPERATIONS[below(tc, OPERATIONS.len())], polls)
        })
        .collect();
    let replies = (0..8).map(|_| below(tc, 4)).collect();
    let troubles = (0..below(tc, 3))
        .map(|_| {
            let trouble = [Trouble::Fail, Trouble::FailOnceStored, Trouble::Slow, Trouble::Slow];
            (1 + below(tc, 16), trouble[below(tc, 4)])
        })
        .collect();
    let acts = (0..below(tc, 4))
        .map(|_| {
            let act = match below(tc, 9) {
                0 | 1 => Act::Interrupt { note: true },
                2 => Act::Interrupt { note: false },
                3 => Act::Cancel,
                4 => Act::ShutDown,
                5 => Act::CloseInbox,
                6 => Act::Request,
                _ => Act::Send,
            };
            (below(tc, 8) as u64, act)
        })
        .collect();
    let sub = tc.draw(gs::booleans()).then(|| Sub {
        lifetime: [Lifetime::Call, Lifetime::Agent, Lifetime::Detached][below(tc, 3)],
        joined: tc.draw(gs::booleans()),
    });
    Plan { operations, replies, troubles, acts, sub, ignores_errors: tc.draw(gs::booleans()) }
}

/// Runs for a few milliseconds, or starts a sub-agent that does.
fn worker(sub: Option<Sub>) -> Arc<dyn DynTool> {
    tool("ok", move |_, cx| {
        async move {
            if let Some(Sub { lifetime, joined }) = sub {
                let steps = [Step::text("done").after(tokio::time::sleep(millis(2)))];
                let child = common::looping(steps);
                let child = cx.spawn(child, lifetime).prompt("sub").execute().await?;
                if joined {
                    child.join().await?;
                }
            } else {
                cx.sleep(millis(1)).await;
            }
            Ok(ToolValue::text("ok"))
        }
        .boxed()
    })
}

fn millis(n: u64) -> Duration {
    Duration::from_millis(n)
}

fn agent(plan: &Plan) -> Agent {
    let ids = Arc::new(AtomicUsize::new(0));
    let steps = plan.replies.iter().map(|&uses| {
        let ids: Vec<String> =
            (0..uses).map(|_| format!("c{}", ids.fetch_add(1, SeqCst))).collect();
        match ids.len() {
            0 => Step::text("reply"),
            _ => calls("ok", &ids.iter().map(String::as_str).collect::<Vec<_>>()),
        }
    });
    let (operations, ignores_errors) = (plan.operations.clone(), plan.ignores_errors);
    let run = policy(move |session| {
        let operations = operations.clone();
        async move {
            for (operation, polls) in operations {
                // Nothing may come, so a wait for input ends itself.
                let wait = session.cx().sleep(millis(20));
                let ended = tokio::select! {
                    ended = operate(session, operation, polls) => ended,
                    () = wait => Ok(false),
                };
                let ended = match ended {
                    Err(Error::UnansweredToolUses(_)) => session.dispatch(ONE).await,
                    ended => ended.map(drop),
                };
                match ended {
                    Err(error) if !ignores_errors => return Err(error),
                    _ => yields().await,
                }
            }
            Ok(Arc::new(Message::assistant("done")))
        }
        .boxed()
    });
    Agent::new(provider(steps), run)
        .tool(worker(plan.sub))
        .layer_context(Arc::new(Compacts::new(true)))
}

/// What the runtime told of `agent`, checked against what `journal` holds of it.
async fn check_agent(plan: &Plan, journal: &MemoryJournal, seen: &[Arc<Event>], agent: AgentId) {
    let events = journal.events_of(agent);
    let all = brief(&events);
    let finishes = all.iter().filter(|event| event.starts_with("finished")).count();
    assert!(finishes <= 1, "{all:?}");
    let failed = plan.troubles.values().any(|trouble| !matches!(trouble, Trouble::Slow));
    let finished = all.last().is_some_and(|event| event.starts_with("finished"));
    assert!(finished || failed, "left open: {all:?}");
    let history = common::journaled(journal, agent).await;
    // After a failed write nothing but the finish is journaled: a resume answers the calls.
    if !failed {
        check_tool_pairing(&history).unwrap_or_else(|why| panic!("{why}: {all:?}"));
    }

    let of_agent: Vec<_> =
        seen.iter().filter(|event| event.agent() == Some(agent)).cloned().collect();
    let seen = brief(&of_agent);
    if failed {
        // An append that failed may be stored, and is then not reported.
        let mut stored = all.iter();
        assert!(seen.iter().all(|event| stored.any(|s| s == event)), "{seen:?} of {all:?}");
    } else {
        assert_eq!(seen, all);
    }

    let stops: Vec<CancelCause> = plan
        .acts
        .iter()
        .filter_map(|(_, act)| match act {
            Act::Cancel => Some(CancelCause::Cancelled),
            Act::ShutDown => Some(CancelCause::ShutDown),
            _ => None,
        })
        .collect();
    let root = matches!(&*events[0], Event::AgentSpawned(s) if s.lineage.parent().is_none());
    if let Event::AgentFinished(finish) = &**events.last().unwrap()
        && let Some(cause) = finish.cancel_cause
        && root
    {
        assert!(stops.contains(&cause), "{cause:?} came from nobody: {all:?}");
    }
}

async fn run_case(plan: Plan) {
    let memory = Arc::new(MemoryJournal::new());
    let troubles = plan.troubles.clone();
    let journal = FaultyJournal::new(&memory, move |append, _| {
        Some(match troubles.get(&append)? {
            Trouble::Fail => Fault::Fail,
            Trouble::FailOnceStored => Fault::FailOnceStored,
            Trouble::Slow => {
                let gate = Gate::new();
                let open = gate.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(millis(3)).await;
                    open.open();
                });
                Fault::HoldOnceStored(gate)
            }
        })
    });
    let harness = Harness::builder(journal).build();
    let mut events = harness.subscribe(NonZeroUsize::new(10_000).unwrap());
    let spawned = harness.spawn(agent(&plan)).prompt("go").execute().await;
    let handle = spawned.ok();
    if let Some(handle) = &handle {
        let endpoint = harness.endpoint();
        let act = |(at, act): (u64, Act)| {
            let (harness, endpoint) = (&harness, &endpoint);
            async move {
                tokio::time::sleep(millis(at)).await;
                match act {
                    Act::Interrupt { note } => {
                        handle.interrupt(note.then(|| text_content("note"))).unwrap();
                    }
                    Act::Cancel => handle.cancel(),
                    Act::ShutDown => harness.shutdown().await,
                    Act::CloseInbox => handle.close_inbox(),
                    Act::Send => _ = endpoint.send(handle.id(), text_content("hello")),
                    Act::Request => {
                        let content = text_content("hello?");
                        let asked = endpoint.request(handle.id(), content, Duration::MAX).await;
                        assert!(asked.is_err(), "the policy never replies");
                    }
                }
            }
        };
        let acts = futures::future::join_all(plan.acts.iter().copied().map(act));
        let _ = futures::join!(handle.join(), acts);
    }
    harness.shutdown().await;
    assert!(harness.live_agents().is_empty());

    let mut seen = Vec::new();
    while let Ok(event) = events.recv().await {
        seen.push(event);
    }
    let mut agents = Vec::new();
    for agent in memory.records().iter().filter_map(|record| record.event.agent()) {
        if !agents.contains(&agent) {
            agents.push(agent);
        }
    }
    for &agent in &agents {
        check_agent(&plan, &memory, &seen, agent).await;
    }
    if let Some(handle) = &handle {
        let live = handle.snapshot();
        let journaled = common::journaled(&memory, handle.id()).await;
        let (live, journaled) = (brief_history(&live.history), brief_history(&journaled));
        let failed = plan.troubles.values().any(|t| matches!(t, Trouble::FailOnceStored));
        // What that append stored, the agent does not count on.
        assert!(failed || live == journaled, "{live:?} {journaled:?}");
    }

    // Whatever became of them, they can be resumed, once each.
    let harness = Harness::builder(memory.clone()).build();
    for agent in agents {
        let resumed = harness.resume(agent, common::looping([Step::text("again")])).prompt("more");
        let handle = resumed.execute().await.expect("it can be resumed");
        assert_eq!(handle.join().await.unwrap().text(), "again");
        let journaled = common::journaled(&memory, agent).await;
        check_tool_pairing(&journaled).unwrap();
        assert_eq!(brief_history(&journaled), brief_history(&handle.snapshot().history));
        assert_eq!(brief(&memory.events_of(agent)).last().unwrap(), "finished");
    }
    harness.shutdown().await;
}

#[hegel::test(test_cases = 500)]
fn a_harness_leaves_a_good_state(tc: TestCase) {
    let plan = draw_plan(&tc);
    tc.note(&format!("{plan:#?}"));
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .unwrap();
    rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(3600), run_case(plan))
            .await
            .expect("nothing waits forever");
    });
}
