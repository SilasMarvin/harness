//! [`ToolError`], the error type of the reference tools.

use serde_json::Value;
use thiserror::Error;

/// Errors a tool can return to the runtime.
///
/// At the harness boundary every variant is collapsed to
/// `harness_core::Error::Tool(self.to_string())` and wrapped in a
/// `ToolResult { is_error: true, content: [Text { text }] }`. The
/// `Display` impl is therefore what the model actually sees.
///
/// For `Recoverable`, that display is the JSON value itself (compact,
/// not pretty-printed) — `{"kind":"file_not_found","path":"/tmp/x"}`
/// rather than a human sentence, so the model can branch on `kind` and
/// read the structured fields directly.
#[derive(Debug, Error)]
pub enum ToolError {
    /// The call's input does not match what the tool accepts.
    #[error("invalid arguments: {message}")]
    InvalidArguments { message: String },

    /// A structured failure the model can act on, such as a missing file.
    #[error("{}", serde_json::to_string(value).unwrap_or_else(|_| "{}".into()))]
    Recoverable { value: Value },

    /// The tool could not do its work.
    #[error("execution failed: {message}")]
    Execution { message: String },

    /// The call was cancelled before it finished.
    #[error("cancelled: {reason}")]
    Cancelled { reason: String },
}

impl From<ToolError> for harness_core::Error {
    fn from(e: ToolError) -> Self {
        harness_core::Error::Tool(e.to_string())
    }
}

/// Build a recoverable error from a JSON value.
pub(crate) fn recoverable(value: Value) -> ToolError {
    ToolError::Recoverable { value }
}
