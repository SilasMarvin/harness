//! Nothing gets into a history that would make it invalid provider input, and so refused by a
//! resume or a later checkpoint.

mod common;

use std::sync::Arc;
use std::sync::Mutex;

use async_trait::async_trait;
use common::Fault;
use common::FaultyJournal;
use common::Gate;
use common::brief;
use common::brief_history;
use common::check_settled;
use common::looping;
use common::ok_tool;
use common::policy;
use common::provider;
use futures::FutureExt;
use harness_core::Agent;
use harness_core::Block;
use harness_core::Error;
use harness_core::Event;
use harness_core::Events;
use harness_core::Harness;
use harness_core::Message;
use harness_core::Outcome;
use harness_core::Result;
use harness_core::Role;
use harness_core::StopReason;
use harness_core::ToolResult;
use harness_core::ToolUse;
use harness_core::Usage;
use harness_core::event::CustomEvent;
use harness_core::event::MessageAppended;
use harness_core::middleware::Middleware;
use harness_core::middleware::ModelCall;
use harness_core::middleware::ModelCallReq;
use harness_core::middleware::Next;
use harness_core::text_content;
use harness_testing::MemoryJournal;
use harness_testing::Step;
use serde_json::json;

/// Answers every model call with one message.
struct Answers(Message);

#[async_trait]
impl Middleware<ModelCall> for Answers {
    async fn handle(&self, _: ModelCallReq, _: Next<ModelCall>) -> Result<Outcome> {
        let message = Arc::new(self.0.clone());
        Ok(Outcome::new(message, StopReason::EndTurn, Usage::default()))
    }
}

fn tool_use(id: &str) -> Block {
    ToolUse { id: id.into(), name: "ok".into(), input: json!({}) }.into()
}

fn result(id: &str) -> ToolResult {
    ToolResult { id: id.into(), content: text_content("ok"), is_error: false, error_kind: None }
}

fn harness() -> (Harness, Arc<MemoryJournal>) {
    let journal = Arc::new(MemoryJournal::new());
    (Harness::builder(journal.clone()).build(), journal)
}

#[tokio::test]
async fn a_reply_that_breaks_a_rule_fails_its_call_before_anything_is_journaled() {
    let replies = [
        (
            "two calls with one id",
            Message::new(Role::Assistant, vec![tool_use("a"), tool_use("a")]),
        ),
        ("another role", Message::user("cached")),
        ("a tool result", Message::tool_results(vec![result("a")])),
        ("a result in a reply", {
            Message::new(Role::Assistant, Message::tool_results(vec![result("a")]).content)
        }),
    ];
    for (what, reply) in replies {
        let (harness, journal) = harness();
        let agent = looping([]).tool(ok_tool()).layer_model(Arc::new(Answers(reply)));
        let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
        let error = handle.join().await.expect_err(what);
        assert!(error.to_string().contains("invalid model reply"), "{what}: {error:?}");
        assert!(matches!(error, Error::Failed(_)), "{what}: {error:?}");
        let events = brief(&journal.events_of(handle.id()));
        assert_eq!(events, ["agent_spawned", r#"user "go""#, "finished"], "{what}");
        // Changed instructions make a resume check the whole history again.
        for instructions in ["one", "two"] {
            let agent = looping([Step::text("fine")]).instructions(instructions);
            let resumed = harness.resume(handle.id(), agent).prompt("more").execute().await;
            assert_eq!(resumed.expect(what).join().await.unwrap().text(), "fine");
        }
        check_settled(&harness, &journal).await;
    }
}

/// Fails every model call.
struct Fails;

#[async_trait]
impl Middleware<ModelCall> for Fails {
    async fn handle(&self, _: ModelCallReq, _: Next<ModelCall>) -> Result<Outcome> {
        Err(Error::Failed("no model".into()))
    }
}

/// The errors of the failed model calls among the events queued in `events`.
fn failed_calls(events: &Mutex<Events>) -> Vec<String> {
    let mut events = events.lock().unwrap();
    let seen = std::iter::from_fn(|| events.try_recv().unwrap());
    seen.filter_map(|event| match &*event {
        Event::ModelCallFailed(failed) => Some(failed.error.clone()),
        _ => None,
    })
    .collect()
}

/// A subscriber that shows calls in progress learns that one is over when it is, not at the
/// agent's next write.
#[tokio::test]
async fn a_call_whose_reply_is_refused_has_failed_for_subscribers_once_it_returns() {
    let (harness, _) = harness();
    let events = Arc::new(Mutex::new(harness.subscribe(common::cap(64))));
    let calls = policy(move |session| {
        let events = events.clone();
        async move {
            let request = session.build_request().await?;
            let error = session.call(request).await.err().unwrap();
            assert_eq!(failed_calls(&events), [error.to_string()]);
            Ok(Arc::new(Message::assistant("done")))
        }
        .boxed()
    });
    let reply = Message::new(Role::Assistant, vec![tool_use("a"), tool_use("a")]);
    let agent = Agent::new(provider([]), calls).layer_model(Arc::new(Answers(reply)));
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    handle.join().await.unwrap();
}

/// The sample fails while the write of a record is in progress.
#[tokio::test]
async fn a_sample_that_fails_during_a_write_is_reported_with_its_error() {
    let twice = Message::new(Role::Assistant, vec![tool_use("a"), tool_use("a")]);
    let layers: [(Arc<dyn Middleware<ModelCall>>, bool); 2] =
        [(Arc::new(Fails), true), (Arc::new(Answers(twice)), false)];
    for (layer, at_once) in layers {
        let gate = Gate::new();
        let hold = gate.clone();
        let journal = FaultyJournal::new(&Arc::new(MemoryJournal::new()), move |_, events| {
            let marks = events.iter().any(|event| matches!(&**event, Event::Custom(_)));
            marks.then(|| Fault::Hold(hold.clone()))
        });
        let harness = Harness::builder(journal).build();
        let events = Arc::new(Mutex::new(harness.subscribe(common::cap(64))));
        let samples = policy(move |session| {
            let (events, gate) = (events.clone(), gate.clone());
            async move {
                let request = session.build_request().await?;
                let cx = session.cx().clone();
                let mut recorded = async move { cx.record(&Mark).await }.boxed();
                assert!(futures::poll!(&mut recorded).is_pending());
                gate.reached().await;
                let error = session.sample(request).await.err().unwrap();
                let mut failed = failed_calls(&events);
                gate.open();
                recorded.await?;
                if at_once {
                    assert_eq!(failed.len(), 1);
                }
                failed.extend(failed_calls(&events));
                assert_eq!(failed, [error.to_string()]);
                Ok(Arc::new(Message::assistant("done")))
            }
            .boxed()
        });
        let agent = Agent::new(provider([]), samples).layer_model(layer);
        let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
        handle.join().await.unwrap();
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Mark;

impl CustomEvent for Mark {
    const KIND: &'static str = "history_rules.mark";
}

/// A call can have the id of one answered in an earlier turn, as with a provider that numbers the
/// calls of each reply.
#[tokio::test]
async fn a_call_is_unanswered_though_an_earlier_one_with_its_id_was_answered() {
    let (harness, _) = harness();
    let calls = policy(|session| {
        async move {
            let unanswered = |session: &harness_core::Session| {
                let calls = session.unanswered_tool_uses().into_iter();
                calls.map(|call| call.id).collect::<Vec<_>>()
            };
            for _ in 0..2 {
                let request = session.build_request().await?;
                session.call(request).await?;
                assert_eq!(unanswered(session), ["a"]);
                session.dispatch(common::ONE).await?;
                assert!(unanswered(session).is_empty());
            }
            Ok(Arc::new(Message::assistant("done")))
        }
        .boxed()
    });
    let steps = [common::calls("ok", &["a"]), common::calls("ok", &["a"])];
    // Without a prompt, the first call is the first message.
    let handle = harness.spawn(Agent::new(provider(steps), calls).tool(ok_tool()));
    let handle = handle.execute().await.unwrap();
    handle.join().await.unwrap();
}

#[tokio::test]
async fn a_seed_that_breaks_a_rule_is_refused_and_journals_nothing() {
    let user = |text: &str| Message::user(text);
    let calls = |id: &str| Message::new(Role::Assistant, vec![tool_use(id)]);
    let seeds = [
        ("an earlier call is unanswered", vec![user("q"), calls("a"), user("never mind")]),
        ("a result answers nothing", vec![Message::tool_results(vec![result("a")]), user("q")]),
        ("a tool message is empty", vec![user("q"), calls("a"), Message::new(Role::Tool, vec![])]),
    ];
    for (what, seed) in seeds {
        let (harness, journal) = harness();
        let seed = || seed.iter().cloned().map(Arc::new).collect();
        let agent = || looping([Step::text("fine")]);
        let error = harness.spawn(agent()).seed(seed()).execute().await.err().expect(what);
        assert!(matches!(error, Error::InvalidSpawn(_)), "{what}: {error:?}");
        assert!(journal.records().is_empty(), "{what}");

        let handle = harness.spawn(agent()).prompt("go").execute().await.unwrap();
        handle.join().await.unwrap();
        let before = journal.records().len();
        let error = harness.resume(handle.id(), agent()).seed(seed()).execute().await.err();
        let error = error.expect(what);
        assert!(matches!(error, Error::InvalidSpawn(_)), "{what}: {error:?}");
        assert_eq!(journal.records().len(), before, "{what}");
        check_settled(&harness, &journal).await;
    }
}

#[tokio::test]
async fn a_push_that_breaks_a_rule_changes_nothing() {
    let (harness, journal) = harness();
    let policy = policy(|session| {
        async move {
            let messages = [
                Message::tool_results(vec![result("ghost")]),
                Message::new(Role::Tool, text_content("text")),
                Message::new(Role::Tool, Vec::new()),
                Message::new(Role::User, vec![tool_use("a")]),
                Message::new(Role::Assistant, vec![tool_use("a"), tool_use("a")]),
            ];
            for message in messages {
                let what = format!("{message:?}");
                let pushed = session.push(message).await;
                assert!(matches!(pushed, Err(Error::Failed(_))), "{what}: {pushed:?}");
                assert_eq!(brief_history(session.history()), [r#"user "go""#], "{what}");
            }
            Ok(Arc::new(Message::assistant("done")))
        }
        .boxed()
    });
    let agent = Agent::new(provider([]), policy);
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    handle.join().await.unwrap();
    let events = brief(&journal.events_of(handle.id()));
    assert_eq!(events, ["agent_spawned", r#"user "go""#, "finished"]);
}

#[tokio::test]
async fn a_note_that_holds_a_tool_use_is_refused_and_interrupts_nothing() {
    let (harness, journal) = harness();
    let policy = policy(|session| {
        async move {
            let cx = session.cx().clone();
            let note = Some(vec![tool_use("a")]);
            let interrupted = cx.interrupt(cx.agent_id(), note).await;
            let Err(Error::Failed(why)) = interrupted else { panic!("{interrupted:?}") };
            assert!(why.contains("invalid interrupt note"), "{why}");
            let request = session.build_request().await?;
            Ok(session.call(request).await?.message)
        }
        .boxed()
    });
    let agent = Agent::new(provider([Step::text("fine")]), policy);
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    assert_eq!(handle.join().await.unwrap().text(), "fine");
    check_settled(&harness, &journal).await;
}

/// Core forgets the ids that nothing uses. A message being written is in no history yet.
#[tokio::test]
async fn a_reply_with_many_tool_uses_is_answered_whatever_happens_as_it_is_written() {
    const CALLS: usize = 200;
    let memory = Arc::new(MemoryJournal::new());
    let gate = Gate::new();
    let held = gate.clone();
    let journal = FaultyJournal::new(&memory, move |_, events| {
        let pushed = |m: &MessageAppended| m.message.tool_uses().len() == CALLS;
        matches!(&*events[0], Event::MessageAppended(m) if pushed(m))
            .then(|| Fault::Hold(held.clone()))
    });
    let harness = Harness::builder(journal).build();
    let pushes = policy(move |session| {
        let gate = gate.clone();
        async move {
            let call = |i| ToolUse { id: format!("call-{i}"), name: "ok".into(), input: json!({}) };
            let calls = (0..CALLS).map(|i| Block::from(call(i))).collect();
            let cx = session.cx().clone();
            let other = async {
                gate.reached().await;
                assert!(cx.wait_for_delivery().now_or_never().is_none());
                gate.open();
            };
            let pushed = session.push(Message::new(Role::Assistant, calls));
            tokio::join!(pushed, other).0?;
            session.dispatch(common::ONE).await?;
            Ok(Arc::new(Message::assistant("done")))
        }
        .boxed()
    });
    let agent = Agent::new(provider([]), pushes).tool(ok_tool());
    let handle = harness.spawn(agent).execute().await.unwrap();
    handle.join().await.unwrap();
    assert_eq!(handle.snapshot().history.len(), 1 + CALLS);
    check_settled(&harness, &memory).await;
}
