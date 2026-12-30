//! Runs a `ModelCall` middleware directly, without an agent, against a terminal that records the
//! requests it receives.

#![allow(dead_code)]

use std::sync::Arc;
use std::sync::Mutex;

use async_trait::async_trait;
use harness_core::Cx;
use harness_core::Harness;
use harness_core::Message;
use harness_core::ModelParams;
use harness_core::ModelRequest;
use harness_core::Outcome;
use harness_core::StopReason;
use harness_core::Usage;
use harness_core::middleware::Middleware;
use harness_core::middleware::ModelCall;
use harness_core::middleware::ModelCallReq;
use harness_core::middleware::Next;
use harness_core::middleware::Terminal;
use harness_testing::ScriptedProvider;

/// A model-call terminal that answers every call with `"ok"` and `usage`, and records requests.
#[derive(Default)]
pub struct Recorder {
    pub usage: Usage,
    requests: Mutex<Vec<ModelRequest>>,
}

impl Recorder {
    pub fn with_usage(usage: Usage) -> Arc<Self> {
        Arc::new(Self { usage, requests: Mutex::default() })
    }

    pub fn requests(&self) -> Vec<ModelRequest> {
        self.requests.lock().unwrap().clone()
    }

    pub fn calls(&self) -> usize {
        self.requests.lock().unwrap().len()
    }
}

#[async_trait]
impl Terminal<ModelCall> for Recorder {
    async fn run(&self, req: ModelCallReq) -> harness_core::Result<Outcome> {
        self.requests.lock().unwrap().push(req.request);
        Ok(Outcome::new(Arc::new(Message::assistant("ok")), StopReason::EndTurn, self.usage))
    }
}

/// Runs `request` through `mw` and then `terminal`, as a model call by a test agent of `harness`.
pub async fn call(
    harness: &Harness,
    mw: Arc<dyn Middleware<ModelCall>>,
    terminal: Arc<Recorder>,
    request: ModelRequest,
) -> harness_core::Result<Outcome> {
    let req = ModelCallReq {
        request,
        provider: Arc::new(ScriptedProvider::new(Vec::new())),
        turn: Some(1),
        cx: Cx::for_test(harness),
    };
    Next::new(Arc::from([mw]), terminal).run(req).await
}

pub fn request(messages: Vec<Arc<Message>>) -> ModelRequest {
    ModelRequest { messages, tools: Vec::new(), params: ModelParams::default() }
}
