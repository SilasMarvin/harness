//! Standard middleware implementations for harness-core. All entries here
//! are pure opt-in plugins installed via `.layer_model()`, `.layer_spawn()`,
//! `.layer_tool()`, or by wrapping a tool. None of them are installed by
//! default; that is the caller's responsibility, like every other plugin.

pub mod approval;
pub mod budget;
pub mod cache;
pub mod compact;
pub mod rag;
pub mod validate;
