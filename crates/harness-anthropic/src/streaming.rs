//! SSE event → `ProviderEvent` assembly.
//!
//! Drives a stream of SSE events into the harness `ProviderEvent` stream. Unknown event types and
//! unknown delta types are skipped. A block of an unknown type is kept as a [`Custom`] block;
//! `input_json_delta`s build its `input` field, as for `tool_use`. Anything else the assembler
//! does not understand (a delta that does not match its block, or a missing stop reason) ends the
//! stream with an error.

use futures::stream::Stream;
use futures::stream::StreamExt;
use harness_core::Block;
use harness_core::Content;
use harness_core::Custom;
use harness_core::Delta;
use harness_core::ProviderError;
use harness_core::ProviderErrorKind;
use harness_core::ProviderEvent;
use harness_core::RedactedThinking;
use harness_core::StopReason;
use harness_core::Thinking;
use harness_core::ToolUse;
use serde::Deserialize as _;
use serde_json::Map;
use serde_json::Value;

use crate::wire::ContentBlock;
use crate::wire::ContentDelta;
use crate::wire::ErrorPayload;
use crate::wire::StreamEvent;
use crate::wire::Usage;

/// `events` carries SSE errors already classified, e.g. by [`crate::sse_error`].
pub(crate) fn assemble<S>(events: S) -> impl Stream<Item = ProviderEvent>
where
    S: Stream<Item = Result<eventsource_stream::Event, ProviderError>>,
{
    async_stream::stream! {
        let mut blocks: Vec<Option<StreamingBlock>> = Vec::new();
        let mut usage = harness_core::Usage::default();
        let mut stop_reason: Option<String> = None;

        let mut stream = Box::pin(events);
        while let Some(item) = stream.next().await {
            let event = match item {
                Ok(ev) => ev,
                Err(e) => {
                    yield ProviderEvent::Error(e);
                    return;
                }
            };
            let parsed: StreamEvent = match serde_json::from_str(&event.data) {
                Ok(v) => v,
                Err(e) => {
                    yield ProviderEvent::Error(ProviderError::stream(format!("sse json: {e}")));
                    return;
                }
            };
            match parsed {
                StreamEvent::MessageStart { message } => merge_usage(&mut usage, message.usage),
                StreamEvent::ContentBlockStart { index, content_block } => {
                    let block = match StreamingBlock::start(content_block) {
                        Ok(b) => b,
                        Err(e) => {
                            yield ProviderEvent::Error(e);
                            return;
                        }
                    };
                    if blocks.len() <= index {
                        blocks.resize_with(index + 1, || None);
                    }
                    blocks[index] = Some(block);
                }
                StreamEvent::ContentBlockDelta { delta: ContentDelta::Unknown, .. } => {}
                StreamEvent::ContentBlockDelta { index, delta } => {
                    match &delta {
                        ContentDelta::TextDelta { text } => {
                            yield ProviderEvent::Delta(Delta::Text(text.clone()));
                        }
                        ContentDelta::ThinkingDelta { thinking } => {
                            yield ProviderEvent::Delta(Delta::Thinking(thinking.clone()));
                        }
                        _ => {}
                    }
                    let Some(Some(slot)) = blocks.get_mut(index) else {
                        yield ProviderEvent::Error(ProviderError::stream(format!(
                            "content_block_delta for unstarted block {index}"
                        )));
                        return;
                    };
                    let tool_input = match (&*slot, &delta) {
                        (
                            StreamingBlock::ToolUse { id, name, .. },
                            ContentDelta::InputJsonDelta { partial_json },
                        ) if !partial_json.is_empty() => Some(Delta::ToolInput {
                            tool_use: id.clone(),
                            name: name.clone(),
                            json: partial_json.clone(),
                        }),
                        _ => None,
                    };
                    if let Err(e) = slot.apply_delta(delta) {
                        yield ProviderEvent::Error(e);
                        return;
                    }
                    if let Some(delta) = tool_input {
                        yield ProviderEvent::Delta(delta);
                    }
                }
                StreamEvent::MessageDelta { delta, usage: msg_usage } => {
                    if delta.stop_reason.is_some() {
                        stop_reason = delta.stop_reason;
                    }
                    if let Some(u) = msg_usage {
                        merge_usage(&mut usage, u);
                    }
                }
                StreamEvent::MessageStop => break,
                StreamEvent::Error { error } => {
                    yield ProviderEvent::Error(stream_error(error));
                    return;
                }
                StreamEvent::ContentBlockStop { .. } | StreamEvent::Ping | StreamEvent::Unknown => {}
            }
        }

        let Some(stop_reason) = stop_reason else {
            yield ProviderEvent::Error(ProviderError::stream("stream ended without a stop_reason"));
            return;
        };
        let content: Content =
            match blocks.into_iter().flatten().map(StreamingBlock::finish).collect() {
                Ok(content) => content,
                Err(e) => {
                    yield ProviderEvent::Error(e);
                    return;
                }
            };
        yield ProviderEvent::Done { content, stop: stop_reason_of(stop_reason), usage };
    }
}

fn stop_reason_of(s: String) -> StopReason {
    match s.as_str() {
        "end_turn" => StopReason::EndTurn,
        "tool_use" => StopReason::ToolUse,
        "max_tokens" => StopReason::MaxTokens,
        "stop_sequence" => StopReason::StopSequence,
        "refusal" => StopReason::Refusal,
        "pause_turn" => StopReason::Pause,
        _ => StopReason::Other(s),
    }
}

fn merge_usage(usage: &mut harness_core::Usage, update: Usage) {
    let Usage { input_tokens, output_tokens, cache_read_input_tokens, cache_creation_input_tokens } =
        update;
    for (field, value) in [
        (&mut usage.input_tokens, input_tokens),
        (&mut usage.output_tokens, output_tokens),
        (&mut usage.cache_read_input_tokens, cache_read_input_tokens),
        (&mut usage.cache_creation_input_tokens, cache_creation_input_tokens),
    ] {
        if let Some(v) = value {
            *field = v;
        }
    }
}

fn stream_error(error: ErrorPayload) -> ProviderError {
    let kind = match error.kind.as_deref() {
        Some("overloaded_error") => ProviderErrorKind::Overloaded,
        Some("rate_limit_error") => ProviderErrorKind::RateLimited,
        Some("api_error") => ProviderErrorKind::Server,
        _ => ProviderErrorKind::Stream,
    };
    let message = match error.kind {
        Some(k) => format!("{k}: {}", error.message),
        None => error.message,
    };
    ProviderError::new(kind, message)
}

/// Per-block accumulator during streaming.
enum StreamingBlock {
    Text(String),
    Thinking { text: String, signature: Option<String> },
    RedactedThinking(String),
    ToolUse { id: String, name: String, input: Value, partial_json: String },
    Other { data: Map<String, Value>, partial_json: String },
}

impl StreamingBlock {
    fn start(block: ContentBlock) -> Result<Self, ProviderError> {
        Ok(match block {
            ContentBlock::Text { text } => StreamingBlock::Text(text),
            ContentBlock::Thinking { thinking, signature } => {
                StreamingBlock::Thinking { text: thinking, signature }
            }
            ContentBlock::RedactedThinking { data } => StreamingBlock::RedactedThinking(data),
            ContentBlock::ToolUse { id, .. } if id.is_empty() => {
                return Err(ProviderError::stream("tool_use block has an empty id"));
            }
            ContentBlock::ToolUse { id, name, input } => {
                StreamingBlock::ToolUse { id, name, input, partial_json: String::new() }
            }
            ContentBlock::Image { .. } => {
                return Err(ProviderError::unsupported("image block in model output"));
            }
            ContentBlock::ToolResult { .. } => {
                return Err(ProviderError::unsupported("tool_result block in model output"));
            }
            ContentBlock::Other(data) => match data.get("type").and_then(Value::as_str) {
                Some(tag) if ContentBlock::TAGS.contains(&tag) => {
                    return Err(ProviderError::stream(format!("malformed {tag} block")));
                }
                _ => StreamingBlock::Other { data, partial_json: String::new() },
            },
        })
    }

    fn apply_delta(&mut self, delta: ContentDelta) -> Result<(), ProviderError> {
        match (self, delta) {
            (StreamingBlock::Text(s), ContentDelta::TextDelta { text }) => s.push_str(&text),
            (StreamingBlock::Thinking { text, .. }, ContentDelta::ThinkingDelta { thinking }) => {
                text.push_str(&thinking)
            }
            (
                StreamingBlock::Thinking { signature, .. },
                ContentDelta::SignatureDelta { signature: sig },
            ) => *signature = Some(sig),
            (
                StreamingBlock::ToolUse { partial_json, .. }
                | StreamingBlock::Other { partial_json, .. },
                ContentDelta::InputJsonDelta { partial_json: pj },
            ) => partial_json.push_str(&pj),
            (block, delta) => {
                return Err(ProviderError::stream(format!(
                    "{delta:?} does not apply to a {} block",
                    block.kind()
                )));
            }
        }
        Ok(())
    }

    fn kind(&self) -> &'static str {
        match self {
            StreamingBlock::Text(_) => "text",
            StreamingBlock::Thinking { .. } => "thinking",
            StreamingBlock::RedactedThinking(_) => "redacted_thinking",
            StreamingBlock::ToolUse { .. } => "tool_use",
            StreamingBlock::Other { .. } => "unknown",
        }
    }

    fn finish(self) -> Result<Block, ProviderError> {
        Ok(match self {
            StreamingBlock::Text(text) => Block::text(text),
            StreamingBlock::Thinking { text, signature } => {
                Block::Thinking(Thinking { text, signature })
            }
            StreamingBlock::RedactedThinking(data) => {
                Block::RedactedThinking(RedactedThinking { data })
            }
            // The start event carries a placeholder `input` (usually `{}`); when deltas follow,
            // their concatenated `partial_json` is the real input. Input that is not a JSON object
            // is kept as the raw string, for the tool call to reject.
            StreamingBlock::ToolUse { id, name, input, partial_json } => {
                let input =
                    if partial_json.is_empty() { input } else { streamed_input(partial_json) };
                Block::ToolUse(ToolUse { id, name, input })
            }
            StreamingBlock::Other { mut data, partial_json } => {
                if !partial_json.is_empty() {
                    data.insert("input".into(), streamed_input(partial_json));
                }
                Custom::deserialize(Value::Object(data))
                    .map_err(|e| ProviderError::stream(e.to_string()))?
                    .into()
            }
        })
    }
}

fn streamed_input(partial_json: String) -> Value {
    match serde_json::from_str::<Value>(&partial_json) {
        Ok(object @ Value::Object(_)) => object,
        _ => Value::String(partial_json),
    }
}
