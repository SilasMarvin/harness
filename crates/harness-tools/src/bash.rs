//! The explicitly registered `bash` builtin. It runs with the host process's authority.
use std::path::PathBuf;

use async_trait::async_trait;
use harness_core::Content;
use harness_core::Cx;
use harness_core::Tool;
use serde_json::Value;

use crate::BashOptions;
use crate::ToolError;
use crate::local::LocalTool;
use crate::local::options::LocalToolOptions;

pub struct BashTool {
    inner: LocalTool,
}
impl BashTool {
    pub fn new(cwd: impl Into<PathBuf>) -> Result<Self, ToolError> {
        Self::with_options(cwd, BashOptions::default())
    }
    pub fn with_options(cwd: impl Into<PathBuf>, options: BashOptions) -> Result<Self, ToolError> {
        LocalTool::new(cwd.into(), LocalToolOptions::Bash(options))
            .map(|inner| Self { inner })
            .map_err(|message| ToolError::InvalidArguments { message })
    }
}
#[async_trait]
impl Tool for BashTool {
    fn name(&self) -> &str {
        self.inner.name()
    }
    fn description(&self) -> &str {
        self.inner.description()
    }
    fn schema(&self) -> Value {
        self.inner.schema()
    }
    async fn call(&self, input: Value, cx: Cx) -> harness_core::Result<Content> {
        self.inner.call(input, cx).await
    }
}
