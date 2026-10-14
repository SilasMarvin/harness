//! SSE chunk → `ProviderEvent` assembly for OpenAI Chat Completions.
//!
//! Tracks in-flight tool calls by their `index` (the delta stream doesn't
//! guarantee `id` is present on every chunk — it arrives with the first one).

use std::collections::HashMap;

use futures::stream::Stream;
use futures::stream::StreamExt;
use harness_core::Content;
use harness_core::Delta;
use harness_core::ProviderError;
use harness_core::ProviderErrorKind;
use harness_core::ProviderEvent;
use harness_core::StopReason;
use harness_core::Text;
use harness_core::Thinking;
use harness_core::ToolUse;
use serde_json::Value;

use crate::wire::StreamChunk;
use crate::wire::Usage;

/// `events` carries SSE errors already classified, e.g. by [`crate::sse_error`].
pub(crate) fn assemble<S>(events: S) -> impl Stream<Item = ProviderEvent>
where
    S: Stream<Item = Result<eventsource_stream::Event, ProviderError>>,
{
    async_stream::stream! {
        let mut thinking = String::new();
        let mut text = String::new();
        let mut refusal = String::new();
        let mut tool_calls: HashMap<usize, PendingCall> = HashMap::new();
        // OpenAI preserves tool_call order by `index`; we record insertion order
        // so the final `Done.content` matches what the model emitted.
        let mut tool_order: Vec<usize> = Vec::new();
        let mut finish_reason: Option<String> = None;
        let mut usage = Usage::default();

        let mut stream = Box::pin(events);
        while let Some(item) = stream.next().await {
            let event = match item {
                Ok(ev) => ev,
                Err(e) => {
                    yield ProviderEvent::Error(e);
                    return;
                }
            };
            if event.data.trim() == "[DONE]" {
                break;
            }
            let chunk: StreamChunk = match serde_json::from_str(&event.data) {
                Ok(c) => c,
                Err(e) => {
                    yield ProviderEvent::Error(ProviderError::stream(format!("chunk json: {e}")));
                    return;
                }
            };
            if let Some(error) = chunk.error {
                yield ProviderEvent::Error(stream_error(&error));
                return;
            }
            if let Some(u) = chunk.usage {
                usage = u;
            }
            for choice in chunk.choices {
                if let Some(r) = choice.finish_reason {
                    finish_reason = Some(r);
                }
                let delta = choice.delta;
                if let Some(r) = delta.reasoning_content {
                    thinking.push_str(&r);
                    yield ProviderEvent::Delta(Delta::Thinking(r));
                }
                if let Some(content) = delta.content {
                    text.push_str(&content);
                    yield ProviderEvent::Delta(Delta::Text(content));
                }
                if let Some(r) = delta.refusal {
                    refusal.push_str(&r);
                    yield ProviderEvent::Delta(Delta::Text(r));
                }
                for tc in delta.tool_calls {
                    let call = tool_calls.entry(tc.index).or_insert_with(|| {
                        tool_order.push(tc.index);
                        PendingCall::default()
                    });
                    if let Some(id) = tc.id.filter(|id| !id.is_empty()) {
                        call.id = Some(id);
                    }
                    if let Some(name) = tc.function.name {
                        call.name.push_str(&name);
                    }
                    if let Some(args) = tc.function.arguments {
                        call.arguments.push_str(&args);
                    }
                    if let Some(delta) = call.unstreamed() {
                        yield ProviderEvent::Delta(delta);
                    }
                }
            }
        }

        let mut content: Content = Vec::new();
        if !thinking.is_empty() {
            content.push(Box::new(Thinking { text: thinking, signature: None }));
        }
        if !text.is_empty() {
            content.push(Box::new(Text { text }));
        }
        let refused = !refusal.is_empty();
        if refused {
            content.push(Box::new(Text { text: refusal }));
        }
        let stop = match finish_reason {
            Some(_) if refused => StopReason::Refusal,
            Some(reason) => stop_reason_of(reason),
            None => {
                yield ProviderEvent::Error(ProviderError::stream("stream ended without a finish_reason"));
                return;
            }
        };
        for idx in tool_order {
            if let Some(PendingCall { id, name, arguments: args, .. }) = tool_calls.remove(&idx) {
                let Some(id) = id else {
                    yield ProviderEvent::Error(ProviderError::stream(format!(
                        "tool call {idx} ({name}) has no id"
                    )));
                    return;
                };
                content.push(Box::new(ToolUse { id, name, input: tool_input(args) }));
            }
        }
        yield ProviderEvent::Done {
            content,
            stop,
            usage: usage_of(usage),
        };
    }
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

/// Classified by the error object's `code`, then its `type`. Compatible servers disagree on both
/// vocabularies, and some send an HTTP status as the `code`.
fn stream_error(error: &Value) -> ProviderError {
    let field = |name| match error.get(name) {
        Some(Value::String(s)) => Some(s.clone()),
        Some(Value::Number(n)) => Some(n.to_string()),
        _ => None,
    };
    let kind = [field("code"), field("type")]
        .into_iter()
        .flatten()
        .find_map(|v| match v.as_str() {
            "rate_limit_exceeded" | "rate_limit_error" | "429" => {
                Some(ProviderErrorKind::RateLimited)
            }
            "overloaded" | "overloaded_error" | "server_is_overloaded" | "503" | "529" => {
                Some(ProviderErrorKind::Overloaded)
            }
            "server_error" | "internal_error" | "api_error" | "500" => {
                Some(ProviderErrorKind::Server)
            }
            "invalid_request_error" | "context_length_exceeded" | "400" | "404" | "422" => {
                Some(ProviderErrorKind::InvalidRequest)
            }
            "invalid_api_key" | "authentication_error" | "permission_error" | "401" | "403" => {
                Some(ProviderErrorKind::Auth)
            }
            _ => None,
        })
        .unwrap_or(ProviderErrorKind::Stream);
    let mut detail = error.to_string();
    if detail.len() > ProviderError::MAX_BODY_LEN {
        let mut end = ProviderError::MAX_BODY_LEN;
        while !detail.is_char_boundary(end) {
            end -= 1;
        }
        detail.truncate(end);
        detail.push('…');
    }
    ProviderError::new(kind, format!("in-stream error: {detail}"))
}

/// Empty arguments mean no arguments. Arguments that are not a JSON object are kept as the raw
/// string, for the tool call to reject.
fn tool_input(args: String) -> Value {
    if args.trim().is_empty() {
        return Value::Object(Default::default());
    }
    match serde_json::from_str::<Value>(&args) {
        Ok(object @ Value::Object(_)) => object,
        _ => Value::String(args),
    }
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
        cache_creation_input_tokens: 0,
    }
}
