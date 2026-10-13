/// Why a [`Vm`](crate::Vm) or [`CodeTool`](crate::CodeTool) could not be built.
#[derive(Debug, thiserror::Error)]
pub enum BuildError {
    /// The [`Limits`](crate::Limits) contradict each other or exceed what the guest supports.
    #[error("invalid limits: {0}")]
    Limits(String),
    /// A tool name is empty or longer than 128 bytes.
    #[error("invalid tool name `{0}`: tool names are 1 to 128 bytes")]
    ToolName(String),
    /// The tools do not form a [`ToolSet`](harness_core::ToolSet): two share a name, or one
    /// takes input that is not a JSON object. Holds the
    /// [`ToolSet::new`](harness_core::ToolSet::new) error.
    #[error(transparent)]
    Tools(harness_core::Error),
    /// The guest does not compile, or lacks the imports, exports or memory the host expects.
    #[error("invalid guest: {0}")]
    Guest(String),
}
