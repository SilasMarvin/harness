//! Assembles a reply from the events of a Messages API stream.
//!
//! The reply is exactly what the events say, or an error. Events of an unknown type are skipped,
//! as the API asks of clients. A block of an unknown type is kept as a [`Custom`] block;
//! `input_json_delta`s build its `input` field, as for `tool_use`. Anything else that is not
//! understood, or that breaks the order the API documents, is an error.

use std::collections::HashSet;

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
use harness_provider_http::parse_tool_input;
use serde::Deserialize as _;
use serde_json::Map;
use serde_json::Value;

use crate::Anthropic;
use crate::wire::ContentBlock;
use crate::wire::ContentDelta;
use crate::wire::ErrorPayload;
use crate::wire::StreamEvent;
use crate::wire::Usage;

#[derive(Default)]
pub(crate) struct Reply {
    /// Whether `message_start` was read.
    started: bool,
    /// The content so far; a block's position is its `index`.
    blocks: Vec<StreamingBlock>,
    /// The ids of the `tool_use` blocks in `blocks`.
    tool_uses: HashSet<String>,
    stop_reason: Option<String>,
    usage: harness_core::Usage,
}

impl harness_provider_http::Reply for Reply {
    fn read(
        &mut self,
        data: &str,
        deltas: &mut Vec<Delta>,
    ) -> Result<Option<ProviderEvent>, ProviderError> {
        let event = serde_json::from_str(data)
            .map_err(|e| ProviderError::stream("malformed event").with_detail(&e.to_string()))?;
        match event {
            StreamEvent::Ping | StreamEvent::Unknown => return Ok(None),
            StreamEvent::Error { error } => return Err(stream_error(error)),
            StreamEvent::MessageStart { .. } if self.started => {
                return Err(ProviderError::stream("a second message_start"));
            }
            StreamEvent::MessageStart { message } => {
                if !matches!(message.role.as_str(), "" | "assistant") {
                    return Err(ProviderError::stream(format!(
                        "the reply is from role `{}`, not `assistant`",
                        message.role
                    )));
                }
                if !message.content.is_empty() {
                    return Err(ProviderError::unsupported("message_start already holds content"));
                }
                self.started = true;
                merge_usage(&mut self.usage, message.usage);
            }
            _ if !self.started => {
                return Err(ProviderError::stream("the stream does not begin with message_start"));
            }
            StreamEvent::ContentBlockStart { index, content_block } => {
                if index != self.blocks.len() as u64 {
                    return Err(ProviderError::stream(format!(
                        "content_block_start for block {index}, but the next block is {}",
                        self.blocks.len()
                    )));
                }
                let block = StreamingBlock::start(content_block)?;
                if let Body::ToolUse { id, .. } = &block.body
                    && !self.tool_uses.insert(id.clone())
                {
                    return Err(ProviderError::stream(format!("two tool uses have the id `{id}`")));
                }
                self.blocks.push(block);
            }
            StreamEvent::ContentBlockDelta { index, delta } => {
                let block = open_block(&mut self.blocks, index, "content_block_delta")?;
                deltas.extend(block.body.apply(delta)?);
            }
            StreamEvent::ContentBlockStop { index, incomplete } => {
                open_block(&mut self.blocks, index, "content_block_stop")?.complete = !incomplete;
            }
            StreamEvent::MessageDelta { delta, usage } => {
                self.stop_reason = delta.stop_reason.or(self.stop_reason.take());
                merge_usage(&mut self.usage, usage.unwrap_or_default());
            }
            StreamEvent::MessageStop => return self.finish().map(Some),
        }
        Ok(None)
    }

    fn usage(&self) -> Option<harness_core::Usage> {
        self.started.then_some(self.usage)
    }
}

/// The block at `index`, which `event` is for, unless it was never started or is complete.
fn open_block<'a>(
    blocks: &'a mut [StreamingBlock],
    index: u64,
    event: &str,
) -> Result<&'a mut StreamingBlock, ProviderError> {
    let block = usize::try_from(index).ok().and_then(|i| blocks.get_mut(i));
    match block {
        Some(block) if !block.complete => Ok(block),
        Some(_) => Err(ProviderError::stream(format!("{event} for stopped block {index}"))),
        None => Err(ProviderError::stream(format!("{event} for unstarted block {index}"))),
    }
}

impl Reply {
    /// The reply as it stands at `message_stop`.
    ///
    /// When the model was cut short, its last call may lack arguments even if what arrived is a
    /// JSON object in a complete block, so the reply keeps no tool uses, and of the blocks left
    /// incomplete only text.
    fn finish(&mut self) -> Result<ProviderEvent, ProviderError> {
        let stop =
            self.stop_reason.take().map(stop_reason_of).ok_or_else(|| {
                ProviderError::stream("the message stopped without a stop_reason")
            })?;
        let cut_short =
            !matches!(stop, StopReason::EndTurn | StopReason::ToolUse | StopReason::Pause);
        let mut content = Content::new();
        for (index, block) in std::mem::take(&mut self.blocks).into_iter().enumerate() {
            let StreamingBlock { body, complete } = block;
            if cut_short {
                let keep = match body {
                    Body::Text(_) => true,
                    Body::ToolUse { .. } => false,
                    _ => complete,
                };
                if keep && let Ok(block) = body.finish() {
                    content.push(block);
                }
            } else if complete {
                content.push(body.finish()?);
            } else {
                return Err(ProviderError::stream(format!(
                    "the message stopped with stop_reason `{stop}` before block {index} did"
                )));
            }
        }
        Ok(ProviderEvent::Done { content, stop, usage: self.usage })
    }
}

fn stop_reason_of(s: String) -> StopReason {
    match s.as_str() {
        "end_turn" => StopReason::EndTurn,
        "tool_use" => StopReason::ToolUse,
        "max_tokens" => StopReason::MaxTokens,
        "stop_sequence" => StopReason::StopSequence,
        "refusal" => StopReason::Refusal,
        "model_context_window_exceeded" => StopReason::ContextOverflow,
        "pause_turn" => StopReason::Pause,
        _ => StopReason::Other(s),
    }
}

fn merge_usage(usage: &mut harness_core::Usage, update: Usage) {
    let Usage {
        input_tokens,
        output_tokens,
        cache_read_input_tokens,
        cache_creation_input_tokens,
        cache_creation,
    } = update;
    for (field, value) in [
        (&mut usage.input_tokens, input_tokens),
        (&mut usage.output_tokens, output_tokens),
        (&mut usage.cache_read_input_tokens, cache_read_input_tokens),
        (&mut usage.cache_creation_input_tokens, cache_creation_input_tokens),
        (
            &mut usage.cache_creation_1h_input_tokens,
            cache_creation.and_then(|kept| kept.ephemeral_1h_input_tokens),
        ),
    ] {
        if let Some(v) = value {
            *field = v;
        }
    }
}

/// An error event, of the kind the same error would have as an HTTP response.
fn stream_error(error: ErrorPayload) -> ProviderError {
    let kind = match error.kind.as_deref() {
        _ if is_spend_limit(&error) => ProviderErrorKind::Other,
        _ if is_context_overflow(&error) => ProviderErrorKind::ContextOverflow,
        _ if is_unreadable_media(&error) => ProviderErrorKind::UnreadableMedia,
        Some("overloaded_error") => ProviderErrorKind::Overloaded,
        Some("rate_limit_error") => ProviderErrorKind::RateLimited,
        Some("api_error" | "timeout_error") => ProviderErrorKind::Server,
        Some("authentication_error" | "permission_error") => ProviderErrorKind::Auth,
        Some("invalid_request_error" | "not_found_error") => ProviderErrorKind::InvalidRequest,
        _ => ProviderErrorKind::Stream,
    };
    let code = error.kind.as_deref().unwrap_or_default();
    ProviderError::new(kind, "in-stream error").with_code(code).with_detail(&error.message)
}

/// What the API says of too many pages, whether of one document or of all in the request.
const PDF_PAGES: &str = " PDF pages may be provided";

/// Whether `error` says the request holds more than the model takes at once. The API gives most of
/// these limits no code of their own. A message that starts with the path of a block is of that
/// block alone.
pub(crate) fn is_context_overflow(error: &ErrorPayload) -> bool {
    let message = &error.message;
    match error.kind.as_deref() {
        Some("request_too_large") => true,
        Some("invalid_request_error") => {
            message.contains("exceed context limit")
                || [
                    "prompt is too long",
                    "too many total text bytes",
                    "too many images and documents",
                    "Total number of pages in PDFs exceed",
                ]
                .iter()
                .any(|start| message.starts_with(start))
                || message.starts_with("A maximum of ") && message.contains(PDF_PAGES)
        }
        _ => false,
    }
}

/// Whether `error` reports the monthly spend cap, which fails every request until it is raised.
pub(crate) fn is_spend_limit(error: &ErrorPayload) -> bool {
    let code = error.details.as_ref().and_then(|d| d.error_code.as_deref());
    code == Some("enforced_spend_limit_reached")
}

/// Whether `error` says an image or a document is damaged, locked or too large by itself. The API
/// names some of these with a code and the others only in words.
pub(crate) fn is_unreadable_media(error: &ErrorPayload) -> bool {
    let code = error.details.as_ref().and_then(|d| d.error_code.as_deref());
    matches!(code, Some("media_processing_failed" | "image_dimensions_too_large"))
        || error.kind.as_deref() == Some("invalid_request_error")
            && ["The PDF specified is password protected", ": image exceeds ", PDF_PAGES]
                .iter()
                .any(|words| error.message.contains(words))
}

struct StreamingBlock {
    body: Body,
    /// Whether `content_block_stop` was read for it.
    complete: bool,
}

enum Body {
    Text(String),
    Thinking { text: String, signature: Option<String> },
    RedactedThinking(String),
    ToolUse { id: String, name: String, input: Value, partial_json: String },
    Other { data: Map<String, Value>, partial_json: String },
}

impl StreamingBlock {
    fn start(block: Value) -> Result<Self, ProviderError> {
        if let Some(citations) = block.get("citations")
            && block["type"] == "text"
            && !(citations.is_null() || citations.as_array().is_some_and(Vec::is_empty))
        {
            return Err(citations_unsupported());
        }
        let block = serde_json::from_value(block).map_err(|e| {
            ProviderError::stream("malformed content block").with_detail(&e.to_string())
        })?;
        let body = match block {
            ContentBlock::Text { text } => Body::Text(text),
            ContentBlock::Thinking { thinking, signature } => {
                Body::Thinking { text: thinking, signature }
            }
            ContentBlock::RedactedThinking { data } => Body::RedactedThinking(data),
            ContentBlock::ToolUse { id, name, .. } if id.is_empty() || name.is_empty() => {
                return Err(ProviderError::stream("tool_use block has an empty id or name"));
            }
            ContentBlock::ToolUse { id, name, input } => {
                Body::ToolUse { id, name, input, partial_json: String::new() }
            }
            ContentBlock::Image { .. } => {
                return Err(ProviderError::unsupported("image block in model output"));
            }
            ContentBlock::Document { .. } => {
                return Err(ProviderError::unsupported("document block in model output"));
            }
            ContentBlock::ToolResult { .. } => {
                return Err(ProviderError::unsupported("tool_result block in model output"));
            }
            ContentBlock::Other(data) => match data.get("type").and_then(Value::as_str) {
                Some(tag) if ContentBlock::TAGS.contains(&tag) => {
                    return Err(ProviderError::stream(format!("malformed {tag} block")));
                }
                Some(_) => Body::Other { data, partial_json: String::new() },
                None => return Err(ProviderError::stream("content block without a type")),
            },
        };
        Ok(Self { body, complete: false })
    }
}

/// A `text` block has no place for citations, and a reply without them is not what the model said.
fn citations_unsupported() -> ProviderError {
    ProviderError::unsupported("the reply cites sources, which a `text` block cannot hold")
}

impl Body {
    /// Add `delta` to the block, returning what it streams.
    fn apply(&mut self, delta: ContentDelta) -> Result<Option<Delta>, ProviderError> {
        match (self, delta) {
            (Body::Text(s), ContentDelta::TextDelta { text }) => {
                s.push_str(&text);
                Ok(Some(Delta::Text(text)))
            }
            (Body::Thinking { text, .. }, ContentDelta::ThinkingDelta { thinking }) => {
                text.push_str(&thinking);
                Ok(Some(Delta::Thinking(thinking)))
            }
            // Sent to report progress; it holds no text.
            (Body::RedactedThinking(_), ContentDelta::ThinkingDelta { thinking })
                if thinking.is_empty() =>
            {
                Ok(None)
            }
            (Body::Thinking { signature, .. }, ContentDelta::SignatureDelta { signature: sig }) => {
                *signature = Some(sig);
                Ok(None)
            }
            (
                Body::ToolUse { id, name, partial_json, .. },
                ContentDelta::InputJsonDelta { partial_json: json },
            ) => {
                partial_json.push_str(&json);
                Ok((!json.is_empty()).then(|| Delta::ToolInput {
                    tool_use: id.clone(),
                    name: name.clone(),
                    json,
                }))
            }
            (
                Body::Other { partial_json, .. },
                ContentDelta::InputJsonDelta { partial_json: json },
            ) => {
                partial_json.push_str(&json);
                Ok(None)
            }
            (_, ContentDelta::Other(delta)) => {
                Err(match delta.get("type").and_then(Value::as_str) {
                    Some("citations_delta") => citations_unsupported(),
                    kind => ProviderError::unsupported(format!(
                        "content block delta of type `{}`",
                        kind.unwrap_or_default()
                    )),
                })
            }
            (block, delta) => Err(ProviderError::stream(format!(
                "{} does not apply to a {} block",
                match delta {
                    ContentDelta::TextDelta { .. } => "text_delta",
                    ContentDelta::ThinkingDelta { .. } => "thinking_delta",
                    ContentDelta::SignatureDelta { .. } => "signature_delta",
                    ContentDelta::InputJsonDelta { .. } => "input_json_delta",
                    ContentDelta::Other(_) => "an unknown delta",
                },
                block.kind()
            ))),
        }
    }

    fn kind(&self) -> &'static str {
        match self {
            Body::Text(_) => "text",
            Body::Thinking { .. } => "thinking",
            Body::RedactedThinking(_) => "redacted_thinking",
            Body::ToolUse { .. } => "tool_use",
            Body::Other { .. } => "unknown",
        }
    }

    fn finish(self) -> Result<Block, ProviderError> {
        Ok(match self {
            Body::Text(text) => Block::text(text),
            Body::Thinking { text, signature } => {
                let api = Some(Anthropic::API.into());
                Block::Thinking(Thinking { text, signature, api, ..Default::default() })
            }
            Body::RedactedThinking(data) => {
                Block::RedactedThinking(RedactedThinking { data, api: Some(Anthropic::API.into()) })
            }
            // The start event carries a placeholder `input` (usually `{}`); when deltas follow,
            // their concatenated `partial_json` is the real input.
            Body::ToolUse { id, name, input, partial_json } => {
                let json = if partial_json.is_empty() { input.to_string() } else { partial_json };
                Block::ToolUse(ToolUse { id, name, input: parse_tool_input(&json) })
            }
            Body::Other { mut data, partial_json } => {
                if !partial_json.is_empty() {
                    let input = parse_tool_input(&partial_json);
                    // The API runs these tools itself, and takes the block back only as it sent it.
                    if !input.is_object() {
                        return Err(ProviderError::new(
                            ProviderErrorKind::Server,
                            "a server tool's input is not a JSON object",
                        ));
                    }
                    data.insert("input".into(), input);
                }
                Custom::deserialize(Value::Object(data))
                    .map_err(|e| {
                        ProviderError::stream("malformed block of an unknown type")
                            .with_detail(&e.to_string())
                    })?
                    .into()
            }
        })
    }
}
