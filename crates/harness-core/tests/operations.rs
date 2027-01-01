//! Replies made elsewhere, interrupts of one delivery, timers, values nested too deep, and what a
//! sub-agent reports when it is stopped.

mod common;

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering::SeqCst;
use std::time::Duration;

use async_trait::async_trait;
use common::FailsWith;
use common::Fault;
use common::FaultyJournal;
use common::ONE;
use common::SOON;
use common::brief;
use common::brief_history;
use common::calls;
use common::check_settled;
use common::looping;
use common::ok_tool;
use common::policy;
use common::provider;
use common::tool;
use futures::FutureExt;
use futures::StreamExt;
use futures::future::BoxFuture;
use futures::stream::BoxStream;
use harness_core::Agent;
use harness_core::AgentHandle;
use harness_core::AgentId;
use harness_core::Block;
use harness_core::CancelCause;
use harness_core::Cx;
use harness_core::DeliveryId;
use harness_core::Error;
use harness_core::Event;
use harness_core::Executor;
use harness_core::Harness;
use harness_core::Lifetime;
use harness_core::Message;
use harness_core::ModelRequest;
use harness_core::Outcome;
use harness_core::Provider;
use harness_core::ProviderError;
use harness_core::ProviderEvent;
use harness_core::Result;
use harness_core::Role;
use harness_core::Session;
use harness_core::StopReason;
use harness_core::TokioExecutor;
use harness_core::ToolError;
use harness_core::ToolSet;
use harness_core::ToolUse;
use harness_core::ToolValue;
use harness_core::Usage;
use harness_core::event::CustomEvent;
use harness_core::middleware::ContextUpdate;
use harness_core::middleware::ContextUpdateReq;
use harness_core::middleware::Middleware;
use harness_core::middleware::ModelCall;
use harness_core::middleware::ModelCallReq;
use harness_core::middleware::Next;
use harness_core::middleware::Spawn;
use harness_core::middleware::SpawnReq;
use harness_core::text_content;
use harness_testing::MemoryJournal;
use harness_testing::Step;
use serde_json::Value;
use serde_json::json;

fn harness() -> (Harness, Arc<MemoryJournal>) {
    let journal = Arc::new(MemoryJournal::new());
    (Harness::builder(journal.clone()).build(), journal)
}

fn done() -> Result<Arc<Message>> {
    Ok(Arc::new(Message::assistant("done")))
}

fn reply(ids: &[&str]) -> Outcome {
    let uses = ids
        .iter()
        .map(|id| Block::from(ToolUse { id: id.to_string(), name: "ok".into(), input: json!({}) }));
    let message = Arc::new(Message::new(Role::Assistant, uses.collect()));
    let usage = Usage { input_tokens: 3, output_tokens: 5, ..Usage::default() };
    Outcome::new(message, StopReason::ToolUse, usage)
}

#[tokio::test]
async fn an_appended_reply_leaves_what_a_call_that_returned_it_would_but_the_call() {
    let run = |appends: bool| async move {
        let (harness, journal) = harness();
        let policy = policy(move |session| {
            async move {
                if appends {
                    session.append_reply(reply(&["a"])).await?;
                } else {
                    let request = session.build_request().await?;
                    session.call(request).await?;
                }
                assert_eq!(session.cx().turn(), 1);
                assert_eq!(session.last_reply().unwrap().outcome.stop, StopReason::ToolUse);
                assert_eq!(session.unanswered_tool_uses().len(), 1);
                session.dispatch(ONE).await?;
                done()
            }
            .boxed()
        });
        let agent = Agent::new(provider([calls("ok", &["a"])]), policy).tool(ok_tool());
        let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
        handle.join().await.unwrap();
        assert_eq!(handle.usage().model_calls, 1);
        assert!(!appends || handle.usage().tokens.output_tokens == 5);
        check_settled(&harness, &journal).await;
        brief(&journal.events_of(handle.id()))
    };
    let (appended, mut called) = (run(true).await, run(false).await);
    called.retain(|event| event != "model_call_completed");
    assert_eq!(appended, called);
}

#[tokio::test]
async fn an_appended_reply_obeys_the_rules_and_the_stops_of_a_call() {
    let (harness, journal) = harness();
    let policy = policy(|session| {
        async move {
            let doubled = session.append_reply(reply(&["a", "a"])).await;
            assert!(matches!(doubled, Err(Error::Failed(_))), "{doubled:?}");
            session.append_reply(reply(&["a"])).await?;
            let early = session.append_reply(reply(&["b"])).await;
            assert!(matches!(early, Err(Error::UnansweredToolUses(_))), "{early:?}");
            session.dispatch(ONE).await?;
            let cx = session.cx().clone();
            cx.interrupt(cx.agent_id(), None)?;
            let interrupted = session.append_reply(reply(&["c"])).await;
            assert!(matches!(interrupted, Err(Error::Interrupted)), "{interrupted:?}");
            cx.cancel(cx.agent_id())?;
            let cancelled = session.append_reply(reply(&["d"])).await;
            assert!(matches!(cancelled, Err(Error::Cancelled)), "{cancelled:?}");
            assert_eq!(
                brief_history(session.history()),
                [r#"user "go""#, "assistant calls a", r#"tool a="ok""#]
            );
            Err(Error::Cancelled)
        }
        .boxed()
    });
    let agent = Agent::new(provider([]), policy).tool(ok_tool());
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    assert!(matches!(handle.join().await, Err(Error::Cancelled)));
    check_settled(&harness, &journal).await;
}

/// Works for each delivery until it is interrupted or told that it is served, and appends which.
fn serving() -> Agent {
    let policy = policy(|session| {
        async move {
            loop {
                let delivery = match session.recv().await {
                    Err(Error::Closed) => return done(),
                    delivery => delivery?,
                };
                let request = session.build_request().await;
                let served = match request {
                    Ok(request) => session.sample(request).await.map(drop),
                    Err(error) => Err(error),
                };
                let how = match served {
                    Ok(()) => "served",
                    Err(Error::Interrupted) => "interrupted",
                    Err(error) => return Err(error),
                };
                session.push(Message::user(format!("{how} {}", delivery.text()))).await?;
            }
        }
        .boxed()
    });
    Agent::new(provider((0..3).map(|_| Step::text("fine"))), policy)
}

#[tokio::test]
async fn an_interrupt_of_a_delivery_reaches_the_work_that_serves_it_alone() {
    let (harness, journal) = harness();
    let handle = harness.spawn(serving()).execute().await.unwrap();
    let endpoint = harness.endpoint();
    let [first, second, third] =
        ["one", "two", "three"].map(|text| endpoint.send(handle.id(), text_content(text)).unwrap());
    // Queued deliveries: the work for the second is interrupted when it starts.
    endpoint.interrupt_delivery(handle.id(), second, Some(text_content("note"))).unwrap();
    while handle.snapshot().history.len() < 4 {
        tokio::task::yield_now().await;
    }
    // Served already, so this reaches no later work.
    endpoint.interrupt_delivery(handle.id(), first, None).unwrap();
    handle.close_inbox();
    handle.join().await.unwrap();
    assert_eq!(
        brief_history(&handle.snapshot().history),
        [
            r#"user "served one""#,
            r#"user "note""#,
            r#"user "interrupted two""#,
            r#"user "served three""#
        ]
    );
    let _ = third;
    check_settled(&harness, &journal).await;
}

#[tokio::test]
async fn an_interrupt_reaches_the_work_for_a_delivery_sent_before_the_spawn() {
    let (harness, journal) = harness();
    let endpoint = harness.endpoint();
    let reservation = harness.reserve_inbox();
    let id = reservation.id();
    let [_, second] = ["one", "two"].map(|text| endpoint.send(id, text_content(text)).unwrap());
    let early = endpoint.interrupt_delivery(id, second, None);
    assert!(matches!(early, Err(Error::Unreachable(_))), "{early:?}");
    let gate = common::Gate::new();
    let held = gate.clone();
    let serves = policy(move |session| {
        let gate = held.clone();
        async move {
            gate.hold().await;
            let mut stopped = Vec::new();
            for _ in 0..2 {
                session.recv().await?;
                stopped.push(matches!(session.build_request().await, Err(Error::Interrupted)));
            }
            Ok(Arc::new(Message::assistant(format!("{stopped:?}"))))
        }
        .boxed()
    });
    let agent = Agent::new(provider([]), serves);
    let handle = harness.spawn(agent).inbox(&reservation).execute().await.unwrap();
    gate.reached().await;
    handle.interrupt_delivery(second, None).unwrap();
    gate.open();
    assert_eq!(handle.join().await.unwrap().text(), "[false, true]");
    check_settled(&harness, &journal).await;
}

#[tokio::test]
async fn an_interrupt_of_a_delivery_the_agent_never_accepted_fails() {
    let (harness, _) = harness();
    let one = harness.spawn(serving()).execute().await.unwrap();
    let other = harness.spawn(serving()).execute().await.unwrap();
    let delivery = harness.endpoint().send(one.id(), text_content("one")).unwrap();
    // Each has accepted one, so only what names the inbox tells the two apart.
    harness.endpoint().send(other.id(), text_content("one")).unwrap();
    assert!(matches!(other.interrupt_delivery(delivery, None), Err(Error::Failed(_))));
}

#[tokio::test]
async fn a_delivery_id_outlives_the_run_it_was_sent_to_and_names_none_of_the_next() {
    let (harness, _) = harness();
    let first = harness.spawn(serving()).execute().await.unwrap();
    let id = first.id();
    let sent = harness.endpoint().send(id, text_content("one")).unwrap();
    let kept = serde_json::to_string(&sent).unwrap();
    first.close_inbox();
    first.join().await.unwrap();

    let resumed = harness.resume(id, serving()).execute().await.unwrap();
    let next = harness.endpoint().send(id, text_content("two")).unwrap();
    let kept: DeliveryId = serde_json::from_str(&kept).unwrap();
    assert_eq!(kept, sent);
    assert_ne!(kept, next);
    assert!(matches!(resumed.interrupt_delivery(kept, None), Err(Error::Failed(_))));
    resumed.interrupt_delivery(next, None).unwrap();
}

/// Counts the timers it is asked for, each of which ends at once.
#[derive(Default)]
struct Instant(AtomicUsize);

impl Executor for Instant {
    fn spawn(&self, task: BoxFuture<'static, ()>) {
        TokioExecutor.spawn(task);
    }

    fn sleep(&self, _: Duration) -> BoxFuture<'static, ()> {
        self.0.fetch_add(1, SeqCst);
        async {}.boxed()
    }
}

#[tokio::test]
async fn a_cx_sleeps_on_the_harnesss_executor() {
    let executor = Arc::new(Instant::default());
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal).executor(executor.clone()).build();
    let policy = policy(|session| {
        async move {
            session.cx().sleep(Duration::from_secs(3600)).await;
            done()
        }
        .boxed()
    });
    let agent = Agent::new(provider([]), policy);
    harness.spawn(agent).execute().await.unwrap().join().await.unwrap();
    assert_eq!(executor.0.load(SeqCst), 1);
}

/// JSON nested so deep that dropping it recursively overflows the stack.
fn far_too_deep() -> Value {
    (0..1_000_000).fold(json!(1), |inner, _| Value::Array(vec![inner]))
}

struct Deep;

impl serde::Serialize for Deep {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        (0..200).fold(json!(1), |inner, _| Value::Array(vec![inner])).serialize(serializer)
    }
}

impl<'de> serde::Deserialize<'de> for Deep {
    fn deserialize<D: serde::Deserializer<'de>>(_: D) -> std::result::Result<Self, D::Error> {
        Ok(Deep)
    }
}

impl CustomEvent for Deep {
    const KIND: &'static str = "deep";
}

#[tokio::test]
async fn a_value_nested_too_deep_fails_the_call_that_makes_it_alone() {
    let (harness, journal) = harness();
    let deep = tool("deep", |input, cx| {
        async move {
            assert!(matches!(cx.record(&Deep).await, Err(Error::Serde(_))));
            assert!(matches!(cx.emit(&Deep), Err(Error::Serde(_))));
            let value = ToolValue::Json(far_too_deep());
            if input["fails"] == true { Err(ToolError::failed(value)) } else { Ok(value) }
        }
        .boxed()
    });
    let call =
        |id: &str, fails: bool| (id.to_string(), "deep".to_string(), json!({"fails": fails}));
    let both = Step::tool_uses([call("a", false), call("b", true)]);
    let agent = looping([both, Step::text("done")]).tool(deep);
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    assert_eq!(handle.join().await.unwrap().text(), "done");
    let history = &handle.snapshot().history;
    let results: Vec<_> =
        history.iter().flat_map(|m| &m.content).filter_map(Block::as_tool_result).collect();
    assert_eq!(results.len(), 2);
    for (result, what) in results.iter().zip(["result", "error"]) {
        assert!(result.is_error);
        let text = harness_core::render_text(&result.content);
        let expected = format!("the tool's {what} nests more than 127 levels deep");
        assert!(text.contains(&expected), "{text}");
    }
    check_settled(&harness, &journal).await;
}

fn too_deep_a_reply() -> Arc<Message> {
    let tool_use = ToolUse { id: "deep".into(), name: "ok".into(), input: far_too_deep() };
    Arc::new(Message::new(Role::Assistant, vec![Block::ToolUse(tool_use)]))
}

/// Every reply it gives nests too deep.
struct RepliesTooDeep;

#[async_trait]
impl Middleware<ModelCall> for RepliesTooDeep {
    async fn handle(&self, _: ModelCallReq, _: Next<ModelCall>) -> Result<Outcome> {
        Ok(Outcome::new(too_deep_a_reply(), StopReason::ToolUse, Usage::default()))
    }
}

#[tokio::test]
async fn a_message_nested_too_deep_is_refused_wherever_it_comes_from() {
    fn check<T: std::fmt::Debug>(from: &str, result: Result<T>) {
        let error = result.expect_err(from).to_string();
        assert!(error.contains("nests more than 127 levels deep"), "{from}: {error}");
    }

    let (harness, journal) = harness();
    let seeded = harness.spawn(looping([])).seed(vec![too_deep_a_reply()]).execute().await;
    check("a seed", seeded.map(|handle| handle.id()));
    let policy = policy(|session| {
        async move {
            check("a push", session.push(too_deep_a_reply()).await);
            let reply = Outcome::new(too_deep_a_reply(), StopReason::ToolUse, Usage::default());
            check("a reply made elsewhere", session.append_reply(reply).await);
            let mut replacement = session.history().to_vec();
            replacement.push(too_deep_a_reply());
            check("a checkpoint", session.checkpoint_context(replacement).await);
            let request = session.build_request().await?;
            check("a sample", session.sample(request.clone()).await.map(drop));
            check("a call", session.call(request).await.map(drop));
            assert_eq!(brief_history(session.history()), [r#"user "go""#]);
            Ok(too_deep_a_reply())
        }
        .boxed()
    });
    let agent = Agent::new(provider([]), policy).layer_model(Arc::new(RepliesTooDeep));
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    check("a policy's result", handle.join().await.map(drop));
    check_settled(&harness, &journal).await;
}

type Child = Arc<Mutex<Option<AgentId>>>;

/// Starts a sub-agent that waits for input, and waits for it.
struct Delegates(Child);

impl Delegates {
    async fn delegate(&self, cx: &Cx) {
        let child = Agent::new(provider([]), common::waiting());
        let child = cx.spawn(child, Lifetime::Call).execute().await.unwrap();
        *self.0.lock().unwrap() = Some(child.id());
        let _ = child.join().await;
    }
}

#[async_trait]
impl Middleware<ModelCall> for Delegates {
    async fn handle(&self, req: ModelCallReq, next: Next<ModelCall>) -> Result<Outcome> {
        self.delegate(&req.cx).await;
        next.run(req).await
    }
}

#[async_trait]
impl Middleware<ContextUpdate> for Delegates {
    async fn handle(
        &self,
        req: ContextUpdateReq,
        next: Next<ContextUpdate>,
    ) -> Result<Vec<Arc<Message>>> {
        self.delegate(&req.cx).await;
        next.run(req).await
    }
}

/// How the last run of `agent` finished.
fn finish(journal: &MemoryJournal, agent: AgentId) -> (Option<CancelCause>, Option<String>) {
    match &**journal.events_of(agent).last().unwrap() {
        Event::AgentFinished(finished) => (finished.cancel_cause, finished.error.clone()),
        event => panic!("{event:?}"),
    }
}

#[tokio::test]
async fn a_sub_agent_of_a_middleware_call_reports_why_its_agent_was_stopped() {
    for in_model_call in [true, false] {
        for cause in [CancelCause::ParentFinished, CancelCause::Cancelled, CancelCause::ShutDown] {
            let (harness, journal) = harness();
            let child = Child::default();
            let delegates = Arc::new(Delegates(child.clone()));
            let agent = Arc::new(Mutex::new(None));
            let put = agent.clone();
            let root = policy(move |session| {
                let (delegates, put) = (delegates.clone(), put.clone());
                async move {
                    let agent = looping([]);
                    let agent = match in_model_call {
                        true => agent.layer_model(delegates),
                        false => agent.layer_context(delegates),
                    };
                    let spawn = session.cx().spawn(agent, Lifetime::Agent).prompt("go");
                    *put.lock().unwrap() = Some(spawn.execute().await?);
                    session.recv().await?;
                    done()
                }
                .boxed()
            });
            let root = harness.spawn(Agent::new(provider([]), root)).execute().await.unwrap();
            while child.lock().unwrap().is_none() {
                tokio::task::yield_now().await;
            }
            let agent = agent.lock().unwrap().take().unwrap();
            match cause {
                CancelCause::ParentFinished => {
                    harness.endpoint().send(root.id(), text_content("finish")).unwrap();
                }
                CancelCause::Cancelled => agent.cancel(),
                CancelCause::ShutDown => harness.shutdown().await,
            }
            let _ = agent.join().await;
            let what = format!("in a model call: {in_model_call}, {cause:?}");
            let child = child.lock().unwrap().unwrap();
            assert_eq!(finish(&journal, child).0, Some(cause), "{what}");
            assert_eq!(finish(&journal, agent.id()).0, Some(cause), "{what}");
        }
    }
}

#[tokio::test]
async fn a_sub_agent_stopped_because_its_call_ended_reports_a_cancel() {
    let (harness, journal) = harness();
    let child = Child::default();
    let put = child.clone();
    let leaves = tool("leaves", move |_, cx| {
        let put = put.clone();
        async move {
            let child = Agent::new(provider([]), common::waiting());
            *put.lock().unwrap() = Some(cx.spawn(child, Lifetime::Call).execute().await?.id());
            Ok(ToolValue::text("left it"))
        }
        .boxed()
    });
    let agent = looping([calls("leaves", &["a"]), Step::text("done")]).tool(leaves);
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    assert_eq!(handle.join().await.unwrap().text(), "done");
    let child = child.lock().unwrap().unwrap();
    let cancelled = Error::Cancelled.to_string();
    assert_eq!(finish(&journal, child), (Some(CancelCause::Cancelled), Some(cancelled)));
    check_settled(&harness, &journal).await;
}

/// Says how the call ended on a connection that the server then leaves open.
struct StaysOpen(Vec<ProviderEvent>);

impl Provider for StaysOpen {
    fn model(&self) -> &str {
        "stays open"
    }
    fn complete(&self, _: ModelRequest) -> BoxStream<'static, ProviderEvent> {
        futures::stream::iter(self.0.clone()).chain(futures::stream::pending()).boxed()
    }
}

/// `Provider::complete`: "The stream ends with `ProviderEvent::Done` or yields a
/// `ProviderEvent::Error`. Dropping it abandons the call."
#[tokio::test]
async fn a_model_call_fails_once_its_stream_yields_an_error() {
    let (harness, _) = harness();
    let error = ProviderEvent::Error(ProviderError::stream("overloaded"));
    let agent = Agent::new(Arc::new(StaysOpen(vec![error])), Arc::new(common::ToolLoop));
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    let joined = tokio::time::timeout(SOON, handle.join()).await;
    assert!(joined.is_ok(), "the call still runs {SOON:?} after its stream yielded an error");
    assert!(joined.unwrap().is_err());
}

/// Nothing after the first `Done` is read.
#[tokio::test]
async fn a_model_call_ends_with_the_first_reply_of_its_stream() {
    let done = |text: &str| ProviderEvent::Done {
        content: text_content(text),
        stop: StopReason::EndTurn,
        usage: Usage::default(),
    };
    let error = || ProviderEvent::Error(ProviderError::stream("overloaded"));
    for after in [vec![], vec![done("second")], vec![error()]] {
        let (harness, _) = harness();
        let events = [vec![done("first")], after].concat();
        let agent = Agent::new(Arc::new(StaysOpen(events)), Arc::new(common::ToolLoop));
        let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
        let joined = tokio::time::timeout(SOON, handle.join()).await.expect("the call ended");
        assert_eq!(joined.unwrap().text(), "first");
    }
}

/// Asks an agent of a harness of its own whether a call may be made.
struct Screens(Harness);

#[async_trait]
impl Middleware<ModelCall> for Screens {
    async fn handle(
        &self,
        req: ModelCallReq,
        next: Next<ModelCall>,
    ) -> harness_core::Result<Outcome> {
        self.0.spawn(looping([Step::text("fine")])).prompt("ok?").execute().await?.join().await?;
        next.run(req).await
    }
}

/// `Error::ShutDown`: "The harness has been shut down: it accepts no new agents, and an agent it
/// stopped finishes with this error." This agent's harness runs on, and stopped nothing. Another
/// agent's `Cancelled` or `Interrupted` fails the call with `Error::Failed`, and a tool's
/// `ShutDown` is its result.
#[tokio::test]
async fn an_agent_does_not_finish_as_shut_down_when_another_harness_was() {
    let screening = harness().0;
    screening.shutdown().await;
    let (harness, _) = harness();
    let agent = Agent::new(provider([Step::text("hello")]), Arc::new(common::ToolLoop))
        .layer_model(Arc::new(Screens(screening)));
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    let joined = tokio::time::timeout(SOON, handle.join()).await.unwrap();
    assert!(matches!(joined, Err(Error::Failed(_))), "it finished with {joined:?}");
}

/// The errors with which an agent learns that it was stopped, or that it cannot go on.
fn endings() -> [Error; 5] {
    let journal = Error::Journal("another's".into());
    let held = Error::HeldElsewhere(AgentId::new());
    [Error::ShutDown, Error::Cancelled, Error::Interrupted, journal, held]
}

/// The agent and its harness run on, so whoever such an error came from, it was not this agent.
#[tokio::test]
async fn an_ending_that_a_middleware_brings_is_no_ending_of_the_agent() {
    for error in endings() {
        let (harness, journal) = harness();
        let fails = Arc::new(FailsWith(error.clone()));
        let plain = || looping([Step::text("hello")]);
        for agent in [plain().layer_model(fails.clone()), plain().layer_context(fails.clone())] {
            let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
            let joined = handle.join().await;
            assert!(matches!(joined, Err(Error::Failed(_))), "{error:?} became {joined:?}");
        }
        let spawned = harness.spawn(plain().layer_spawn(fails.clone())).execute().await;
        assert!(matches!(spawned, Err(Error::Failed(_))), "{error:?}: {:?}", spawned.err());
        // The same below an agent, which would otherwise finish with it.
        let spawns = policy(move |session: &mut Session| {
            let child = looping([]).layer_spawn(fails.clone());
            async move {
                session.cx().spawn(child, Lifetime::Agent).execute().await?;
                unreachable!("the spawn fails")
            }
            .boxed()
        });
        let parent = harness.spawn(Agent::new(provider([]), spawns)).execute().await.unwrap();
        let joined = parent.join().await;
        assert!(matches!(joined, Err(Error::Failed(_))), "{error:?} became {joined:?}");
        check_settled(&harness, &journal).await;
    }
}

/// Passes on whatever becomes of the spawn, as most do.
struct PassesOn;

#[async_trait]
impl Middleware<Spawn> for PassesOn {
    async fn handle(&self, req: SpawnReq, next: Next<Spawn>) -> Result<AgentHandle> {
        next.run(req).await
    }
}

#[tokio::test]
async fn a_spawn_fails_with_its_own_ending_whatever_middleware_it_has() {
    let memory = Arc::new(MemoryJournal::new());
    let fails = FaultyJournal::new(&memory, |_, _| Some(Fault::Fail));
    let harness = Harness::builder(fails).build();
    let agent = || looping([]).layer_spawn(Arc::new(PassesOn));
    let spawned = harness.spawn(agent()).execute().await;
    assert!(matches!(spawned, Err(Error::Journal(_))), "{:?}", spawned.err());
}

/// Ends what would end the new agent, and fails with what it hears of that, all in one poll.
struct Stops(Box<dyn Fn(&SpawnReq) -> Error + Send + Sync>);

#[async_trait]
impl Middleware<Spawn> for Stops {
    async fn handle(&self, req: SpawnReq, _: Next<Spawn>) -> Result<AgentHandle> {
        Err((self.0)(&req))
    }
}

#[tokio::test]
async fn a_spawn_whose_middleware_hears_of_its_own_stop_first_fails_with_it() {
    let harness = Arc::new(harness().0);
    let stopping = harness.clone();
    let shuts_down = Stops(Box::new(move |_| {
        assert!(stopping.shutdown().now_or_never().is_some(), "no agent runs");
        Error::ShutDown
    }));
    let spawned = harness.spawn(looping([]).layer_spawn(Arc::new(shuts_down))).execute().await;
    assert!(matches!(spawned, Err(Error::ShutDown)), "{:?}", spawned.err());

    let (harness, _) = self::harness();
    let outside = harness.endpoint();
    let cancels = Arc::new(Stops(Box::new(move |req| {
        outside.cancel(req.lineage().parent().unwrap()).unwrap();
        Error::Cancelled
    })));
    let heard = Arc::new(Mutex::new(None));
    let hears = heard.clone();
    let spawns = policy(move |session: &mut Session| {
        let (child, hears) = (looping([]).layer_spawn(cancels.clone()), hears.clone());
        async move {
            let spawned = session.cx().spawn(child, Lifetime::Agent).execute().await;
            *hears.lock().unwrap() = spawned.err();
            Err(Error::Cancelled)
        }
        .boxed()
    });
    let parent = harness.spawn(Agent::new(provider([]), spawns)).execute().await.unwrap();
    assert!(matches!(parent.join().await, Err(Error::Cancelled)));
    let heard = heard.lock().unwrap().take();
    assert!(matches!(heard, Some(Error::Cancelled)), "{heard:?}");
}

/// An interrupt ends the tool call that the new agent runs under, and not the agent that spawns it.
#[tokio::test]
async fn a_spawn_whose_middleware_hears_of_the_end_of_its_call_fails_with_cancelled() {
    let (harness, _) = harness();
    let outside = harness.endpoint();
    let interrupts = Arc::new(Stops(Box::new(move |req| {
        outside.interrupt(req.lineage().parent().unwrap(), None).unwrap();
        Error::Cancelled
    })));
    let heard = Arc::new(Mutex::new(None));
    let hears = heard.clone();
    let spawns = tool("ok", move |_, cx| {
        let (child, hears) = (looping([]).layer_spawn(interrupts.clone()), hears.clone());
        async move {
            let spawned = cx.spawn(child, Lifetime::Call).execute().await;
            *hears.lock().unwrap() = spawned.err();
            Ok(ToolValue::text("spawned"))
        }
        .boxed()
    });
    let parent = harness.spawn(looping([calls("ok", &["a"])]).tool(spawns)).prompt("go");
    let parent = parent.execute().await.unwrap();
    assert!(matches!(parent.join().await, Err(Error::Interrupted)));
    let heard = heard.lock().unwrap().take();
    assert!(matches!(heard, Some(Error::Cancelled)), "{heard:?}");
}

/// A tool's error of another agent's is what the call failed with, and stops nobody who made it.
#[tokio::test]
async fn a_nested_call_that_heard_of_another_shutdown_is_not_cancelled() {
    let inner = tool("inner", |_, _| async { Err(Error::ShutDown.into()) }.boxed());
    let tools = Arc::new(ToolSet::new(vec![inner]).unwrap());
    let runs = policy(move |session: &mut Session| {
        let tools = tools.clone();
        async move {
            let invoked = session.cx().invoke_tool(tools, "inner", json!({})).await;
            let Err(ToolError::Failed { value: why, .. }) = invoked else { panic!("{invoked:?}") };
            Ok(Arc::new(Message::assistant(why.to_string())))
        }
        .boxed()
    });
    let (harness, _) = harness();
    let handle = harness.spawn(Agent::new(provider([]), runs)).execute().await.unwrap();
    assert_eq!(handle.join().await.unwrap().text(), "the harness is shut down");
}
