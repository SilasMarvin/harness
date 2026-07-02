//! SSE event → `ProviderEvent` assembly.
//!
//! Drives an `eventsource_stream::EventStream` (or any source of
//! `Result<eventsource_stream::Event, E>` events) into the harness `ProviderEvent`
//! stream. Tool result blocks and image blocks never appear in assistant output,
//! so they are silently dropped if the wire ever surfaces them.

use std::fmt::Display;

use futures::stream::Stream;
use futures::stream::StreamExt;
use harness_core::content::Block;
use harness_core::content::Content;
use harness_core::content::Text;
use harness_core::content::ToolUse;
use harness_core::provider::Delta;
use harness_core::provider::ProviderEvent;
use harness_core::provider::StopReason;
use serde_json::Map;
use serde_json::Value;

use crate::Thinking;
use crate::wire::ContentBlock;
use crate::wire::ContentDelta;
use crate::wire::StreamEvent;
use crate::wire::Usage;

pub(crate) fn assemble<S, E>(events: S) -> impl Stream<Item = ProviderEvent>
where
    S: Stream<Item = Result<eventsource_stream::Event, E>>,
    E: Display,
{
    async_stream::stream! {
        let mut blocks: Vec<StreamingBlock> = Vec::new();
        let mut usage = Usage::default();
        let mut stop_reason: Option<String> = None;

        let mut stream = Box::pin(events);
        while let Some(item) = stream.next().await {
            let event = match item {
                Ok(ev) => ev,
                Err(e) => {
                    yield ProviderEvent::Error(format!("sse: {e}"));
                    return;
                }
            };
            let parsed: StreamEvent = match serde_json::from_str(&event.data) {
                Ok(v) => v,
                Err(e) => {
                    yield ProviderEvent::Error(format!("sse json: {e}"));
                    return;
                }
            };
            match parsed {
                StreamEvent::MessageStart { message } => {
                    usage = message.usage;
                }
                StreamEvent::ContentBlockStart { index, content_block } => {
                    while blocks.len() <= index {
                        blocks.push(StreamingBlock::default());
                    }
                    blocks[index] = StreamingBlock::from(content_block);
                }
                StreamEvent::ContentBlockDelta { index, delta } => {
                    if let ContentDelta::TextDelta { text } = &delta {
                        yield ProviderEvent::Delta(Delta::Text(text.clone()));
                    }
                    if let Some(slot) = blocks.get_mut(index) {
                        slot.apply_delta(delta);
                    }
                }
                StreamEvent::MessageDelta { delta, usage: msg_usage } => {
                    stop_reason = delta.stop_reason;
                    if let Some(u) = msg_usage {
                        usage.output_tokens = u.output_tokens;
                    }
                }
                StreamEvent::MessageStop => break,
                StreamEvent::Error { error } => {
                    yield ProviderEvent::Error(error.message);
                    return;
                }
                StreamEvent::ContentBlockStop { .. } | StreamEvent::Ping => {}
            }
        }

        let content: Content = blocks
            .into_iter()
            .filter_map(StreamingBlock::into_block)
            .collect();

        let stop = match stop_reason.as_deref() {
            Some("end_turn") | None => StopReason::EndTurn,
            Some("tool_use") => StopReason::ToolUse,
            Some("max_tokens") | Some("stop_sequence") => StopReason::EndTurn,
            Some(other) => {
                yield ProviderEvent::Error(format!("unknown stop_reason {other}"));
                return;
            }
        };

        yield ProviderEvent::Done {
            content,
            stop,
            usage: harness_core::provider::Usage {
                input_tokens: usage.input_tokens,
                output_tokens: usage.output_tokens,
            },
        };
    }
}

/// Per-block accumulator during streaming. The `Default::default()` is the
/// "no block started yet" placeholder used to grow the vec to the right index.
#[derive(Default)]
enum StreamingBlock {
    #[default]
    Empty,
    Text(String),
    Thinking {
        text: String,
        signature: Option<String>,
    },
    ToolUse {
        id: String,
        name: String,
        partial_json: String,
    },
}

impl StreamingBlock {
    fn from(block: ContentBlock) -> Self {
        match block {
            ContentBlock::Text { text } => StreamingBlock::Text(text),
            ContentBlock::Thinking { thinking, signature } => {
                StreamingBlock::Thinking { text: thinking, signature }
            }
            ContentBlock::ToolUse { id, name, input } => {
                // The wire sends an initial `input: {}`; the real value arrives as a
                // stitched-together `partial_json` from subsequent deltas.
                let partial_json = match input {
                    Value::String(s) => s,
                    _ => String::new(),
                };
                StreamingBlock::ToolUse { id, name, partial_json }
            }
            ContentBlock::Image { .. } | ContentBlock::ToolResult { .. } => StreamingBlock::Empty,
        }
    }

    fn apply_delta(&mut self, delta: ContentDelta) {
        match (self, delta) {
            (StreamingBlock::Text(s), ContentDelta::TextDelta { text }) => {
                s.push_str(&text);
            }
            (StreamingBlock::Thinking { text, .. }, ContentDelta::ThinkingDelta { thinking }) => {
                text.push_str(&thinking);
            }
            (
                StreamingBlock::Thinking { signature, .. },
                ContentDelta::SignatureDelta { signature: sig },
            ) => {
                *signature = Some(sig);
            }
            (
                StreamingBlock::ToolUse { partial_json, .. },
                ContentDelta::InputJsonDelta { partial_json: pj },
            ) => {
                partial_json.push_str(&pj);
            }
            _ => {}
        }
    }

    fn into_block(self) -> Option<Box<dyn Block>> {
        match self {
            StreamingBlock::Text(text) => Some(Box::new(Text { text })),
            StreamingBlock::Thinking { text, signature } => {
                let mut extra = Map::new();
                if let Some(sig) = signature {
                    extra.insert("signature".into(), Value::String(sig));
                }
                Some(Box::new(Thinking { text, extra }))
            }
            StreamingBlock::ToolUse { id, name, partial_json } => {
                let input = serde_json::from_str(&partial_json).unwrap_or(Value::Null);
                Some(Box::new(ToolUse { id, name, input }))
            }
            StreamingBlock::Empty => None,
        }
    }
}
