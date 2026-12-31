//! What each reference policy does when it is interrupted.

use std::num::NonZeroU32;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use harness_core::Agent;
use harness_core::AgentHandle;
use harness_core::AgentId;
use harness_core::Block;
use harness_core::Cx;
use harness_core::DynTool;
use harness_core::Error;
use harness_core::Event;
use harness_core::Events;
use harness_core::Harness;
use harness_core::Message;
use harness_core::NoopJournal;
use harness_core::Policy;
use harness_core::Role;
use harness_core::Session;
use harness_core::ToolError;
use harness_core::ToolSpec;
use harness_core::ToolValue;
use harness_core::middleware::ContextUpdate;
use harness_core::middleware::ContextUpdateReq;
use harness_core::middleware::Middleware;
use harness_core::middleware::Next;
use harness_core::render_text;
use harness_core::text_content;
use harness_policies::Chat;
use harness_policies::Collaborative;
use harness_policies::OnMaxTokens;
use harness_policies::Service;
use harness_policies::StructuredOutput;
use harness_policies::Turns;
use harness_testing::EchoTool;
use harness_testing::MemoryJournal;
use harness_testing::ScriptedProvider;
use harness_testing::Step;
use harness_testing::check_tool_pairing;
use serde_json::Value;
use serde_json::json;
use tokio::sync::Notify;

/// A tool named `hang` that says it started, then runs until its call is stopped.
#[derive(Default)]
struct Hang(Arc<Notify>);

#[async_trait]
impl DynTool for Hang {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "hang".into(),
            description: "Run until stopped.".into(),
            input_schema: json!({"type": "object"}),
        }
    }
    fn output_schema(&self) -> Value {
        json!({})
    }
    async fn invoke(&self, _input: Value, _cx: Cx) -> harness_core::Result<ToolValue, ToolError> {
        self.0.notify_one();
        std::future::pending().await
    }
}

fn agent(
    provider: &Arc<ScriptedProvider>,
    policy: impl Policy + 'static,
    hang: &Arc<Hang>,
) -> Agent {
    Agent::new(provider.clone(), Arc::new(policy)).tool(hang.clone()).tool(Arc::new(EchoTool))
}

fn hang_step() -> Step {
    Step::tool_use("h1", "hang", json!({}))
}

/// The text of the result answering tool use `id` in `handle`'s history.
fn result_of(handle: &AgentHandle, id: &str) -> String {
    let snapshot = handle.snapshot();
    let result = snapshot
        .history
        .iter()
        .flat_map(|m| &m.content)
        .filter_map(Block::as_tool_result)
        .find(|r| r.id == id)
        .map(|r| render_text(&r.content));
    result.unwrap_or_else(|| panic!("tool use {id} has no result"))
}

#[tokio::test(flavor = "multi_thread")]
async fn chat_fails_when_interrupted_and_resumes_from_its_history() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let hang = Arc::new(Hang::default());
    let provider = Arc::new(ScriptedProvider::new([hang_step()]));
    let handle = harness
        .spawn(agent(&provider, Chat::new(turns()), &hang))
        .prompt("go")
        .execute()
        .await
        .unwrap();
    hang.0.notified().await;
    handle.interrupt(None).unwrap();
    assert!(matches!(handle.join().await, Err(Error::Interrupted)));
    assert_eq!(result_of(&handle, "h1"), "cancelled");

    let provider = Arc::new(ScriptedProvider::new([Step::text("resumed")]));
    let resumed = agent(&provider, Chat::new(turns()), &hang);
    let resumed = harness.resume(handle.id(), resumed).prompt("again").execute().await.unwrap();
    assert_eq!(resumed.join().await.unwrap().text(), "resumed");
    check_tool_pairing(&provider.requests()[0].messages).unwrap();
    harness.shutdown().await;
}

/// Waits until `events` has seen an interrupt journaled.
async fn journaled_interrupt(events: &mut Events) {
    while !matches!(&*events.recv().await.unwrap(), Event::AgentInterrupted(_)) {}
}

/// Waits until agent `id` waits for input.
async fn waiting_for_input(harness: &Harness, id: AgentId) {
    let waiting =
        || harness.live_agents().iter().any(|agent| agent.id == id && agent.waiting_for_input);
    tokio::time::timeout(Duration::from_secs(5), async {
        while !waiting() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the agent waits for input");
}

/// Waits until `events` has seen `n` text deltas.
async fn text_deltas(events: &mut Events, n: usize) {
    let mut seen = 0;
    while seen < n {
        if let Event::TextDelta(_) = &*events.recv().await.unwrap() {
            seen += 1;
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn chat_resumed_with_a_prompt_sees_the_cut_off_reply_and_note() {
    let harness = Harness::builder(Arc::new(MemoryJournal::new())).build();
    let mut events = harness.subscribe(NonZeroUsize::new(1024).unwrap());
    let provider = Arc::new(ScriptedProvider::new([Step::text("partial answer").stall_after(7)]));
    let chat = Agent::new(provider, Arc::new(Chat::new(turns())));
    let handle = harness.spawn(chat).prompt("go").execute().await.unwrap();
    text_deltas(&mut events, 7).await;
    handle.interrupt(Some(text_content("shorter, please"))).unwrap();
    assert!(matches!(handle.join().await, Err(Error::Interrupted)));

    let provider = Arc::new(ScriptedProvider::new([Step::text("resumed")]));
    let chat = Agent::new(provider.clone(), Arc::new(Chat::new(turns())));
    let resumed = harness.resume(handle.id(), chat).prompt("again").execute().await.unwrap();
    assert_eq!(resumed.join().await.unwrap().text(), "resumed");
    let sent: Vec<(Role, String)> =
        provider.requests()[0].messages.iter().map(|m| (m.role, m.text())).collect();
    let expected = [
        (Role::User, "go"),
        (Role::Assistant, "partial"),
        (Role::User, "shorter, please"),
        (Role::User, "again"),
    ];
    assert_eq!(sent, expected.map(|(role, text)| (role, text.to_string())));
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_service_resumed_after_an_interrupt_waits_for_a_delivery() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let mut events = harness.subscribe(NonZeroUsize::new(1024).unwrap());
    let hang = Arc::new(Hang::default());
    let provider = Arc::new(ScriptedProvider::new([hang_step()]));
    let service = agent(&provider, Service::new(Arc::new(Chat::new(turns()))), &hang);
    let handle = harness.spawn(service).prompt("first").execute().await.unwrap();
    hang.0.notified().await;
    handle.interrupt(None).unwrap();
    journaled_interrupt(&mut events).await;
    harness.shutdown().await;

    let harness = Harness::builder(journal).build();
    let provider = Arc::new(ScriptedProvider::new([Step::text("answer")]));
    let service = agent(&provider, Service::new(Arc::new(Chat::new(turns()))), &hang);
    let resumed = harness.resume(handle.id(), service).execute().await.unwrap();
    let reply = harness.endpoint().request(resumed.id(), text_content("q"), Duration::MAX).await;
    assert_eq!(reply.unwrap().text(), "answer");
    assert_eq!(provider.calls(), 1, "the interrupted input is not served again");
    resumed.close_inbox();
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn collaborative_resumed_after_an_interrupt_waits_for_a_delivery() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let mut events = harness.subscribe(NonZeroUsize::new(1024).unwrap());
    let hang = Arc::new(Hang::default());
    let provider = Arc::new(ScriptedProvider::new([hang_step()]));
    let handle = harness
        .spawn(agent(&provider, Collaborative::new(turns()), &hang))
        .prompt("work")
        .execute()
        .await
        .unwrap();
    hang.0.notified().await;
    handle.interrupt(None).unwrap();
    journaled_interrupt(&mut events).await;
    harness.shutdown().await;

    let harness = Harness::builder(journal).build();
    let provider = Arc::new(ScriptedProvider::new([Step::text("done")]));
    let collaborative = agent(&provider, Collaborative::new(turns()), &hang);
    let resumed = harness.resume(handle.id(), collaborative).execute().await.unwrap();
    waiting_for_input(&harness, resumed.id()).await;
    assert_eq!(provider.calls(), 0, "it waits for a delivery before calling the model");
    harness.endpoint().send(resumed.id(), text_content("more")).unwrap();
    assert_eq!(resumed.join().await.unwrap().text(), "done");
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn chat_resumed_without_input_after_an_interrupt_fails_without_calling_the_model() {
    let harness = Harness::builder(Arc::new(MemoryJournal::new())).build();
    let hang = Arc::new(Hang::default());
    let provider = Arc::new(ScriptedProvider::new([hang_step()]));
    let chat = agent(&provider, Chat::new(turns()), &hang);
    let handle = harness.spawn(chat).prompt("go").execute().await.unwrap();
    hang.0.notified().await;
    handle.interrupt(None).unwrap();
    assert!(matches!(handle.join().await, Err(Error::Interrupted)));

    let provider = Arc::new(ScriptedProvider::new([Step::text("ran again")]));
    let chat = agent(&provider, Chat::new(turns()), &hang);
    let resumed = harness.resume(handle.id(), chat).execute().await.unwrap();
    assert!(matches!(resumed.join().await, Err(Error::Interrupted)));
    assert_eq!(provider.calls(), 0);
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn structured_output_resumed_without_input_after_an_interrupt_fails_again() {
    let harness = Harness::builder(Arc::new(MemoryJournal::new())).build();
    let hang = Arc::new(Hang::default());
    let structured = |provider: &Arc<ScriptedProvider>| {
        let policy = StructuredOutput::<u32>::new(turns(), NonZeroU32::new(3).unwrap());
        agent(provider, policy, &hang)
    };
    let provider = Arc::new(ScriptedProvider::new([hang_step()]));
    let handle = harness.spawn(structured(&provider)).prompt("n").execute().await.unwrap();
    hang.0.notified().await;
    handle.interrupt(None).unwrap();
    assert!(matches!(handle.join().await, Err(Error::Interrupted)));

    let provider = Arc::new(ScriptedProvider::new([Step::text("7")]));
    let resumed = harness.resume(handle.id(), structured(&provider)).execute().await.unwrap();
    assert!(matches!(resumed.join().await, Err(Error::Interrupted)));
    assert_eq!(provider.calls(), 0);
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn structured_output_fails_when_interrupted() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let hang = Arc::new(Hang::default());
    let provider = Arc::new(ScriptedProvider::new([hang_step()]));
    let policy = StructuredOutput::<u32>::new(turns(), NonZeroU32::new(3).unwrap());
    let structured = agent(&provider, policy, &hang);
    let handle = harness.spawn(structured).prompt("n").execute().await.unwrap();
    hang.0.notified().await;
    handle.interrupt(None).unwrap();
    assert!(matches!(handle.join().await, Err(Error::Interrupted)));
    check_tool_pairing(&handle.snapshot().history).unwrap();
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn service_answers_an_interrupted_request_with_an_error_and_serves_the_next() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let main = harness.endpoint();
    let hang = Arc::new(Hang::default());
    let provider = Arc::new(ScriptedProvider::new([
        hang_step(),
        Step::tool_use("h2", "hang", json!({})),
        Step::text("second answer"),
    ]));
    let service = agent(&provider, Service::new(Arc::new(Chat::new(turns()))), &hang);
    let handle = harness.spawn(service).prompt("first").execute().await.unwrap();
    hang.0.notified().await;
    handle.interrupt(None).unwrap();

    let request = main.request(handle.id(), text_content("q1"), Duration::MAX);
    let interrupt = async {
        hang.0.notified().await;
        handle.interrupt(None).unwrap();
    };
    let (reply, ()) = tokio::join!(request, interrupt);
    assert!(matches!(&reply, Err(Error::ErrorReply(e)) if matches!(**e, Error::Interrupted)));

    let reply = main.request(handle.id(), text_content("q2"), Duration::MAX).await.unwrap();
    assert_eq!(reply.text(), "second answer");
    handle.close_inbox();
    assert_eq!(handle.join().await.unwrap().text(), "second answer");
    check_tool_pairing(&handle.snapshot().history).unwrap();
    assert_eq!(
        result_of(&handle, "h1"),
        "cancelled",
        "interrupting its first request did not end it"
    );
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn collaborative_waits_for_a_delivery_after_an_interrupt() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let main = harness.endpoint();
    let hang = Arc::new(Hang::default());
    let provider = Arc::new(ScriptedProvider::new([hang_step(), Step::text("done")]));
    let policy = Collaborative::new(turns());
    let collaborative = agent(&provider, policy, &hang);
    let handle = harness.spawn(collaborative).prompt("work").execute().await.unwrap();
    hang.0.notified().await;
    handle.interrupt(None).unwrap();
    waiting_for_input(&harness, handle.id()).await;
    assert_eq!(provider.calls(), 1, "it waits for a delivery before calling the model again");

    main.send(handle.id(), text_content("more")).unwrap();
    assert_eq!(handle.join().await.unwrap().text(), "done");
    assert_eq!(result_of(&handle, "h1"), "cancelled");
    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].messages.last().unwrap().text(), "more");
    check_tool_pairing(&requests[1].messages).unwrap();
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn close_then_interrupt_finishes_a_service_now() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let main = harness.endpoint();
    let hang = Arc::new(Hang::default());
    let provider = Arc::new(ScriptedProvider::new([hang_step(), Step::text("unused")]));
    let service = agent(&provider, Service::new(Arc::new(Chat::new(turns()))), &hang);
    let handle = harness.spawn(service).execute().await.unwrap();
    let id = handle.id();
    let ask = |q: &'static str| main.request(id, text_content(q), Duration::MAX);
    let finish = async {
        hang.0.notified().await;
        handle.close_inbox();
        handle.interrupt(None).unwrap();
    };
    let (q1, q2, q3, ()) = tokio::join!(ask("q1"), ask("q2"), ask("q3"), finish);

    assert!(
        matches!(&q1, Err(Error::ErrorReply(e)) if matches!(**e, Error::Interrupted)),
        "{q1:?}"
    );
    assert!(matches!(q2, Err(Error::NoReply(_))), "{q2:?}");
    assert!(matches!(q3, Err(Error::NoReply(_))), "{q3:?}");
    assert_eq!(handle.join().await.unwrap().text(), "");
    assert_eq!(provider.calls(), 1);
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn close_then_interrupt_finishes_collaborative_now() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let main = harness.endpoint();
    let hang = Arc::new(Hang::default());
    let provider = Arc::new(ScriptedProvider::new([hang_step(), Step::text("unused")]));
    let collaborative = agent(&provider, Collaborative::new(turns()), &hang);
    let handle = harness.spawn(collaborative).prompt("work").execute().await.unwrap();
    hang.0.notified().await;
    main.send(handle.id(), text_content("queued")).unwrap();
    handle.close_inbox();
    handle.interrupt(None).unwrap();

    handle.join().await.unwrap();
    assert_eq!(provider.calls(), 1, "the queued delivery is not taken");
    assert_eq!(result_of(&handle, "h1"), "cancelled");
    harness.shutdown().await;
}

/// Runs `inner`; after its first answer, closes its own inbox and interrupts itself, as a caller's
/// `close_inbox` then `interrupt` landing between two serves would.
struct CloseThenInterruptAfterFirst(Chat, std::sync::atomic::AtomicBool);

#[async_trait]
impl Policy for CloseThenInterruptAfterFirst {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "CloseThenInterruptAfterFirst".into()
    }

    async fn run(&self, session: &mut Session) -> harness_core::Result<Arc<Message>> {
        let answer = self.0.run(session).await?;
        if !self.1.swap(true, std::sync::atomic::Ordering::SeqCst) {
            let me = session.cx().agent_id();
            session.cx().close_inbox(me).unwrap();
            session.cx().interrupt(me, None).unwrap();
        }
        Ok(answer)
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn close_then_interrupt_between_serves_finishes_a_service_now() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let main = harness.endpoint();
    let provider = Arc::new(ScriptedProvider::new([Step::text("a1"), Step::text("a2")]));
    let inner = CloseThenInterruptAfterFirst(Chat::new(turns()), Default::default());
    let service = Agent::new(provider.clone(), Arc::new(Service::new(Arc::new(inner))));
    let reservation = harness.reserve_inbox();
    let id = reservation.id();
    let q1 = main.request(id, text_content("q1"), Duration::MAX);
    let q2 = main.request(id, text_content("q2"), Duration::MAX);
    let spawn = async {
        tokio::task::yield_now().await;
        harness.spawn(service).inbox(&reservation).execute().await.unwrap()
    };
    let (q1, q2, handle) = tokio::join!(q1, q2, spawn);

    assert_eq!(q1.unwrap().text(), "a1");
    assert!(matches!(q2, Err(Error::NoReply(_))), "{q2:?}");
    assert_eq!(handle.join().await.unwrap().text(), "a1");
    assert_eq!(provider.calls(), 1);
    let journaled = journal.events_of(id);
    let interrupts = journaled.iter().filter(|e| matches!(***e, Event::AgentInterrupted(_)));
    assert_eq!(interrupts.count(), 1, "the interrupt is journaled when the service finishes");
    harness.shutdown().await;
}

/// Interrupts its own agent on its `n`th run, then waits until its call is stopped.
struct InterruptOn(u32, std::sync::atomic::AtomicU32);

#[async_trait]
impl Middleware<ContextUpdate> for InterruptOn {
    async fn handle(
        &self,
        req: ContextUpdateReq,
        next: Next<ContextUpdate>,
    ) -> harness_core::Result<Vec<Arc<Message>>> {
        if self.1.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1 == self.0 {
            req.cx.interrupt(req.cx.agent_id(), None).unwrap();
            req.cx.cancel_token().cancelled().await;
            return Err(Error::Cancelled);
        }
        next.run(req).await
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn collaborative_survives_an_interrupt_that_stops_build_request() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let mut events = harness.subscribe(NonZeroUsize::new(1024).unwrap());
    let provider = Arc::new(ScriptedProvider::new([
        Step::tool_use("c1", "echo", json!({"text": "a"})),
        Step::text("unused"),
    ]));
    let interrupt = InterruptOn(2, std::sync::atomic::AtomicU32::new(0));
    let collaborative = Agent::new(provider.clone(), Arc::new(Collaborative::new(turns())))
        .tool(Arc::new(EchoTool))
        .layer_context(Arc::new(interrupt));
    let handle = harness.spawn(collaborative).prompt("go").execute().await.unwrap();
    journaled_interrupt(&mut events).await;
    waiting_for_input(&harness, handle.id()).await;
    assert_eq!(provider.calls(), 1, "it waits for a delivery");

    handle.close_inbox();
    let last = handle.join().await.unwrap();
    assert_eq!(last.tool_uses()[0].id, "c1");
    harness.shutdown().await;
}

/// Yield `n` times, to interrupt at a point that varies with `n`: in later iterations of a race,
/// the interrupt lands later in the work or after its end.
async fn yields(n: u64) {
    for _ in 0..n {
        tokio::task::yield_now().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_interrupt_racing_the_end_of_a_chat_answer_leaves_a_history_that_resumes() {
    for i in 0..60 {
        let journal = Arc::new(MemoryJournal::new());
        let harness = Harness::builder(journal.clone()).build();
        let provider = Arc::new(ScriptedProvider::new([
            Step::tool_use("c1", "echo", json!({"text": "a"})),
            Step::text("done"),
        ]));
        let chat = Agent::new(provider, Arc::new(Chat::new(turns()))).tool(Arc::new(EchoTool));
        let handle = harness.spawn(chat).prompt("go").execute().await.unwrap();
        yields(i * i).await;
        handle.interrupt(None).unwrap();
        let interrupted = match handle.join().await {
            Ok(answer) => {
                assert_eq!(answer.text(), "done");
                false
            }
            Err(Error::Interrupted) => true,
            Err(e) => panic!("iteration {i}: {e}"),
        };
        check_tool_pairing(&handle.snapshot().history).unwrap();
        let journaled = journal.events_of(handle.id());
        let interrupts = journaled.iter().filter(|e| matches!(***e, Event::AgentInterrupted(_)));
        assert_eq!(interrupts.count(), usize::from(interrupted), "iteration {i}");

        let provider = Arc::new(ScriptedProvider::new([Step::text("resumed")]));
        let resumed =
            Agent::new(provider.clone(), Arc::new(Chat::new(turns()))).tool(Arc::new(EchoTool));
        let resume = harness.resume(handle.id(), resumed);
        let resume = if interrupted { resume.prompt("again") } else { resume };
        let answer = resume.execute().await.unwrap().join().await.unwrap();
        assert_eq!(answer.text(), if interrupted { "resumed" } else { "done" });
        if interrupted {
            check_tool_pairing(&provider.requests()[0].messages).unwrap();
        }
        harness.shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_interrupt_racing_the_end_of_a_service_answer_leaves_it_serving() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let main = harness.endpoint();
    let steps = (0..120).map(|i| Step::text(format!("answer {i}")));
    let provider = Arc::new(ScriptedProvider::new(steps));
    let service = Agent::new(provider, Arc::new(Service::new(Arc::new(Chat::new(turns())))));
    let handle = harness.spawn(service).execute().await.unwrap();
    for i in 0..60 {
        let request = main.request(handle.id(), text_content("q"), Duration::MAX);
        let interrupt = async {
            yields(i * 3).await;
            handle.interrupt(None).unwrap();
        };
        match tokio::join!(request, interrupt).0 {
            Ok(reply) => assert!(reply.text().starts_with("answer"), "{}", reply.text()),
            Err(Error::ErrorReply(e)) => assert!(matches!(*e, Error::Interrupted), "{e}"),
            Err(e) => panic!("iteration {i}: {e}"),
        }
    }
    let reply = main.request(handle.id(), text_content("last"), Duration::MAX).await.unwrap();
    assert!(reply.text().starts_with("answer"));
    handle.close_inbox();
    handle.join().await.unwrap();
    check_tool_pairing(&handle.snapshot().history).unwrap();
    harness.shutdown().await;
}

fn turns() -> Turns {
    Turns {
        on_max_tokens: OnMaxTokens::Fail,
        max_turns: None,
        max_tool_concurrency: NonZeroUsize::new(16).unwrap(),
    }
}
