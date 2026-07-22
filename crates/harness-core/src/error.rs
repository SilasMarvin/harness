use serde::Deserialize;
use serde::Serialize;
use thiserror::Error;

/// Why a runtime operation was cancelled.
///
/// Lets callers distinguish an explicit `request_cancel` from an
/// upstream shutdown (e.g. the runtime-owning [`crate::Harness`] being
/// dropped). The per-agent session reads its [`crate::CancelToken`]'s
/// reason on every cancellation arm so the value is observed
/// directly; the distinction is set by whichever trigger fired the
/// token (`Harness::Drop` stamps `OwnerDropped`; `request_cancel`
/// stamps `UserRequested`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CancelReason {
    /// Cancellation triggered by an explicit `request_cancel` call or
    /// propagated from upstream cancellation the source of which the
    /// observing task can't attribute (e.g. an agent receiving its
    /// parent's cancel signal).
    UserRequested,
    /// Cancellation triggered by the runtime-owning [`crate::Harness`]
    /// being dropped. Only the dispatch-task owner surfaces this
    /// reason; non-owning clones must not cancel (see `Harness::Drop`).
    OwnerDropped,
}

#[derive(Debug, Error)]
pub enum Error {
    #[error("cancelled: {0:?}")]
    Cancelled(CancelReason),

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancel_reason_serializes_to_snake_case() {
        let user = serde_json::to_string(&CancelReason::UserRequested).unwrap();
        let owner = serde_json::to_string(&CancelReason::OwnerDropped).unwrap();
        assert_eq!(user, "\"user_requested\"");
        assert_eq!(owner, "\"owner_dropped\"");
    }

    #[test]
    fn cancelled_error_carries_reason_in_display() {
        let err = Error::Cancelled(CancelReason::OwnerDropped);
        assert_eq!(err.to_string(), "cancelled: OwnerDropped");
        let err = Error::Cancelled(CancelReason::UserRequested);
        assert_eq!(err.to_string(), "cancelled: UserRequested");
    }
}
