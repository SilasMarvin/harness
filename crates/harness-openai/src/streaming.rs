//! Assembles a reply from the chunks of a Chat Completions stream.
//!
//! The reply is exactly what the chunks say, or an error.

use std::collections::HashMap;
use std::collections::HashSet;

use harness_core::Block;
use harness_core::Content;
use harness_core::Delta;
use harness_core::ProviderError;
use harness_core::ProviderErrorKind;
use harness_core::ProviderEvent;
use harness_core::StopReason;
use harness_core::Thinking;
use harness_core::ToolUse;
use harness_provider_http::parse_tool_input;
use serde_json::Value;

use crate::OpenAI;
use crate::wire::StreamChunk;
use crate::wire::StreamDelta;
use crate::wire::ToolCallDelta;
use crate::wire::Usage;

#[derive(Default)]
pub(crate) struct Reply {
    thinking: String,
    text: String,
    refusal: String,
    calls: Calls,
    finish_reason: Option<String>,
    usage: Option<Usage>,
}

impl harness_provider_http::Reply for Reply {
    fn read(
        &mut self,
        data: &str,
        deltas: &mut Vec<Delta>,
    ) -> Result<Option<ProviderEvent>, ProviderError> {
        if data.trim() == "[DONE]" {
            return self.finish().map(Some);
        }
        let chunk: StreamChunk = serde_json::from_str(data)
            .map_err(|e| ProviderError::stream("malformed chunk").with_detail(&e.to_string()))?;
        if let Some(error) = chunk.error {
            return Err(stream_error(&error));
        }
        self.usage = chunk.usage.or(self.usage);
        for choice in chunk.choices {
            if choice.index != 0 {
                return Err(ProviderError::unsupported("the server sent more than one choice"));
            }
            self.read_delta(choice.delta, deltas)?;
            let finish_reason = choice.finish_reason.filter(|r| !r.is_empty());
            self.finish_reason = finish_reason.or(self.finish_reason.take());
        }
        Ok(None)
    }

    fn usage(&self) -> Option<harness_core::Usage> {
        self.usage.map(usage_of)
    }
}

impl Reply {
    fn read_delta(
        &mut self,
        delta: StreamDelta,
        deltas: &mut Vec<Delta>,
    ) -> Result<(), ProviderError> {
        if let Some(role) = delta.role.filter(|r| !matches!(r.as_str(), "" | "assistant")) {
            return Err(ProviderError::stream(format!(
                "the reply is from role `{role}`, not `assistant`"
            )));
        }
        for (field, value) in [
            ("function_call", delta.function_call),
            ("audio", delta.audio),
            ("annotations", delta.annotations),
        ] {
            if value.is_some_and(|v| v.as_array().is_none_or(|items| !items.is_empty())) {
                return Err(ProviderError::unsupported(format!("`{field}` in model output")));
            }
        }
        let reasoning = delta.reasoning_content.filter(|text| !text.is_empty());
        if let Some(thinking) = reasoning.or(delta.reasoning) {
            self.thinking.push_str(&thinking);
            deltas.push(Delta::Thinking(thinking));
        }
        for (piece, text) in [(delta.content, &mut self.text), (delta.refusal, &mut self.refusal)] {
            if let Some(piece) = piece {
                text.push_str(&piece);
                deltas.push(Delta::Text(piece));
            }
        }
        for call in delta.tool_calls {
            deltas.extend(self.calls.read(call)?);
        }
        Ok(())
    }

    /// The reply as it stands at `[DONE]`.
    ///
    /// When the model was cut short, its last call may lack arguments, so the reply keeps no tool
    /// uses.
    fn finish(&mut self) -> Result<ProviderEvent, ProviderError> {
        let finish_reason = self
            .finish_reason
            .take()
            .ok_or_else(|| ProviderError::stream("the stream ended without a finish_reason"))?;
        let stop = if self.refusal.is_empty() {
            stop_reason_of(finish_reason)
        } else {
            StopReason::Refusal
        };
        let mut content = Content::new();
        if !self.thinking.is_empty() {
            let text = std::mem::take(&mut self.thinking);
            content.push(Block::Thinking(Thinking {
                text,
                api: Some(OpenAI::FILES.into()),
                ..Default::default()
            }));
        }
        for text in [&mut self.text, &mut self.refusal] {
            if !text.is_empty() {
                content.push(Block::text(std::mem::take(text)));
            }
        }
        if matches!(stop, StopReason::EndTurn | StopReason::ToolUse) {
            let tool_uses = std::mem::take(&mut self.calls).finish(&stop)?;
            content.extend(tool_uses.into_iter().map(Block::ToolUse));
        }
        Ok(ProviderEvent::Done {
            content,
            stop,
            usage: self.usage.map(usage_of).unwrap_or_default(),
        })
    }
}

/// The tool calls being streamed, in the order they began.
#[derive(Default)]
struct Calls {
    calls: Vec<PendingCall>,
    /// The latest call begun with each `index`.
    by_index: HashMap<u64, usize>,
    by_id: HashMap<String, usize>,
    /// The call the last piece was for.
    current: Option<usize>,
}

/// A tool call being streamed.
#[derive(Default)]
struct PendingCall {
    id: Option<String>,
    name: String,
    arguments: String,
    /// Bytes of `arguments` already streamed as deltas.
    streamed: usize,
}

impl Calls {
    /// Add a piece of a call, returning what it streams.
    ///
    /// The piece is for the call with its `index`; without one, for the call with its `id`, or
    /// for the call the last piece was for if it has neither. A piece whose `id` is not that
    /// call's begins a new one, as when a server gives every call the same index.
    fn read(&mut self, piece: ToolCallDelta) -> Result<Option<Delta>, ProviderError> {
        if let Some(kind) = piece.kind.filter(|k| !matches!(k.as_str(), "" | "function")) {
            return Err(ProviderError::unsupported(format!(
                "tool call of type `{kind}` in model output"
            )));
        }
        let id = piece.id.filter(|id| !id.is_empty());
        let found = match (piece.index, &id) {
            (Some(index), _) => self.by_index.get(&index).copied(),
            (None, Some(id)) => self.by_id.get(id).copied(),
            (None, None) => Some(self.current.ok_or_else(|| {
                ProviderError::stream("a tool call began with neither an index nor an id")
            })?),
        };
        let at = found
            .filter(|&at| id.is_none() || self.calls[at].id.is_none() || self.calls[at].id == id)
            .unwrap_or(self.calls.len());
        if at == self.calls.len() {
            self.calls.push(PendingCall::default());
        }
        self.current = Some(at);
        if let Some(index) = piece.index {
            self.by_index.insert(index, at);
        }
        let call = &mut self.calls[at];
        if let Some(id) = id
            && call.id.is_none()
        {
            self.by_id.insert(id.clone(), at);
            call.id = Some(id);
        }
        let name = piece.function.name.unwrap_or_default();
        let arguments = piece.function.arguments.unwrap_or_default();
        call.name.push_str(&name);
        call.arguments.push_str(&arguments);
        Ok(call.unstreamed())
    }

    /// The finished calls of a reply that stopped with `stop`.
    fn finish(self, stop: &StopReason) -> Result<Vec<ToolUse>, ProviderError> {
        let mut ids = HashSet::new();
        let finished = self.calls.into_iter().map(|PendingCall { id, name, arguments, .. }| {
            let Some(id) = id else {
                return Err(ProviderError::stream(format!("tool call `{name}` has no id")));
            };
            if name.is_empty() {
                return Err(ProviderError::stream(format!("tool call `{id}` has no name")));
            }
            if !ids.insert(id.clone()) {
                return Err(ProviderError::stream(format!("two tool calls have the id `{id}`")));
            }
            // Some servers leave out the arguments of a call that has none. `stop` is also what a
            // reply cut off by a stop sequence reports, so only `tool_calls` tells the two apart.
            let input = if arguments.trim().is_empty() && *stop == StopReason::ToolUse {
                Value::Object(Default::default())
            } else {
                parse_tool_input(&arguments)
            };
            Ok(ToolUse { id, name, input })
        });
        finished.collect()
    }
}

impl PendingCall {
    /// The arguments not yet streamed, once the call's id and name are known.
    fn unstreamed(&mut self) -> Option<Delta> {
        let id = self.id.as_ref()?;
        if self.name.is_empty() || self.arguments.len() == self.streamed {
            return None;
        }
        let json = self.arguments[self.streamed..].to_string();
        self.streamed = self.arguments.len();
        Some(Delta::ToolInput { tool_use: id.clone(), name: self.name.clone(), json })
    }
}

/// The kind an error object's `code` names, else its `type`. Compatible servers disagree on both
/// vocabularies, and some send an HTTP status as the `code`.
pub(crate) fn error_kind(error: &Value) -> Option<ProviderErrorKind> {
    let field = |name| match error.get(name) {
        Some(Value::String(s)) => Some(s.clone()),
        Some(Value::Number(n)) => Some(n.to_string()),
        _ => None,
    };
    [field("code"), field("type")].into_iter().flatten().find_map(|v| match v.as_str() {
        "rate_limit_exceeded" | "rate_limit_error" | "slow_down" | "429" => {
            Some(ProviderErrorKind::RateLimited)
        }
        // Limits that every request hits until someone raises them.
        "insufficient_quota"
        | "credit_balance_exhausted"
        | "organization_spend_limit_exceeded"
        | "project_spend_limit_exceeded"
        | "api_key_spend_limit_exceeded"
        | "organization_usage_limit_exceeded" => Some(ProviderErrorKind::Other),
        "overloaded"
        | "overloaded_error"
        | "server_is_overloaded"
        | "service_unavailable_error"
        | "503"
        | "529" => Some(ProviderErrorKind::Overloaded),
        "server_error" | "internal_error" | "api_error" | "500" | "502" | "504" => {
            Some(ProviderErrorKind::Server)
        }
        "context_length_exceeded" => Some(ProviderErrorKind::ContextOverflow),
        "invalid_image"
        | "invalid_image_format"
        | "invalid_base64_image"
        | "image_too_large"
        | "image_too_small"
        | "image_parse_error"
        | "image_file_too_large"
        | "unsupported_image_media_type"
        | "empty_image_file" => Some(ProviderErrorKind::UnreadableMedia),
        "invalid_request_error" | "400" | "404" | "413" | "422" => {
            Some(ProviderErrorKind::InvalidRequest)
        }
        "invalid_api_key" | "authentication_error" | "permission_error" | "401" | "403" => {
            Some(ProviderErrorKind::Auth)
        }
        _ => None,
    })
}

fn stream_error(error: &Value) -> ProviderError {
    let kind = error_kind(error).unwrap_or(ProviderErrorKind::Stream);
    with_code(ProviderError::new(kind, "in-stream error"), error).with_detail(&error.to_string())
}

/// `to` with the `code` of an error object, or else its `type`.
pub(crate) fn with_code(to: ProviderError, error: &Value) -> ProviderError {
    let code = ["code", "type"].into_iter().find_map(|name| error.get(name)?.as_str());
    to.with_code(code.unwrap_or_default())
}

fn stop_reason_of(s: String) -> StopReason {
    match s.as_str() {
        "stop" => StopReason::EndTurn,
        "tool_calls" => StopReason::ToolUse,
        "length" => StopReason::MaxTokens,
        "content_filter" => StopReason::Refusal,
        _ => StopReason::Other(s),
    }
}

/// OpenAI counts cached tokens inside `prompt_tokens`; harness `input_tokens` excludes them.
fn usage_of(usage: Usage) -> harness_core::Usage {
    let cached = usage.prompt_tokens_details.map_or(0, |d| d.cached_tokens);
    harness_core::Usage {
        input_tokens: usage.prompt_tokens.saturating_sub(cached),
        output_tokens: usage.completion_tokens,
        cache_read_input_tokens: cached,
        ..harness_core::Usage::default()
    }
}
