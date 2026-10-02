//! Runs a `ModelCall` middleware directly, without an agent, against a terminal that records the
//! requests it receives.

#![allow(dead_code)]

use std::sync::Arc;
use std::sync::Mutex;

use async_trait::async_trait;
use harness_core::Cx;
use harness_core::Harness;
use harness_core::Message;
use harness_core::Middleware;
use harness_core::ModelCall;
use harness_core::ModelCallReq;
use harness_core::ModelParams;
use harness_core::Next;
use harness_core::Outcome;
use harness_core::Request;
use harness_core::StopReason;
use harness_core::Terminal;
use harness_core::Usage;
use harness_testing::ScriptedProvider;

/// A model-call terminal that answers every call with `"ok"` and `usage`, and records requests.
#[derive(Default)]
pub struct Recorder {
    pub usage: Usage,
    requests: Mutex<Vec<Request>>,
}

impl Recorder {
    pub fn with_usage(usage: Usage) -> Arc<Self> {
        Arc::new(Self { usage, requests: Mutex::default() })
    }

    pub fn requests(&self) -> Vec<Request> {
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
        Ok(Outcome {
            message: Arc::new(Message::assistant("ok")),
            stop: StopReason::EndTurn,
            usage: self.usage,
        })
    }
}

/// Runs `request` through `mw` and then `terminal`, as a model call by a test agent of `harness`.
pub async fn call(
    harness: &Harness,
    mw: Arc<dyn Middleware<ModelCall>>,
    terminal: Arc<Recorder>,
    request: Request,
) -> harness_core::Result<Outcome> {
    let req = ModelCallReq {
        request,
        provider: ScriptedProvider::new(Vec::new()),
        cx: Cx::for_test(harness),
    };
    Next::new(Arc::from([mw]), terminal).run(req).await
}

pub fn request(messages: Vec<Arc<Message>>) -> Request {
    Request { messages, tools: Vec::new(), params: ModelParams::default() }
}

/// `out` without the marker [`Compact`](harness_middleware::Compact) adds when it drops messages,
/// checking that the marker is there exactly when messages of `input` are missing, and counts them.
pub fn strip_marker(input: &[Arc<Message>], mut out: Vec<Arc<Message>>) -> Vec<Arc<Message>> {
    let marker = out.iter().position(|m| {
        m.role == harness_core::Role::User && m.text().ends_with(" earlier messages omitted]")
    });
    match marker {
        Some(i) => {
            let marker = out.remove(i);
            let omitted = input.len() - out.len();
            assert_eq!(marker.text(), format!("[{omitted} earlier messages omitted]"));
        }
        None => assert_eq!(out.len(), input.len(), "messages were dropped without a marker"),
    }
    out
}
