//! Session invariants: every tool use in the history gets answered, the history stays valid
//! provider input, and agents emit only their own telemetry.

use std::sync::Arc;

use async_trait::async_trait;
use harness_core::Agent;
use harness_core::AgentId;
use harness_core::Cx;
use harness_core::Error;
use harness_core::Harness;
use harness_core::Message;
use harness_core::MessageAppended;
use harness_core::Middleware;
use harness_core::ModelCall;
use harness_core::ModelCallReq;
use harness_core::Next;
use harness_core::ObserverLagged;
use harness_core::Outcome;
use harness_core::Policy;
use harness_core::Result;
use harness_core::Role;
use harness_core::Session;
use harness_core::StopReason;
use harness_core::TextDelta;
use harness_core::ToolUse;
use harness_core::project;
use harness_testing::EchoTool;
use harness_testing::MemoryJournal;
use harness_testing::ScriptedProvider;
use harness_testing::Step;
use harness_testing::check_tool_pairing;
use serde_json::json;

/// Steps once and returns the reply.
struct StepOnce;

#[async_trait]
impl Policy for StepOnce {
    async fn run(&self, mut session: Session) -> Result<Arc<Message>> {
        Ok(session.step(session.build_request()).await?.message)
    }
}

/// Runs `agent` under a journal and returns its result and journaled history.
async fn run(agent: Agent) -> (Result<Arc<Message>>, Vec<Arc<Message>>) {
    let journal = MemoryJournal::new();
    let harness = Harness::builder().journal(journal.clone()).build();
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    let id = handle.id();
    let result = handle.join().await;
    harness.shutdown().await;
    let history = project(journal.records().into_iter().filter(|r| r.event.agent() == Some(id)));
    (result, history)
}

#[tokio::test(flavor = "multi_thread")]
async fn step_dispatches_tool_uses_whatever_the_stop_reason() {
    for stop in [StopReason::EndTurn, StopReason::MaxTokens, StopReason::Other("x".into())] {
        let provider = ScriptedProvider::new(vec![
            Step::tool_call("c1", "echo", json!({"text": "hi"})).stop(stop.clone()),
        ]);
        let agent = Agent::new(provider, Arc::new(StepOnce)).tool(Arc::new(EchoTool));
        let (result, history) = run(agent).await;
        assert_eq!(result.unwrap().tool_uses().len(), 1, "{stop}");
        assert_eq!(history.last().unwrap().role, Role::Tool, "{stop}");
        check_tool_pairing(&history).unwrap_or_else(|e| panic!("{stop}: {e}"));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn tool_uses_added_by_middleware_are_dispatched() {
    struct AddToolUse;
    #[async_trait]
    impl Middleware<ModelCall> for AddToolUse {
        async fn handle(&self, req: ModelCallReq, next: Next<ModelCall>) -> Result<Outcome> {
            let mut outcome = next.run(req).await?;
            let mut message = (*outcome.message).clone();
            let tool_use = ToolUse { id: "added".into(), name: "echo".into(), input: json!({}) };
            message.content.push(Box::new(tool_use));
            outcome.message = Arc::new(message);
            Ok(outcome)
        }
    }

    let provider = ScriptedProvider::new(vec![Step::text("plain")]);
    let agent = Agent::new(provider, Arc::new(StepOnce))
        .tool(Arc::new(EchoTool))
        .layer_model(Arc::new(AddToolUse));
    let (result, history) = run(agent).await;
    assert_eq!(result.unwrap().tool_uses()[0].id, "added");
    check_tool_pairing(&history).unwrap();
    assert_eq!(history.last().unwrap().role, Role::Tool);
}

#[tokio::test(flavor = "multi_thread")]
async fn call_and_push_refuse_to_run_past_unanswered_tool_uses() {
    /// Calls the model twice without dispatching in between.
    struct CallTwice;
    #[async_trait]
    impl Policy for CallTwice {
        async fn run(&self, mut session: Session) -> Result<Arc<Message>> {
            session.call(session.build_request()).await?;
            let pushed = session.push(Message::user("more")).await;
            assert!(matches!(pushed, Err(Error::UnansweredToolUses(_))), "{pushed:?}");
            Ok(session.call(session.build_request()).await?.message)
        }
    }

    let provider = ScriptedProvider::new(vec![
        Step::tool_call("c1", "echo", json!({"text": "hi"})),
        Step::text("never"),
    ]);
    let agent = Agent::new(provider.clone(), Arc::new(CallTwice)).tool(Arc::new(EchoTool));
    let (result, history) = run(agent).await;
    match result {
        Err(Error::UnansweredToolUses(ids)) => assert_eq!(ids, vec!["c1".to_string()]),
        other => panic!("expected UnansweredToolUses, got {other:?}"),
    }
    assert_eq!(provider.calls(), 1, "the second call never reaches the provider");
    assert_eq!(history.len(), 2, "nothing is appended after the unanswered tool use");
}

#[tokio::test(flavor = "multi_thread")]
async fn emit_accepts_own_telemetry_and_rejects_durable_or_foreign_events() {
    let harness = Harness::builder().build();
    let mut events = harness.subscribe();
    let cx = Cx::for_test(&harness);
    let me = cx.agent_id();

    cx.emit(TextDelta { agent: me, text: "hi".into() }).unwrap();
    let received = events.recv().await.unwrap();
    assert!(received.as_any().downcast_ref::<TextDelta>().is_some());

    let durable = cx.emit(MessageAppended { agent: me, message: Arc::new(Message::user("x")) });
    assert!(matches!(durable, Err(Error::InvalidEvent(_))), "{durable:?}");
    let foreign = cx.emit(TextDelta { agent: AgentId::new(), text: "hi".into() });
    assert!(matches!(foreign, Err(Error::InvalidEvent(_))), "{foreign:?}");
    let runtime_wide = cx.emit(ObserverLagged { dropped: 1 });
    assert!(matches!(runtime_wide, Err(Error::InvalidEvent(_))), "{runtime_wide:?}");
    assert!(events.try_recv().is_err(), "rejected events are not emitted");
    harness.shutdown().await;
}
