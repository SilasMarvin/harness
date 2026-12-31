//! What the API's errors mean.

use harness_core::ProviderError;
use harness_core::ProviderErrorKind;
use serde_json::Value;

/// An error object of the API, from a response or from an event of a stream.
pub(crate) struct ApiError {
    code: String,
    message: String,
}

impl ApiError {
    /// Reads `{"code": …, "message": …}`. Whatever is missing or no string reads as empty.
    pub(crate) fn new(error: &Value) -> Self {
        let field = |name| error.get(name).and_then(Value::as_str).unwrap_or_default().to_string();
        Self { code: field("code"), message: field("message") }
    }

    /// `None` for a code the API's documentation does not list.
    pub(crate) fn kind(&self) -> Option<ProviderErrorKind> {
        // The API gives neither of these a code of its own.
        if self.message.starts_with("The input token count exceeds the maximum") {
            return Some(ProviderErrorKind::ContextOverflow);
        }
        if ["Unable to process input", "Unsupported MIME type", "Unsupported mime_type"]
            .iter()
            .any(|start| self.message.starts_with(start))
        {
            return Some(ProviderErrorKind::UnreadableMedia);
        }
        Some(match self.code.as_str() {
            "rate_limit_exceeded" | "too_many_requests" => ProviderErrorKind::RateLimited,
            // Each lasts until a day has passed or someone pays.
            "quota_exceeded" | "payment_required" => ProviderErrorKind::Other,
            "service_unavailable" => ProviderErrorKind::Overloaded,
            "api_error" | "aborted" | "deadline_exceeded" | "gateway_timeout" => {
                ProviderErrorKind::Server
            }
            // The model wrote a call that cannot be read. It may not the next time.
            "malformed_function_call"
            | "malformed_tool_call"
            | "unexpected_tool_call"
            | "too_many_tool_calls" => ProviderErrorKind::Server,
            "authentication" | "permission_denied" => ProviderErrorKind::Auth,
            "invalid_request"
            | "failed_precondition"
            | "out_of_range"
            | "parameter_unknown"
            | "not_found"
            | "model_not_found"
            | "missing_thought_signature"
            | "unimplemented" => ProviderErrorKind::InvalidRequest,
            _ => return None,
        })
    }

    pub(crate) fn is_blocked(&self) -> bool {
        is_blocked(&self.code)
    }

    /// `error` with the code.
    pub(crate) fn name(&self, error: ProviderError) -> ProviderError {
        error.with_code(&self.code)
    }
}

/// Whether `code` says that a policy kept the model from answering.
pub(crate) fn is_blocked(code: &str) -> bool {
    matches!(
        code,
        "safety"
            | "jailbreak"
            | "recitation"
            | "language"
            | "prohibited_content"
            | "spii"
            | "blocklist"
            | "content_blocked"
            | "image_safety"
            | "image_prohibited_content"
            | "image_recitation"
            | "image_other"
    )
}

/// Refines an error classified by status with what its `body` says.
pub(crate) fn classify(error: ProviderError, body: &str) -> ProviderError {
    let body: Value = serde_json::from_str(body).unwrap_or_default();
    let sent = ApiError::new(&body["error"]);
    let kind = sent.kind().unwrap_or(error.kind);
    sent.name(error).with_kind(kind)
}

/// The error an event of a stream reports.
pub(crate) fn in_stream(error: &Value) -> ProviderError {
    let sent = ApiError::new(error);
    let kind = sent.kind().unwrap_or(ProviderErrorKind::Stream);
    sent.name(ProviderError::new(kind, "in-stream error")).with_detail(&error.to_string())
}
