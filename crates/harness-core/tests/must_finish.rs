//! Tool calls that must finish: what waits for them, and what stops them all the same.

mod common;

use std::future::pending;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering::SeqCst;
use std::time::Duration;

use async_trait::async_trait;
use common::Fault;
use common::FaultyJournal;
use common::Gate;
use common::ONE;
use common::SOON;
use common::ToolLoop;
use common::brief;
use common::calls;
use common::check_settled;
use common::looping;
use common::policy;
use common::provider;
use common::tool;
use common::yields;
use futures::FutureExt;
use futures::future::BoxFuture;
use harness_core::middleware::Middleware;
use harness_core::middleware::Next;
use harness_core::middleware::ToolCall;
use harness_core::middleware::ToolCallReq;
use harness_core::*;
use harness_testing::MemoryJournal;
use harness_testing::Step;
use serde_json::Value;
use serde_json::json;
use tokio::time::timeout;

/// A tool whose calls must finish.
struct MustFinish(Arc<dyn DynTool>);

#[async_trait]
impl DynTool for MustFinish {
    fn spec(&self) -> ToolSpec {
        self.0.spec()
    }
    fn output_schema(&self) -> Value {
        self.0.output_schema()
    }
    fn must_finish(&self) -> bool {
        true
    }
    async fn invoke(&self, input: Value, cx: Cx) -> Result<ToolValue, ToolError> {
        self.0.invoke(input, cx).await
    }
}

/// What the tool `write` writes: it is held half way.
struct Document {
    half: Arc<Gate>,
    whole: AtomicBool,
}

impl Document {
    fn new() -> Arc<Self> {
        Arc::new(Self { half: Gate::new(), whole: AtomicBool::new(false) })
    }

    async fn write(&self, cx: Cx) -> Result<ToolValue, ToolError> {
        self.half.hold().await;
        assert!(!cx.cancel_token().is_cancelled(), "the call is not told to stop");
        self.whole.store(true, SeqCst);
        Ok(ToolValue::text("wrote"))
    }

    fn is_whole(&self) -> bool {
        self.whole.load(SeqCst)
    }

    /// The tool `write`.
    fn writer(self: &Arc<Self>) -> Arc<dyn DynTool> {
        self.writer_after(|_| async { Ok(()) }.boxed())
    }

    /// The same, which first does what `first` does.
    fn writer_after(
        self: &Arc<Self>,
        first: impl Fn(Cx) -> BoxFuture<'static, Result<()>> + Send + Sync + 'static,
    ) -> Arc<dyn DynTool> {
        let document = self.clone();
        Arc::new(MustFinish(tool("write", move |_, cx| {
            let (document, first) = (document.clone(), first(cx.clone()));
            async move {
                first.await?;
                document.write(cx).await
            }
            .boxed()
        })))
    }
}

/// A tool that never returns.
fn hang() -> Arc<dyn DynTool> {
    tool("hang", |_, _| pending().boxed())
}

fn writes() -> [Step; 2] {
    [calls("write", &["a"]), Step::text("done")]
}

struct Run {
    harness: Harness,
    journal: Arc<MemoryJournal>,
    handle: AgentHandle,
}

impl Run {
    async fn of(agent: Agent) -> Self {
        let journal = Arc::new(MemoryJournal::new());
        let harness = Harness::builder(journal.clone()).build();
        let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
        Self { harness, journal, handle }
    }

    /// What is journaled of the agent after its first model call.
    fn events(&self) -> Vec<String> {
        brief(&self.journal.events_of(self.handle.id())).split_off(4)
    }

    async fn join(&self) -> Result<Arc<Message>> {
        timeout(SOON, self.handle.join()).await.expect("nothing holds it up")
    }

    async fn settle(self) {
        check_settled(&self.harness, &self.journal).await;
    }
}

#[tokio::test]
async fn an_interrupt_is_reported_once_the_call_has_finished() {
    let document = Document::new();
    let steps = [Step::tool_uses([("a", "write", json!({})), ("b", "hang", json!({}))])];
    let run = Run::of(looping(steps).tool(document.writer()).tool(hang())).await;
    document.half.reached().await;
    run.handle.interrupt(None);
    yields().await;
    assert!(!run.events().contains(&"interrupted".to_string()));
    document.half.open();
    assert!(matches!(run.join().await, Err(Error::Interrupted)));
    assert!(document.is_whole());
    let events = run.events();
    let at = |what: &str| events.iter().position(|e| e.contains(what)).expect(what);
    assert!(at(r#"a="wrote""#) < at("interrupted"), "{events:?}");
    assert!(at(r#"b="cancelled""#) < at("interrupted"), "{events:?}");
    run.settle().await;
}

#[tokio::test]
async fn a_cancel_stops_the_call_also_after_an_interrupt() {
    for interrupted in [false, true] {
        let document = Document::new();
        let run = Run::of(looping(writes()).tool(document.writer())).await;
        document.half.reached().await;
        if interrupted {
            run.handle.interrupt(None);
            yields().await;
        }
        run.handle.cancel();
        assert!(matches!(run.join().await, Err(Error::Cancelled)));
        assert!(!document.is_whole());
        assert_eq!(run.events(), [r#"tool a="cancelled""#, "finished Cancelled"]);
        run.settle().await;
    }
}

/// Middleware that holds each call before the tool runs, and once it has.
struct Around {
    before: Arc<Gate>,
    after: Arc<Gate>,
}

#[async_trait]
impl Middleware<ToolCall> for Around {
    async fn handle(&self, req: ToolCallReq, next: Next<ToolCall>) -> Result<ToolValue, ToolError> {
        self.before.hold().await;
        let result = next.run(req).await;
        self.after.hold().await;
        result
    }
}

#[tokio::test]
async fn a_call_has_started_when_its_tool_has_and_keeps_its_middleware_until_that_returns() {
    for started in [false, true] {
        let (document, around) = (Document::new(), (Gate::new(), Gate::new()));
        let layer = Around { before: around.0.clone(), after: around.1.clone() };
        let agent = looping(writes()).tool(document.writer()).layer_tool(Arc::new(layer));
        let run = Run::of(agent).await;
        around.0.reached().await;
        if started {
            around.0.open();
            document.half.reached().await;
            document.half.open();
            around.1.reached().await;
        }
        run.handle.interrupt(None);
        yields().await;
        around.1.open();
        assert!(matches!(run.join().await, Err(Error::Interrupted)));
        assert_eq!(document.is_whole(), started);
        let result = if started { "wrote" } else { "cancelled" };
        assert_eq!(run.events()[0], format!("tool a={result:?}"));
        run.settle().await;
    }
}

/// A tool that calls `write`, and then never returns.
fn caller(document: &Arc<Document>) -> Arc<dyn DynTool> {
    let tools = Arc::new(ToolSet::new(vec![document.writer()]).unwrap());
    tool("outer", move |_, cx| {
        let tools = tools.clone();
        async move {
            cx.invoke_tool(tools, "write", json!({})).await?;
            pending().await
        }
        .boxed()
    })
}

#[tokio::test]
async fn a_call_is_stopped_once_the_calls_in_it_that_must_finish_have() {
    let document = Document::new();
    let run = Run::of(looping([calls("outer", &["a"])]).tool(caller(&document))).await;
    document.half.reached().await;
    run.handle.interrupt(None);
    yields().await;
    document.half.open();
    assert!(matches!(run.join().await, Err(Error::Interrupted)));
    assert!(document.is_whole());
    assert_eq!(run.events()[0], r#"tool a="cancelled""#);
    run.settle().await;
}

#[tokio::test]
async fn the_token_of_a_call_waits_for_the_calls_in_it_that_must_finish() {
    let document = Document::new();
    let tools = Arc::new(ToolSet::new(vec![document.writer()]).unwrap());
    let (give, given) = std::sync::mpsc::channel();
    let (reached, returned) = (document.half.clone(), Gate::new());
    let over = returned.clone();
    let leaves = tool("leaves", move |_, cx| {
        let (tools, reached, over) = (tools.clone(), reached.clone(), over.clone());
        give.send(cx.cancel_token()).unwrap();
        async move {
            tokio::spawn(async move { cx.invoke_tool(tools, "write", json!({})).await });
            reached.reached().await;
            over.open();
            Ok(ToolValue::text("left"))
        }
        .boxed()
    });
    let run = Run::of(looping([calls("leaves", &["a"]), Step::text("done")]).tool(leaves)).await;
    timeout(SOON, returned.hold()).await.expect("the call returns");
    yields().await;
    let token = given.recv().unwrap();
    assert!(!token.is_cancelled(), "the call in it runs");
    document.half.open();
    timeout(SOON, token.cancelled()).await.expect("the call in it has ended");
    assert!(document.is_whole());
    assert_eq!(run.join().await.unwrap().text(), "done");
    run.settle().await;
}

#[tokio::test]
async fn once_a_call_is_to_stop_no_other_call_in_it_starts_that_must_finish() {
    let (first, second) = (Document::new(), Document::new());
    let ready = Gate::new();
    let tools = |document: &Arc<Document>| ToolSet::new(vec![document.writer()]).map(Arc::new);
    let (one, other) = (tools(&first).unwrap(), tools(&second).unwrap());
    let held = ready.clone();
    let both = tool("both", move |_, cx| {
        let (one, other, held) = (one.clone(), other.clone(), held.clone());
        async move {
            let later = async {
                held.hold().await;
                cx.invoke_tool(other, "write", json!({})).await
            };
            let (_, refused) = futures::join!(cx.invoke_tool(one, "write", json!({})), later);
            refused
        }
        .boxed()
    });
    let run = Run::of(looping([calls("both", &["a"])]).tool(both)).await;
    first.half.reached().await;
    ready.reached().await;
    run.handle.interrupt(None);
    ready.open();
    yields().await;
    first.half.open();
    assert!(matches!(run.join().await, Err(Error::Interrupted)));
    assert!(first.is_whole() && !second.is_whole());
    assert_eq!(run.events()[0], r#"tool a="cancelled""#);
    run.settle().await;
}

/// A tool that runs `agent` as a sub-agent of its call.
fn delegate(agent: impl Fn() -> Agent + Send + Sync + 'static) -> Arc<dyn DynTool> {
    tool("delegate", move |_, cx| {
        let agent = agent();
        async move {
            let child = cx.spawn(agent, Lifetime::Call).prompt("go").execute().await?;
            Ok(ToolValue::text(child.join().await?.text()))
        }
        .boxed()
    })
}

#[tokio::test]
async fn the_calls_of_sub_agents_finish_unless_the_agent_is_cancelled() {
    for cancelled in [false, true] {
        let document = Document::new();
        let write = document.clone();
        let below = move || {
            let write = write.clone();
            looping([calls("delegate", &["b"])])
                .tool(delegate(move || looping(writes()).tool(write.writer())))
        };
        let run = Run::of(looping([calls("delegate", &["c"])]).tool(delegate(below))).await;
        document.half.reached().await;
        run.handle.interrupt(None);
        yields().await;
        if cancelled {
            run.handle.cancel();
        } else {
            assert!(!run.events().contains(&"interrupted".to_string()));
            assert_eq!(run.harness.live_agents().len(), 3);
            document.half.open();
        }
        let error = run.join().await.unwrap_err();
        assert_eq!(matches!(error, Error::Cancelled), cancelled, "{error}");
        assert_eq!(document.is_whole(), !cancelled);
        let result = if cancelled { "cancelled" } else { "wrote" };
        let all: Vec<_> = run.journal.records().into_iter().map(|r| r.event).collect();
        assert!(brief(&all).contains(&format!("tool a={result:?}")));
        run.settle().await;
    }
}

/// An agent whose policy answers its open calls first, and whose call `c`, parked, runs the
/// sub-agent `id`.
fn goes_on(id: AgentId, child: impl Fn() -> Agent + Send + Sync + 'static) -> Agent {
    let delegate = tool("delegate", move |_, cx| {
        let child = child();
        async move {
            let resume = cx.resume(id, child, Lifetime::Call);
            let first = vec![Arc::new(Message::user("go"))];
            let run = async { resume.or_spawn(first).execute().await?.join().await };
            Ok(ToolValue::text(cx.parked(run).await??.text()))
        }
        .boxed()
    });
    let answers_first = policy(|session| {
        async move {
            session.dispatch(ONE).await?;
            ToolLoop.run(session).await
        }
        .boxed()
    });
    Agent::new(provider([calls("delegate", &["c"])]), answers_first)
        .tool(delegate)
        .keep_parked_calls()
}

#[tokio::test]
async fn an_interrupt_waits_for_the_call_of_a_resumed_sub_agent() {
    let (id, document) = (AgentId::new(), Document::new());
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    // The first run is shut down with the sub-agent at work.
    let waits = || looping([calls("hang", &["h"])]).tool(hang());
    let agent = goes_on(id, waits);
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    while !brief(&journal.events_of(id)).contains(&"model_call_completed".into()) {
        tokio::task::yield_now().await;
    }
    harness.shutdown().await;

    let harness = Harness::builder(journal.clone()).build();
    let write = document.clone();
    let writes = move || looping(writes()).tool(write.writer());
    let handle = harness.resume(handle.id(), goes_on(id, writes)).execute().await.unwrap();
    document.half.reached().await;
    handle.interrupt(None);
    yields().await;
    let events = || {
        let records = journal.records().into_iter();
        brief(&records.map(|record| record.event).collect::<Vec<_>>())
    };
    assert!(!events().contains(&"interrupted".to_string()));
    document.half.open();
    assert!(matches!(handle.join().await, Err(Error::Interrupted)));
    assert!(document.is_whole());
    let events = events();
    let at = |what: &str| events.iter().position(|e| e.contains(what)).expect(what);
    assert!(at(r#"tool a="wrote""#) < at(r#"tool c="cancelled""#), "{events:?}");
    assert!(at(r#"tool c="cancelled""#) < at("interrupted"), "{events:?}");
    check_settled(&harness, &journal).await;
}

#[tokio::test]
async fn a_dropped_dispatch_and_the_end_of_the_policy_wait_for_the_call() {
    for returns in [false, true] {
        let document = Document::new();
        let reached = document.half.clone();
        let policy = policy(move |session| {
            let reached = reached.clone();
            async move {
                let request = session.build_request().await?;
                tokio::select! {
                    biased;
                    _ = session.step(request, ONE) => unreachable!("the call is held"),
                    () = reached.reached() => {}
                }
                if !returns {
                    session.push(Message::user("next")).await?;
                }
                Ok(Arc::new(Message::assistant("over")))
            }
            .boxed()
        });
        let run = Run::of(Agent::new(provider(writes()), policy).tool(document.writer())).await;
        yields().await;
        assert_eq!(run.events(), [""; 0]);
        document.half.open();
        assert_eq!(run.join().await.unwrap().text(), "over");
        assert!(document.is_whole());
        assert_eq!(run.events()[0], r#"tool a="wrote""#);
        run.settle().await;
    }
}

#[tokio::test]
async fn a_failed_write_of_the_journal_waits_for_the_call() {
    #[derive(serde::Serialize, serde::Deserialize)]
    struct Note;
    impl event::CustomEvent for Note {
        const KIND: &'static str = "note";
    }
    let document = Document::new();
    let writer = document.writer_after(|cx| {
        async move {
            assert!(matches!(cx.record(&Note).await, Err(Error::Journal(_))));
            Ok(())
        }
        .boxed()
    });
    let journal = FaultyJournal::new(&Arc::new(MemoryJournal::new()), |_, events| {
        matches!(&*events[0], Event::Custom(_)).then_some(Fault::Fail)
    });
    let harness = Harness::builder(journal).build();
    let agent = looping(writes()).tool(writer);
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    timeout(SOON, document.half.reached()).await.expect("the call goes on");
    yields().await;
    assert_eq!(harness.live_agents().len(), 1);
    document.half.open();
    let error = timeout(SOON, handle.join()).await.unwrap().unwrap_err();
    assert!(matches!(error, Error::Journal(_)), "{error}");
    assert!(document.is_whole());
    harness.shutdown().await;
}

#[tokio::test]
async fn a_shutdown_stops_the_call_at_once() {
    let document = Document::new();
    let run = Run::of(looping(writes()).tool(document.writer())).await;
    document.half.reached().await;
    timeout(SOON, run.harness.shutdown()).await.unwrap();
    assert!(matches!(run.join().await, Err(Error::ShutDown)));
    assert!(!document.is_whole());
    run.settle().await;
}

#[tokio::test(start_paused = true)]
async fn a_shutdown_with_grace_waits_for_the_call_and_for_nothing_else() {
    let document = Document::new();
    let below = document.clone();
    let steps = [Step::tool_uses([("b", "hang", json!({})), ("c", "delegate", json!({}))])];
    let agent =
        looping(steps).tool(hang()).tool(delegate(move || looping(writes()).tool(below.writer())));
    let run = Run::of(agent).await;
    document.half.reached().await;
    let shutdown = run.harness.shutdown_with_grace(Duration::MAX);
    let opens = async {
        yields().await;
        document.half.open();
    };
    futures::join!(shutdown, opens);
    assert!(document.is_whole());
    assert!(matches!(run.join().await, Err(Error::ShutDown)));
    let all: Vec<_> = run.journal.records().into_iter().map(|r| r.event).collect();
    assert!(brief(&all).contains(&r#"tool a="wrote""#.to_string()));
    run.settle().await;
}

#[tokio::test(start_paused = true)]
async fn the_end_of_the_grace_and_a_shutdown_without_any_stop_the_call() {
    let grace = Duration::from_secs(60);
    for hurried in [false, true] {
        let document = Document::new();
        let run = Run::of(looping(writes()).tool(document.writer())).await;
        document.half.reached().await;
        let began = tokio::time::Instant::now();
        let hurry = async {
            tokio::time::sleep(grace / 2).await;
            assert_eq!(run.harness.live_agents().len(), 1);
            if hurried {
                run.harness.shutdown().await;
            }
        };
        futures::join!(run.harness.shutdown_with_grace(grace), hurry);
        let took = began.elapsed();
        let expected = if hurried { grace / 2 } else { grace };
        assert!(took >= expected && took < expected + SOON, "{took:?}");
        assert!(!document.is_whole());
        run.settle().await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_grace_whose_shutdown_is_dropped_ends_on_time_and_at_once_with_the_harness() {
    let minute = Duration::from_secs(60);
    for drops_harness in [false, true] {
        let document = Document::new();
        let Run { harness, handle, .. } = Run::of(looping(writes()).tool(document.writer())).await;
        document.half.reached().await;
        assert!(timeout(SOON, harness.shutdown_with_grace(minute)).await.is_err());
        assert_eq!(harness.live_agents().len(), 1);
        let left = if drops_harness {
            drop(harness);
            SOON
        } else {
            minute
        };
        assert!(matches!(timeout(left, handle.join()).await.unwrap(), Err(Error::ShutDown)));
        assert!(!document.is_whole());
    }
}

#[tokio::test]
async fn the_call_can_still_make_requests_and_call_tools_once_its_agent_is_stopped() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let (endpoint, document) = (harness.endpoint(), Document::new());
    document.half.open();
    let (to, tools) = (endpoint.id(), Arc::new(ToolSet::new(vec![document.writer()]).unwrap()));
    let asks = MustFinish(tool("asks", move |_, cx| {
        let tools = tools.clone();
        async move {
            let reply = cx.request(to, text_content("may I?"), Duration::MAX).await?;
            cx.invoke_tool(tools, "write", json!({})).await?;
            Ok(ToolValue::text(render_text(reply.content())))
        }
        .boxed()
    }));
    let agent = looping([calls("asks", &["a"])]).tool(Arc::new(asks));
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    let request = endpoint.recv().await.unwrap();
    let answers = async {
        yields().await;
        endpoint.reply(&request, text_content("yes")).unwrap();
    };
    futures::join!(harness.shutdown_with_grace(SOON), answers);
    assert!(document.is_whole());
    assert!(brief(&journal.events_of(handle.id())).contains(&r#"tool a="yes""#.to_string()));
    check_settled(&harness, &journal).await;
}

#[tokio::test]
async fn a_call_may_be_stopped_while_it_is_parked_and_not_after() {
    for approved in [false, true] {
        let (document, approval) = (Document::new(), Gate::new());
        let waits = approval.clone();
        let writer = document.writer_after(move |cx| {
            let waits = waits.clone();
            async move { cx.parked(waits.hold()).await }.boxed()
        });
        let agent = Agent::new(provider(writes()), Arc::new(ToolLoop)).tool(writer);
        let run = Run::of(agent.keep_parked_calls()).await;
        approval.reached().await;
        if approved {
            approval.open();
            document.half.reached().await;
        }
        run.handle.interrupt(None);
        yields().await;
        document.half.open();
        assert!(matches!(run.join().await, Err(Error::Interrupted)));
        assert_eq!(document.is_whole(), approved);
        let result = if approved { "wrote" } else { "cancelled" };
        assert!(run.events().contains(&format!("tool a={result:?}")), "{:?}", run.events());
        run.settle().await;
    }
}
