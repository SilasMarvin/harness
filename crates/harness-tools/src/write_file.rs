//! The explicitly registered `write` builtin. It runs with the host process's authority.
use std::path::PathBuf;

use async_trait::async_trait;
use harness_core::Content;
use harness_core::Cx;
use harness_core::Tool;
use serde_json::Value;

use crate::FileOptions;
use crate::ToolError;
use crate::local::LocalTool;
use crate::local::options::LocalToolOptions;

pub struct WriteFileTool {
    inner: LocalTool,
}
impl WriteFileTool {
    pub fn new(cwd: impl Into<PathBuf>) -> Result<Self, ToolError> {
        Self::with_options(cwd, FileOptions::default())
    }
    pub fn with_options(cwd: impl Into<PathBuf>, options: FileOptions) -> Result<Self, ToolError> {
        LocalTool::new(cwd.into(), LocalToolOptions::Write(options))
            .map(|inner| Self { inner })
            .map_err(|message| ToolError::InvalidArguments { message })
    }
}
#[async_trait]
impl Tool for WriteFileTool {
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
