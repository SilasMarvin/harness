//! [`BuildError`], and the failures the reference tools' calls report.

use std::fmt::Display;
use std::path::PathBuf;

use harness_core::ToolError;
use harness_core::ToolErrorKind;
use harness_core::ToolValue;
use serde_json::Value;

/// Why a reference tool could not be built.
#[derive(Debug, thiserror::Error)]
pub enum BuildError {
    /// The working directory is not an existing absolute directory.
    #[error("working directory {} must be an existing absolute directory", .0.display())]
    NotADirectory(PathBuf),

    /// The working directory could not be resolved to its canonical path.
    #[error("resolve working directory {}: {source}", path.display())]
    ResolveDirectory {
        /// The working directory given.
        path: PathBuf,
        /// Why resolving it failed.
        #[source]
        source: std::io::Error,
    },

    /// An option is out of range. The message says which.
    #[error("invalid options: {0}")]
    InvalidOptions(String),
}

/// A structured failure the model can branch on by its `kind`, such as
/// `{"kind":"file_not_found","path":"/tmp/x"}`.
pub(crate) fn failed(value: Value) -> ToolError {
    ToolError::failed(ToolValue::Json(value))
}

/// A call whose input the tool does not accept.
pub(crate) fn invalid_arguments(message: impl Display) -> ToolError {
    ToolError::message(format!("invalid arguments: {message}")).of_kind(ToolErrorKind::InvalidInput)
}

/// A call the tool could not carry out.
pub(crate) fn execution_failed(message: impl Display) -> ToolError {
    ToolError::message(format!("execution failed: {message}"))
}
