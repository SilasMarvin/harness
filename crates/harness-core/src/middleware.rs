use std::sync::Arc;

use async_trait::async_trait;
use futures::future::BoxFuture;
use serde_json::Value;

use crate::content::Content;
use crate::content::ToolUse;
use crate::context::Cx;
use crate::error::Result;
use crate::provider::Request;
use crate::provider::StopReason;
use crate::runtime::Agent;
use crate::runtime::AgentHandle;
use crate::tool::Tool;

pub trait Operation: Send + Sync + 'static {
    type In: Send + 'static;
    type Out: Send + 'static;
}

pub struct ModelCall;
impl Operation for ModelCall {
    type In = Request;
    type Out = Outcome;
}

pub struct Spawn;
impl Operation for Spawn {
    type In = SpawnReq;
    type Out = AgentHandle;
}

pub struct ToolCall;
impl Operation for ToolCall {
    type In = ToolInvoke;
    type Out = Content;
}

#[derive(Debug, Clone)]
pub struct ToolUseRef {
    pub id: String,
    pub name: String,
    pub input: Value,
}

impl From<&ToolUse> for ToolUseRef {
    fn from(t: &ToolUse) -> Self {
        Self { id: t.id.clone(), name: t.name.clone(), input: t.input.clone() }
    }
}

#[derive(Clone)]
pub struct Outcome {
    pub message: std::sync::Arc<crate::content::Message>,
    pub stop: StopReason,
    pub tool_uses: Vec<ToolUseRef>,
    pub usage: crate::provider::Usage,
}

#[derive(Clone)]
pub struct SpawnReq {
    pub agent: Agent,
    pub seed: Vec<Arc<crate::content::Message>>,
    pub labels: std::collections::BTreeMap<String, String>,
    pub parent: crate::id::AgentId,
    pub depth: usize,
    pub live_agents: usize,
}

pub struct ToolInvoke {
    pub id: String,
    pub name: String,
    pub input: Value,
    pub tool: Arc<dyn Tool>,
}

#[async_trait]
pub trait Middleware<Op: Operation>: Send + Sync {
    async fn handle(&self, input: Op::In, cx: Cx, next: Next<Op>) -> Result<Op::Out>;
}

#[derive(Clone)]
pub struct Next<Op: Operation> {
    chain: Arc<[Arc<dyn Middleware<Op>>]>,
    terminal: Arc<dyn Terminal<Op>>,
}

impl<Op: Operation> Next<Op> {
    pub fn new(chain: Arc<[Arc<dyn Middleware<Op>>]>, terminal: Arc<dyn Terminal<Op>>) -> Self {
        Self { chain, terminal }
    }

    pub fn run(self, input: Op::In, cx: Cx) -> BoxFuture<'static, Result<Op::Out>> {
        Box::pin(async move {
            if let Some((head, rest)) = self.chain.split_first() {
                let next = Next { chain: Arc::from(rest), terminal: self.terminal };
                head.handle(input, cx, next).await
            } else {
                self.terminal.run(input, cx).await
            }
        })
    }
}

/// Build the standard outer-then-inner middleware chain. Runtime-level
/// middleware wraps per-agent middleware. Either half may be a `Vec`
/// (the shape used by `Agent`'s per-agent fields) or an `Arc<[...]>`
/// (the shape used by `RuntimeShared`'s runtime-level fields).
pub(crate) fn chained<Op: Operation>(
    outer: impl Into<Arc<[Arc<dyn Middleware<Op>>]>>,
    inner: impl Into<Arc<[Arc<dyn Middleware<Op>>]>>,
    terminal: Arc<dyn Terminal<Op>>,
) -> Next<Op> {
    let outer: Arc<[Arc<dyn Middleware<Op>>]> = outer.into();
    let inner: Arc<[Arc<dyn Middleware<Op>>]> = inner.into();
    let mut v: Vec<Arc<dyn Middleware<Op>>> = Vec::with_capacity(outer.len() + inner.len());
    v.extend(outer.iter().cloned());
    v.extend(inner.iter().cloned());
    Next::new(v.into(), terminal)
}

#[async_trait]
pub trait Terminal<Op: Operation>: Send + Sync {
    async fn run(&self, input: Op::In, cx: Cx) -> Result<Op::Out>;
}
