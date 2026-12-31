//! Tool calls parked while they wait for something outside the agent.

mod common;

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering::SeqCst;

use async_trait::async_trait;
use common::Fault;
use common::FaultyJournal;
use common::Gate;
use common::ONE;
use common::brief;
use common::brief_history;
use common::calls;
use common::check_settled;
use common::drop_after;
use common::policy;
use common::provider;
use common::tool;
use futures::FutureExt;
use harness_core::Agent;
use harness_core::AgentHandle;
use harness_core::AgentId;
use harness_core::Block;
use harness_core::DynTool;
use harness_core::Error;
use harness_core::Event;
use harness_core::Harness;
use harness_core::Message;
use harness_core::Outcome;
use harness_core::Policy;
use harness_core::Result;
use harness_core::Role;
use harness_core::StopReason;
use harness_core::Thinking;
use harness_core::ToolSet;
use harness_core::ToolValue;
use harness_core::Usage;
use harness_core::middleware::ContextUpdate;
use harness_core::middleware::ContextUpdateReq;
use harness_core::middleware::Middleware;
use harness_core::middleware::Next;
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

/// Resume the agent of `run` to follow `policy` with the instructions `be brief`, its call
/// approved. The journal holds the first context checkpoint at `gate`. Returns how many were made.
async fn reinstructed(run: &Parked, gate: &Arc<Gate>, policy: Arc<dyn Policy>) -> usize {
    run.harness.shutdown().await;
    let (held, first) = (gate.clone(), AtomicBool::new(true));
    let faulty = FaultyJournal::new(&run.journal, move |_, events: &[Arc<Event>]| {
        let holds = events[0].tag() == "context_checkpoint" && first.swap(false, SeqCst);
        holds.then(|| Fault::Hold(held.clone()))
    });
    let harness = Harness::builder(faulty).build();
    run.approved.add_permits(1);
    let agent = Agent::new(provider([]), policy)
        .tool(guarded(&run.state, &run.approved))
        .layer_context(Arc::new(FailsOnDemand))
        .instructions("be brief")
        .keep_parked_calls();
    let id = run.handle.id();
    let handle = harness.resume(id, agent).execute().await.unwrap();
    handle.join().await.unwrap();
    check_settled(&harness, &run.journal).await;
    let events = brief(&run.journal.events_of(id));
    events.iter().filter(|event| *event == "context_checkpoint").count()
}

/// Fails a context update while the history ends in the message `fail`.
struct FailsOnDemand;

#[async_trait]
impl Middleware<ContextUpdate> for FailsOnDemand {
    async fn handle(
        &self,
        input: ContextUpdateReq,
        next: Next<ContextUpdate>,
    ) -> Result<Vec<Arc<Message>>> {
        if input.history.last().is_some_and(|message| message.text() == "fail") {
            return Err(Error::Failed("asked to".into()));
        }
        next.run(input).await
    }
}

/// The request that applies the instructions is dropped while the journal holds its checkpoint,
/// which still takes effect. The reply appended after it keeps its reasoning.
#[tokio::test]
async fn instructions_that_waited_for_a_parked_call_are_applied_once() {
    let (run, gate) = (parked(true).await, Gate::new());
    let opens = gate.clone();
    let goes_on = policy(move |session| {
        let gate = opens.clone();
        async move {
            session.dispatch(ONE).await?;
            assert!(drop_after(20, session.build_request()).await.is_none());
            gate.open();
            let thinking =
                Thinking { text: "hm".into(), signature: Some("sig".into()), ..Default::default() };
            let content = vec![thinking.into(), Block::text("one")];
            let reply = Arc::new(Message::new(Role::Assistant, content));
            let outcome = Outcome::new(reply.clone(), StopReason::EndTurn, Usage::default());
            session.append_reply(outcome).await?;
            assert_eq!(session.history()[0].text(), "be brief");
            session.build_request().await?;
            assert_eq!(session.history().last(), Some(&reply), "it lost its reasoning");
            Ok(reply)
        }
        .boxed()
    });
    assert_eq!(reinstructed(&run, &gate, goes_on).await, 1);
}

#[tokio::test]
async fn a_policys_own_instructions_outlast_those_a_dropped_request_applied() {
    let (run, gate) = (parked(true).await, Gate::new());
    let opens = gate.clone();
    let goes_on = policy(move |session| {
        let gate = opens.clone();
        async move {
            session.dispatch(ONE).await?;
            assert!(drop_after(20, session.build_request()).await.is_none());
            gate.open();
            session.push(Message::user("more")).await?;
            let mut history = session.history().to_vec();
            assert_eq!(history[0].text(), "be brief");
            history[0] = Arc::new(Message::system("the policy's own"));
            session.checkpoint_context(history).await?;
            let request = session.build_request().await?;
            assert_eq!(request.messages[0].text(), "the policy's own");
            Ok(Arc::new(Message::assistant("done")))
        }
        .boxed()
    });
    assert_eq!(reinstructed(&run, &gate, goes_on).await, 2);
}

#[tokio::test]
async fn instructions_that_waited_for_a_parked_call_outlast_a_failed_request() {
    let (run, gate) = (parked(true).await, Gate::new());
    gate.open();
    let goes_on = policy(|session| {
        async move {
            session.dispatch(ONE).await?;
            session.push(Message::user("fail")).await?;
            assert!(matches!(session.build_request().await, Err(Error::Failed(_))));
            assert_eq!(session.history()[0].text(), "go");
            session.push(Message::user("more")).await?;
            assert_eq!(session.build_request().await?.messages[0].text(), "be brief");
            Ok(Arc::new(Message::assistant("done")))
        }
        .boxed()
    });
    assert_eq!(reinstructed(&run, &gate, goes_on).await, 1);
}

/// The policy put the instructions there itself, so the first request that would apply them changes
/// nothing. They are not applied again over what the policy puts there later.
#[tokio::test]
async fn a_policys_own_instructions_outlast_those_a_request_found_in_place() {
    let (run, gate) = (parked(true).await, Gate::new());
    gate.open();
    let goes_on = policy(|session| {
        async move {
            session.dispatch(ONE).await?;
            let instructed = |text: &str, history: &[Arc<Message>]| {
                let system = Arc::new(Message::system(text));
                std::iter::once(system).chain(history.iter().cloned()).collect::<Vec<_>>()
            };
            let bare = session.history().to_vec();
            session.checkpoint_context(instructed("be brief", &bare)).await?;
            session.build_request().await?;
            session.checkpoint_context(instructed("the policy's own", &bare)).await?;
            let request = session.build_request().await?;
            assert_eq!(request.messages[0].text(), "the policy's own");
            Ok(Arc::new(Message::assistant("done")))
        }
        .boxed()
    });
    assert_eq!(reinstructed(&run, &gate, goes_on).await, 2);
}

/// `Cx::parked` fails in a call made with `invoke_tool`, also by a call that may park itself.
#[tokio::test]
async fn a_call_that_a_tool_makes_cannot_park() {
    let harness = Harness::builder(Arc::new(MemoryJournal::new())).build();
    let outer = tool("outer", |_, cx| {
        async move {
            let parks = tool("parks", |_, cx| {
                async move {
                    let parked = cx.parked(async {}).await;
                    assert!(matches!(parked, Err(Error::Failed(_))), "{parked:?}");
                    Ok(ToolValue::text("refused"))
                }
                .boxed()
            });
            let tools = Arc::new(ToolSet::new(vec![parks]).unwrap());
            let nested = cx.invoke_tool(tools, "parks", serde_json::json!({})).await?;
            cx.parked(async {}).await?;
            Ok(nested)
        }
        .boxed()
    });
    let agent = Agent::new(provider([calls("outer", &["a"]), Step::text("done")]), resuming())
        .tool(outer)
        .keep_parked_calls();
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    handle.join().await.unwrap();
    let history = brief_history(&handle.snapshot().history);
    assert!(history.contains(&r#"tool a="refused""#.to_string()), "{history:?}");
    harness.shutdown().await;
}

/// The policy drops its dispatch, and returns before the call has ended or after it.
#[tokio::test]
async fn a_dropped_dispatch_answers_a_parked_call_whenever_the_policy_returns() {
    for yields in [0, 1, 20] {
        let journal = Arc::new(MemoryJournal::new());
        let harness = Harness::builder(journal.clone()).build();
        let gives_up = policy(move |session| {
            async move {
                let request = session.build_request().await?;
                session.call(request).await?;
                assert!(drop_after(20, session.dispatch(ONE)).await.is_none());
                for _ in 0..yields {
                    tokio::task::yield_now().await;
                }
                Ok(Arc::new(Message::assistant("gave up")))
            }
            .boxed()
        });
        let agent = Agent::new(provider([calls("guarded", &["a"])]), gives_up)
            .tool(guarded(&Arc::default(), &Arc::new(Semaphore::new(0))))
            .keep_parked_calls();
        let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
        handle.join().await.unwrap();
        let events = brief(&journal.events_of(handle.id()));
        assert!(events.contains(&"tool_call_parked".into()), "{events:?}");
        assert!(events.contains(&r#"tool a="cancelled""#.into()), "{yields}: {events:?}");
        check_settled(&harness, &journal).await;
    }
}

/// One operation is dropped, after any number of polls, and the policy goes on to the next rather
/// than ask again. Only a reply from before the instructions were applied loses its reasoning.
#[tokio::test]
async fn instructions_are_applied_once_whichever_operation_is_dropped() {
    for (dropped, polls) in (0..6).flat_map(|dropped| (0..8).map(move |polls| (dropped, polls))) {
        let (run, gate) = (parked(true).await, Gate::new());
        gate.open();
        let goes_on = policy(move |session| {
            async move {
                let polls = |at| if at == dropped { polls } else { usize::MAX };
                session.dispatch(ONE).await?;
                for turn in 0..3 {
                    let request = session.build_request();
                    drop_after(polls(2 * turn), request).await.transpose()?;
                    let thinking = Thinking {
                        text: "hm".into(),
                        signature: Some("sig".into()),
                        ..Default::default()
                    };
                    let content = vec![thinking.into(), Block::text("reply")];
                    let reply = Arc::new(Message::new(Role::Assistant, content));
                    let outcome = Outcome::new(reply, StopReason::EndTurn, Usage::default());
                    let append = session.append_reply(outcome);
                    drop_after(polls(2 * turn + 1), append).await.transpose()?;
                }
                session.build_request().await?;
                let history = session.history();
                assert_eq!(history[0].text(), "be brief");
                let bare = history.iter().filter(|m| m.text() == "reply" && m.content.len() == 1);
                assert!(bare.count() <= usize::from(dropped == 0), "{history:?}");
                Ok(Arc::new(Message::assistant("done")))
            }
            .boxed()
        });
        let checkpoints = reinstructed(&run, &gate, goes_on).await;
        assert_eq!(checkpoints, 1, "operation {dropped} dropped after {polls} polls");
    }
}

/// Each resume brings other instructions, which wait for the call. Until it is answered the policy
/// can sample, and nothing that changes the history is taken.
#[tokio::test]
async fn a_call_stays_parked_through_run_after_run() {
    let run = parked(true).await;
    run.harness.shutdown().await;
    let id = run.handle.id();
    let used = |input_tokens| Usage { input_tokens, ..Usage::default() };
    let looks_first = policy(|session| {
        async move {
            assert_eq!(session.restored_len(), 2);
            assert_eq!((session.cx().turn(), session.history().len()), (1, 2));
            let reply = session.last_reply().expect("it was restored").outcome.clone();
            assert_eq!(reply.stop, StopReason::ToolUse);
            let request = harness_core::ModelRequest {
                messages: vec![Arc::new(Message::user("aside"))],
                tools: Vec::new(),
                params: Default::default(),
            };
            let sampled = session.sample(request).await?;
            for refused in [
                session.append_reply(sampled).await,
                session.checkpoint_context(Vec::new()).await,
                session.build_request().await.map(drop),
                session.push(Message::user("more")).await,
            ] {
                assert!(matches!(refused, Err(Error::UnansweredToolUses(_))), "{refused:?}");
            }
            session.dispatch(ONE).await?;
            assert_eq!(session.tool_results(&reply).len(), 1);
            let request = session.build_request().await?;
            Ok(session.call(request).await?.message)
        }
        .boxed()
    });
    for (run_number, instructions) in [(2, "be brief"), (3, "be verbose"), (4, "be exact")] {
        if run_number == 4 {
            run.approved.add_permits(1);
        }
        let harness = Harness::builder(run.journal.clone()).build();
        let steps = [Step::text("aside").usage(used(5)), Step::text("done").usage(used(7))];
        let agent = Agent::new(provider(steps), looks_first.clone())
            .tool(guarded(&run.state, &run.approved))
            .instructions(instructions)
            .keep_parked_calls();
        let handle = harness.resume(id, agent).execute().await.unwrap();
        while run.state.started.load(SeqCst) < run_number {
            tokio::task::yield_now().await;
        }
        if run_number < 4 {
            assert!(!run.state.acted.load(SeqCst));
            harness.shutdown().await;
            assert!(matches!(handle.join().await, Err(Error::ShutDown)));
            assert_eq!(handle.usage().tokens, used(5));
            continue;
        }
        assert_eq!(handle.join().await.unwrap().text(), "done");
        check_settled(&harness, &run.journal).await;
        assert_eq!(
            common::brief_history(&handle.snapshot().history),
            [
                r#"system "be exact""#,
                r#"user "go""#,
                "assistant calls a",
                r#"tool a="acted""#,
                r#"assistant "done""#
            ]
        );
    }
    let events = run.journal.events_of(id);
    let count = |tag: &str| events.iter().filter(|event| event.tag() == tag).count();
    assert_eq!((count("tool_call_parked"), count("tool_call_unparked")), (1, 1));
    assert_eq!(count("context_checkpoint"), 1, "only the last instructions were applied");
    let records = run.journal.records().into_iter();
    let usage = harness_core::usage(records.filter(|record| record.event.agent() == Some(id)));
    assert_eq!((usage.model_calls, usage.tokens), (5, used(3 * 5 + 7)));
}
