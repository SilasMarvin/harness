use thiserror::Error;

#[derive(Debug, Error)]
pub enum Error {
    #[error("cancelled")]
    Cancelled,

    #[error("budget exceeded: {0}")]
    BudgetExceeded(String),

    #[error("provider error: {0}")]
    Provider(String),

    #[error("journal error: {0}")]
    Journal(String),

    #[error("agent task failed: {0}")]
    Join(String),

    #[error("mailbox closed")]
    Closed,

    #[error("tool error: {0}")]
    Tool(String),

    #[error("schema validation: {0}")]
    Schema(String),

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("serde error: {0}")]
    Serde(#[from] serde_json::Error),
}

pub type Result<T> = std::result::Result<T, Error>;
