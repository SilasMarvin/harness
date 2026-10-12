/// Why a [`Vm`](crate::Vm) or [`CodeTool`](crate::CodeTool) could not be built.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The [`Limits`](crate::Limits) contradict each other or exceed what the guest supports.
    #[error("invalid limits: {0}")]
    Limits(String),
    /// A tool name is empty or longer than 128 bytes.
    #[error("invalid tool name `{0}`: tool names are 1 to 128 bytes")]
    ToolName(String),
    /// Two tools share a name.
    #[error("two tools are named `{0}`")]
    DuplicateTool(String),
    /// A tool is a code tool, which runs only when the model calls it.
    #[error("`{0}` is a code tool, which a program cannot call")]
    CodeTool(String),
    /// The guest does not compile, or lacks the imports, exports or memory the host expects.
    #[error("invalid guest: {0}")]
    Guest(String),
}
