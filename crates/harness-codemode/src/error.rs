/// Why a [`Vm`](crate::Vm) or [`CodeTool`](crate::CodeTool) could not be built.
#[derive(Debug, thiserror::Error)]
pub enum BuildError {
    /// The [`VmLimits`](crate::VmLimits) contradict each other or exceed what the guest supports.
    #[error("invalid VM limits: {0}")]
    VmLimits(String),
    /// A tool name is empty or longer than 128 bytes.
    #[error("invalid tool name `{0}`: tool names are 1 to 128 bytes")]
    ToolName(String),
    /// A tool's schema nests more than 127 levels deep, the most `serde_json` parses. Holds the
    /// tool's name and which schema it is.
    #[error("tool `{0}` has an {1} schema that nests more than {max} levels deep", max = harness_core::depth::MAX_DEPTH)]
    DeepSchema(String, &'static str),
    /// The tools do not form a [`ToolSet`](harness_core::ToolSet). Holds the
    /// [`ToolSet::new`](harness_core::ToolSet::new) error.
    #[error(transparent)]
    Tools(harness_core::Error),
    /// The guest does not compile, or lacks the imports, exports or memory the host expects.
    #[error("invalid guest: {0}")]
    Guest(String),
}
