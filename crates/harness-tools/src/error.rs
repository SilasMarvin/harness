//! [`Error`], the error type of the reference tools.

use harness_core::Stop;
use harness_core::ToolError;
use harness_core::ToolValue;
use serde_json::Value;

/// Why a reference tool could not be built, or a call to one failed.
///
/// A call's error reaches the model as its error result: a [`Recoverable`](Error::Recoverable)
/// failure as a JSON block, so the model can branch on its `kind` and read its fields, such as
/// `{"kind":"file_not_found","path":"/tmp/x"}`, and any other as its message. A call stopped by
/// cancellation is reported to the runtime as cancelled instead.
#[derive(Debug, thiserror::Error)]
pub enum Error {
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
    #[error("cancelled")]
    Cancelled,
}

impl From<Error> for ToolError {
    fn from(e: Error) -> Self {
        match e {
            Error::Recoverable { value } => ToolError::Failed(ToolValue::Json(value)),
            Error::Cancelled => ToolError::Stopped(Stop::Cancelled),
            e => ToolError::message(e.to_string()),
        }
    }
}

/// Build a recoverable error from a JSON value.
pub(crate) fn recoverable(value: Value) -> Error {
    Error::Recoverable { value }
}
