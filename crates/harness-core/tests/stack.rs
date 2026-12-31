//! Nothing takes stack in the length of a run, the depth of a tree or that of a value. Overflowing
//! it aborts the process, so each test runs in one of its own.

mod common;

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use common::in_own_process;
use common::policy;
use common::provider;
use futures::FutureExt;
use harness_core::Agent;
use harness_core::AgentId;
use harness_core::Content;
use harness_core::Cx;
use harness_core::DynTool;
use harness_core::Error;
use harness_core::Harness;
use harness_core::Lifetime;
use harness_core::Message;
use harness_core::ModelParams;
use harness_core::ModelRequest;
use harness_core::NoopJournal;
use harness_core::Outcome;
use harness_core::Role;
use harness_core::StopReason;
use harness_core::ToolError;
use harness_core::ToolSpec;
use harness_core::ToolValue;
use harness_core::Usage;
use harness_core::middleware::Middleware;
use harness_core::middleware::ModelCall;
use harness_core::middleware::ModelCallReq;
use harness_core::middleware::Next;
use harness_core::text_content;
use serde_json::Value;
use serde_json::json;

struct Answers;

#[async_trait]
impl Middleware<ModelCall> for Answers {
    async fn handle(&self, _: ModelCallReq, _: Next<ModelCall>) -> harness_core::Result<Outcome> {
        let message = Arc::new(Message::assistant("ok"));
        Ok(Outcome::new(message, StopReason::EndTurn, Usage::default()))
    }
}

#[test]
fn a_long_run_of_samples_ends() {
    if !in_own_process("a_long_run_of_samples_ends") {
        return;
    }
    let samples = 20_000;
    let runs = policy(move |session| {
        async move {
            let request = ModelRequest {
                messages: session.history().to_vec(),
                tools: Vec::new(),
                params: ModelParams::default(),
            };
            for _ in 0..samples {
                session.sample(request.clone()).await?;
            }
            Ok(Arc::new(Message::assistant("done")))
        }
        .boxed()
    });
    let agent = Agent::new(provider([]), runs).layer_model(Arc::new(Answers));
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    rt.block_on(async {
        let harness = Harness::builder(Arc::new(NoopJournal)).build();
        let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
        handle.join().await.unwrap();
        harness.shutdown().await;
    });
}

/// Waits to be cancelled, once `levels` more agents run below it.
fn nested(levels: usize, bottom: Arc<tokio::sync::Notify>) -> Agent {
    let runs = policy(move |session| {
        let bottom = bottom.clone();
        async move {
            if levels == 0 {
                bottom.notify_one();
            } else {
                let child = nested(levels - 1, bottom);
                session.cx().spawn(child, Lifetime::Agent).execute().await?;
            }
            session.cx().cancel_token().cancelled().await;
            Err(Error::Cancelled)
        }
        .boxed()
    });
    Agent::new(provider([]), runs)
}

#[test]
fn a_deep_tree_is_cancelled() {
    if !in_own_process("a_deep_tree_is_cancelled") {
        return;
    }
    let levels = 2_000;
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    rt.block_on(async {
        let harness = Harness::builder(Arc::new(NoopJournal)).build();
        let bottom = Arc::new(tokio::sync::Notify::new());
        let handle = harness.spawn(nested(levels, bottom.clone())).execute().await.unwrap();
        bottom.notified().await;
        // From a task, whose stack is that of a worker thread.
        let cancelled = handle.clone();
        tokio::spawn(async move { cancelled.cancel() }).await.unwrap();
        assert!(handle.join().await.is_err());
        harness.shutdown().await;
    });
}

/// Its runtime, which runs the agents, is gone at once, so each is ended by whoever finds it over.
#[test]
fn a_deep_tree_that_loses_its_tasks_ends() {
    if !in_own_process("a_deep_tree_that_loses_its_tasks_ends") {
        return;
    }
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let (harness, handle) = rt.block_on(async {
        let harness = Harness::builder(Arc::new(NoopJournal)).build();
        let bottom = Arc::new(tokio::sync::Notify::new());
        let handle = harness.spawn(nested(2_000, bottom.clone())).execute().await.unwrap();
        bottom.notified().await;
        (harness, handle)
    });
    std::thread::spawn(move || drop(rt)).join().unwrap();
    futures::executor::block_on(async {
        assert!(handle.join().await.is_err());
        harness.shutdown().await;
    });
}

/// Content that nests far too deep to be dropped as it is.
fn deep() -> Content {
    ToolValue::Json(deep_json()).into_content()
}

fn deep_json() -> Value {
    (0..200_000).fold(json!(0), |value, _| Value::Array(vec![value]))
}

fn refused<T>(result: harness_core::Result<T>) {
    match result {
        Err(Error::Failed(why) | Error::InvalidSpawn(why) | Error::InvalidTools(why)) => {
            assert!(why.contains("levels deep"), "{why}")
        }
        Err(other) => panic!("{other:?}"),
        Ok(_) => panic!("it was taken"),
    }
}

/// An interrupt's note, a pushed message, a tool's value and a policy's result that nest too deep
/// are refused and taken apart. The content of a delivery is dropped by core just the same.
#[test]
fn a_delivery_that_nests_too_deep_is_refused_or_dropped_safely() {
    if !in_own_process("a_delivery_that_nests_too_deep_is_refused_or_dropped_safely") {
        return;
    }
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    rt.block_on(async {
        let harness = Harness::builder(Arc::new(NoopJournal)).build();
        let runs = policy(|_| async { Ok(Arc::new(Message::assistant("done"))) }.boxed());
        let inbox = harness.reserve_inbox();
        refused(harness.endpoint().send(inbox.id(), deep()));
        let agent = Agent::new(provider([]), runs);
        let handle = harness.spawn(agent).inbox(&inbox).execute().await.unwrap();
        handle.join().await.unwrap();
        harness.shutdown().await;
    });
}

/// Whoever sends it, and whether or not it would reach anybody.
#[test]
fn a_message_between_agents_that_nests_too_deep_is_refused() {
    if !in_own_process("a_message_between_agents_that_nests_too_deep_is_refused") {
        return;
    }
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    rt.block_on(async {
        let harness = Harness::builder(Arc::new(NoopJournal)).build();
        let runs = policy(|session| {
            async move {
                let cx = session.cx().clone();
                let asked = cx.wait_for_delivery().await.map(|()| session.try_recv())??.unwrap();
                for to in [asked.from(), cx.agent_id(), AgentId::new()] {
                    refused(cx.send(to, deep()));
                    refused(cx.request(to, deep(), Duration::MAX).await);
                }
                refused(cx.reply(&asked, deep()));
                cx.reply(&asked, text_content("it still waits"))?;
                refused(cx.reply(&asked, deep()));
                Ok(Arc::new(Message::assistant("done")))
            }
            .boxed()
        });
        let handle = harness.spawn(Agent::new(provider([]), runs)).execute().await.unwrap();
        let (me, other) = (harness.endpoint(), harness.endpoint());
        for to in [other.id(), AgentId::new()] {
            refused(me.request(to, deep(), Duration::MAX).await);
        }
        let ask = me.request(other.id(), text_content("q"), Duration::MAX);
        let answer = async {
            let asked = other.recv().await.unwrap();
            refused(other.reply(&asked, deep()));
            other.reply(&asked, text_content("a")).unwrap();
        };
        assert_eq!(tokio::join!(ask, answer).0.unwrap().text(), "a");
        let answer = me.request(handle.id(), text_content("q"), Duration::MAX).await;
        assert_eq!(answer.unwrap().text(), "it still waits");
        handle.join().await.unwrap();
        harness.shutdown().await;
    });
}

/// What a request brings beside the history, and what an agent is given for every request.
#[test]
fn a_model_request_that_nests_too_deep_is_refused() {
    if !in_own_process("a_model_request_that_nests_too_deep_is_refused") {
        return;
    }
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    rt.block_on(async {
        let harness = Harness::builder(Arc::new(NoopJournal)).build();
        let deep_params = || ModelParams {
            extra: [("deep".into(), deep_json())].into_iter().collect(),
            ..Default::default()
        };
        let runs = policy(move |session| {
            async move {
                let empty = || ModelRequest {
                    messages: Vec::new(),
                    tools: Vec::new(),
                    params: ModelParams::default(),
                };
                let messages = vec![Arc::new(Message::new(Role::User, deep()))];
                refused(session.sample(ModelRequest { messages, ..empty() }).await);
                refused(session.sample(ModelRequest { params: deep_params(), ..empty() }).await);
                let tool = ToolSpec {
                    name: "deep".into(),
                    description: String::new(),
                    input_schema: deep_json(),
                };
                refused(session.call(ModelRequest { tools: vec![tool], ..empty() }).await);
                Ok(session.sample(empty()).await?.message)
            }
            .boxed()
        });
        let agent = Agent::new(provider([]), runs).layer_model(Arc::new(Answers));
        refused(harness.spawn(agent.clone().params(deep_params())).execute().await);
        refused(harness.spawn(agent.clone().tool(Arc::new(DeepSchema))).execute().await);
        let handle = harness.spawn(agent).execute().await.unwrap();
        assert_eq!(handle.join().await.unwrap().text(), "ok");
        harness.shutdown().await;
    });
}

/// Each hop passes on, as its own error, the one its last request failed with.
#[test]
fn an_error_that_many_replies_pass_on_is_dropped_safely() {
    if !in_own_process("an_error_that_many_replies_pass_on_is_dropped_safely") {
        return;
    }
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    rt.block_on(async {
        let harness = Harness::builder(Arc::new(NoopJournal)).build();
        let (asker, answerer) = (harness.endpoint(), harness.endpoint());
        let mut error = Error::Failed("first".into());
        for _ in 0..200_000 {
            let ask = asker.request(answerer.id(), text_content("q"), Duration::MAX);
            let answer = async {
                let asked = answerer.recv().await.unwrap();
                answerer.reply_error(&asked, error.clone()).unwrap();
            };
            error = tokio::join!(ask, answer).0.unwrap_err();
        }
        let Error::ErrorReply(first) = &error else { panic!("{error}") };
        assert!(matches!(&**first, Error::Failed(text) if text == "first"), "{first}");
        drop(error);
        harness.shutdown().await;
    });
}

struct DeepSchema;

#[async_trait]
impl DynTool for DeepSchema {
    fn spec(&self) -> ToolSpec {
        let input_schema = Value::Object([("deep".into(), deep_json())].into_iter().collect());
        ToolSpec { name: "deep".into(), description: String::new(), input_schema }
    }
    fn output_schema(&self) -> Value {
        json!({})
    }
    async fn invoke(&self, _: Value, _: Cx) -> Result<ToolValue, ToolError> {
        unreachable!("no agent has it")
    }
}
