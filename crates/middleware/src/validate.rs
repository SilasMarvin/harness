//! Output-filter Tool wrapper that validates a tool's return value via a predicate.

use std::sync::Arc;

use async_trait::async_trait;
use harness_core::content::Content;
use harness_core::content::Text;
use harness_core::context::Cx;
use harness_core::error::Result;
use harness_core::tool::Tool;
use serde_json::Value;

#[async_trait]
pub trait OutputValidator: Send + Sync {
    fn validate(&self, output: &Content) -> bool;
}

pub struct Validate {
    pub inner: Arc<dyn Tool>,
    pub validator: Arc<dyn OutputValidator>,
}

impl Validate {
    pub fn new(inner: Arc<dyn Tool>, validator: Arc<dyn OutputValidator>) -> Arc<Self> {
        Arc::new(Self { inner, validator })
    }
}

#[async_trait]
impl Tool for Validate {
    fn name(&self) -> &str {
        self.inner.name()
    }
    fn schema(&self) -> Value {
        self.inner.schema()
    }
    async fn call(&self, input: Value, cx: Cx) -> Result<Content> {
        let out = self.inner.call(input, cx).await?;
        if !self.validator.validate(&out) {
            return Ok(vec![Box::new(Text { text: "output failed validation".into() })]);
        }
        Ok(out)
    }
}
