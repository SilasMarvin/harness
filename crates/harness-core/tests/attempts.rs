//! What the journal says of each attempt of a model call, and what a handle counts.

mod common;

use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use common::policy;
use common::provider;
use futures::FutureExt;
use futures::stream::BoxStream;
use harness_core::Agent;
use harness_core::AgentHandle;
use harness_core::AgentId;
use harness_core::ErrorKind;
use harness_core::Event;
use harness_core::Harness;
use harness_core::Journal;
use harness_core::Message;
use harness_core::Outcome;
use harness_core::ProviderError;
use harness_core::ProviderErrorKind;
use harness_core::Record;
use harness_core::Result;
use harness_core::StopReason;
use harness_core::Usage;
use harness_core::event::CustomEvent;
use harness_core::middleware::Middleware;
use harness_core::middleware::ModelCall;
use harness_core::middleware::ModelCallReq;
use harness_core::middleware::Next;
use harness_testing::MemoryJournal;
use harness_testing::ScriptedProvider;
use harness_testing::Step;
use serde::Deserialize;
use serde::Serialize;
use serde_json::json;
use tokio::sync::Notify;

fn used(input_tokens: u64) -> Usage {
    Usage { input_tokens, output_tokens: 1, ..Usage::default() }
}

/// What the journal says of `handle`'s model calls, in order, once it has finished and after
/// checking that it says each attempt's usage once and that the handle counts the same.
async fn told(journal: &MemoryJournal, handle: &AgentHandle) -> Vec<String> {
    let _ = handle.join().await;
    let records = journal.records().into_iter().filter(|r| r.event.agent() == Some(handle.id()));
    assert_eq!(harness_core::usage(records), handle.usage());
    let events = journal.events_of(handle.id());
    assert!(matches!(**events.last().unwrap(), Event::AgentFinished(_)));
    let told = events.iter().filter_map(|event| match &**event {
        Event::ModelCallCompleted(done) => Some(format!(
            "call {} by {:?} of {:?}: {}",
            done.call, done.attempt, done.model, done.usage.input_tokens
        )),
        Event::ModelAttemptDiscarded(lost) => {
            assert_eq!(lost.model, ScriptedProvider::MODEL);
            assert_eq!(lost.error.is_some(), lost.error_kind.is_some());
            Some(format!(
                "call {} lost {}: {}{}{}",
                lost.call,
                lost.attempt,
                lost.usage.input_tokens,
                if lost.partial { "+" } else { "" },
                lost.error_kind.as_ref().map(|kind| format!(", {kind:?}")).unwrap_or_default(),
            ))
        }
        _ => None,
    });
    told.collect()
}

/// Runs one turn of an agent that asks `steps` through `layer`.
async fn run(
    steps: impl IntoIterator<Item = Step>,
    layer: impl Middleware<ModelCall> + 'static,
) -> (Vec<String>, AgentHandle) {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let agent = Agent::new(provider(steps), one_step()).layer_model(Arc::new(layer));
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    let told = told(&journal, &handle).await;
    harness.shutdown().await;
    (told, handle)
}

fn one_step() -> Arc<dyn harness_core::Policy> {
    policy(|session| {
        Box::pin(async move {
            let request = session.build_request().await?;
            Ok(session.step(request, common::ONE).await?.message)
        })
    })
}

/// Runs the rest of the chain until it replies.
struct UntilReply;

#[async_trait]
impl Middleware<ModelCall> for UntilReply {
    async fn handle(&self, req: ModelCallReq, next: Next<ModelCall>) -> Result<Outcome> {
        loop {
            if let Ok(outcome) = next.clone().run(req.clone()).await {
                return Ok(outcome);
            }
        }
    }
}

#[tokio::test]
async fn a_failed_attempt_is_recorded_with_what_it_used() {
    let refused = ProviderError::new(ProviderErrorKind::RateLimited, "slow down");
    let unreadable = ProviderError::new(ProviderErrorKind::UnreadableMedia, "damaged");
    let overloaded = ProviderError::new(ProviderErrorKind::Overloaded, "busy");
    let steps = [
        Step::provider_error(refused),
        Step::provider_error(unreadable),
        Step::provider_error(overloaded).usage(used(10)),
        Step::provider_error(ProviderError::transport("reset")),
        Step::text("ok").usage(used(100)),
    ];
    let (told, handle) = run(steps, UntilReply).await;
    assert_eq!(
        told,
        [
            "call 1 lost 1: 0, Provider(RateLimited)",
            "call 1 lost 2: 0, Provider(UnreadableMedia)",
            "call 1 lost 3: 10+, Provider(Overloaded)",
            "call 1 lost 4: 0+, Provider(Transport)",
            "call 1 by Some(5) of Some(\"scripted\"): 100",
        ]
    );
    let usage = handle.usage();
    assert_eq!((usage.model_calls, usage.partial_attempts), (1, 2));
    assert_eq!(usage.tokens.input_tokens, 110);
}

/// Runs the rest of the chain twice at a time, and returns the first reply if `first`, or one it
/// makes up.
struct Twice {
    first: bool,
}

#[async_trait]
impl Middleware<ModelCall> for Twice {
    async fn handle(&self, req: ModelCallReq, next: Next<ModelCall>) -> Result<Outcome> {
        let first = next.clone().run(req.clone()).await?;
        next.run(req).await?;
        let cached = Arc::new(Message::assistant("cached"));
        Ok(match self.first {
            true => first,
            false => Outcome::new(cached, StopReason::EndTurn, Usage::default()),
        })
    }
}

#[tokio::test]
async fn a_reply_that_a_middleware_lets_go_is_recorded() {
    let steps = || [Step::text("a").usage(used(1)), Step::text("b").usage(used(10))];
    let (told, _) = run(steps(), Twice { first: true }).await;
    assert_eq!(told, ["call 1 by Some(1) of Some(\"scripted\"): 1", "call 1 lost 2: 10"]);
    let (told, _) = run(steps(), Twice { first: false }).await;
    assert_eq!(told, ["call 1 by None of None: 0", "call 1 lost 1: 1", "call 1 lost 2: 10"]);
}

/// Runs the rest of the chain twice at once, and drops the first to run.
struct Hedges;

#[async_trait]
impl Middleware<ModelCall> for Hedges {
    async fn handle(&self, req: ModelCallReq, next: Next<ModelCall>) -> Result<Outcome> {
        let mut first = next.clone().run(req.clone()).boxed();
        assert!(futures::poll!(&mut first).is_pending());
        next.run(req).await
    }
}

#[tokio::test]
async fn an_attempt_given_up_is_recorded_with_what_it_had_used() {
    let steps =
        [Step::text("slow").usage(used(10)).stall_after(1), Step::text("fast").usage(used(1))];
    let (told, _) = run(steps, Hedges).await;
    assert_eq!(told, ["call 1 lost 1: 10+", "call 1 by Some(2) of Some(\"scripted\"): 1"]);
}

/// Keeps the reply until the call is stopped.
struct Holds(Arc<Notify>);

#[async_trait]
impl Middleware<ModelCall> for Holds {
    async fn handle(&self, req: ModelCallReq, next: Next<ModelCall>) -> Result<Outcome> {
        let _reply = next.run(req).await;
        self.0.notify_one();
        std::future::pending().await
    }
}

#[tokio::test]
async fn an_interrupted_call_records_what_it_had_used() {
    for (step, expected) in [
        (Step::text("hello").usage(used(10)).stall_after(2), "call 1 lost 1: 10+"),
        (Step::text("hello").usage(used(10)), "call 1 lost 1: 10"),
    ] {
        let journal = Arc::new(MemoryJournal::new());
        let harness = Harness::builder(journal.clone()).build();
        let mut events = harness.subscribe(common::cap(64));
        let replied = Arc::new(Notify::new());
        let agent =
            Agent::new(provider([step]), one_step()).layer_model(Arc::new(Holds(replied.clone())));
        let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
        let streamed =
            async { while !matches!(&*events.recv().await.unwrap(), Event::TextDelta(_)) {} };
        tokio::select! { () = streamed => {}, () = replied.notified() => {} }
        handle.interrupt(None).unwrap();
        assert_eq!(told(&journal, &handle).await, [expected]);
        harness.shutdown().await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_call_its_policy_drops_records_what_it_had_used() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let steps = [
        Step::text("hello").usage(used(1)).stall_after(1),
        Step::text("hello").usage(used(10)).stall_after(1),
    ];
    let times_out = policy(|session| {
        Box::pin(async move {
            let request = session.build_request().await?;
            let limit = Duration::from_secs(1);
            let sampled = tokio::time::timeout(limit, session.sample(request.clone())).await;
            assert!(sampled.is_err());
            assert!(tokio::time::timeout(limit, session.call(request)).await.is_err());
            Ok(Arc::new(Message::assistant("gave up")))
        })
    });
    let agent = Agent::new(provider(steps), times_out);
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    assert_eq!(told(&journal, &handle).await, ["call 1 lost 1: 1+", "call 2 lost 1: 10+"]);
    let turns = journal.events_of(handle.id());
    let turns = turns.iter().filter_map(|event| match &**event {
        Event::ModelAttemptDiscarded(lost) => Some(lost.turn),
        _ => None,
    });
    assert_eq!(turns.collect::<Vec<_>>(), [None, Some(1)]);
    harness.shutdown().await;
}

/// Takes a while for each append.
struct Slow(Arc<MemoryJournal>);

#[async_trait]
impl Journal for Slow {
    async fn append(&self, events: &[Arc<Event>]) -> Result<()> {
        tokio::time::sleep(Duration::from_millis(100)).await;
        self.0.append(events).await
    }

    fn load(&self, agent: AgentId) -> BoxStream<'static, Result<Record>> {
        self.0.load(agent)
    }

    fn agents(&self) -> BoxStream<'static, Result<AgentId>> {
        self.0.agents()
    }
}

#[derive(Serialize, Deserialize)]
struct Note;

impl CustomEvent for Note {
    const KIND: &'static str = "attempts.note";
}

#[tokio::test(start_paused = true)]
async fn a_refused_reply_is_recorded_though_the_agent_finishes_during_a_write() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(Arc::new(Slow(journal.clone()))).build();
    let twins = [("same", "echo", json!({})), ("same", "echo", json!({}))];
    let records_beside = policy(|session| {
        Box::pin(async move {
            let request = session.build_request().await?;
            let cx = session.cx().clone();
            let mut noted = cx.record(&Note).boxed();
            assert!(futures::poll!(&mut noted).is_pending());
            Ok(session.call(request).await?.message)
        })
    });
    let agent = Agent::new(provider([Step::tool_uses(twins).usage(used(10))]), records_beside);
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    assert_eq!(told(&journal, &handle).await, ["call 1 lost 1: 10"]);
    assert!(handle.join().await.is_err());
    harness.shutdown().await;
}

/// The rest of a call's chain and its request, kept past the call.
type Kept = Arc<Mutex<Option<(Next<ModelCall>, ModelCallReq)>>>;

/// Keeps the rest of the chain of the first call it sees.
struct Keeps(Kept);

#[async_trait]
impl Middleware<ModelCall> for Keeps {
    async fn handle(&self, req: ModelCallReq, next: Next<ModelCall>) -> Result<Outcome> {
        self.0.lock().unwrap().get_or_insert_with(|| (next.clone(), req.clone()));
        next.run(req).await
    }
}

#[tokio::test]
async fn an_attempt_made_outside_a_call_is_recorded() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let kept = Kept::default();
    let layer = Arc::new(Keeps(kept.clone()));
    let asks = common::tool("asks", move |_, cx| {
        let (next, req) = kept.lock().unwrap().take().expect("a call came first");
        Box::pin(async move {
            let reply = next.run(ModelCallReq { cx, ..req }).await?;
            Ok(harness_core::ToolValue::text(reply.message.text()))
        })
    });
    let steps = [common::calls("asks", &["a"]).usage(used(1)), Step::text("b").usage(used(10))];
    let agent = Agent::new(provider(steps), one_step()).tool(asks).layer_model(layer);
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    let told = told(&journal, &handle).await;
    assert_eq!(told, ["call 1 by Some(1) of Some(\"scripted\"): 1", "call 0 lost 1: 10"]);
    harness.shutdown().await;
}

#[test]
fn a_kind_of_error_this_build_does_not_know_reads_as_other() {
    let event: Event = serde_json::from_value(json!({
        "event": "model_attempt_discarded", "agent": harness_core::AgentId::new(), "call": 1,
        "turn": null, "attempt": 1, "model": "m", "usage": Usage::default(), "partial": false,
        "error": "e", "error_kind": {"later": 1},
    }))
    .unwrap();
    let Event::ModelAttemptDiscarded(lost) = event else { panic!("{event:?}") };
    assert_eq!(lost.error_kind, Some(ErrorKind::Other));
}
