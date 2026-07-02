//! Tool wrapper that gates a tool call on user/policy approval. This is a `Tool` wrapper,
//! not a `Middleware<ToolCall>`, per the spec — applies to a single tool.

use std::sync::Arc;

use async_trait::async_trait;
use harness_core::content::Content;
use harness_core::context::Cx;
use harness_core::error::Result;
use harness_core::tool::Tool;
use serde_json::Value;

#[async_trait]
pub trait Approver: Send + Sync {
    async fn approve(&self, name: &str, input: &Value) -> bool;
}

pub struct Approval {
    pub inner: Arc<dyn Tool>,
    pub approver: Arc<dyn Approver>,
}

impl Approval {
    pub fn new(inner: Arc<dyn Tool>, approver: Arc<dyn Approver>) -> Arc<Self> {
        Arc::new(Self { inner, approver })
    }
}

#[async_trait]
impl Tool for Approval {
    fn name(&self) -> &str {
        self.inner.name()
    }
    fn schema(&self) -> Value {
        self.inner.schema()
    }
    async fn call(&self, input: Value, cx: Cx) -> Result<Content> {
        if !self.approver.approve(self.inner.name(), &input).await {
            return Ok(vec![Box::new(harness_core::content::Text {
                text: "approval denied".into(),
            })]);
        }
        self.inner.call(input, cx).await
    }
}
