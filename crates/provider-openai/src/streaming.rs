//! SSE chunk → `ProviderEvent` assembly for OpenAI Chat Completions.
//!
//! Tracks in-flight tool calls by their `index` (the delta stream doesn't
//! guarantee `id` is present on every chunk — it arrives with the first one).

use std::collections::HashMap;
use std::fmt::Display;

use futures::stream::Stream;
use futures::stream::StreamExt;
use harness_core::content::Content;
use harness_core::content::Text;
use harness_core::content::ToolUse;
use harness_core::provider::Delta;
use harness_core::provider::ProviderEvent;
use harness_core::provider::StopReason;
use serde_json::Value;

use crate::wire::StreamChunk;
use crate::wire::Usage;

pub(crate) fn assemble<S, E>(events: S) -> impl Stream<Item = ProviderEvent>
where
    S: Stream<Item = Result<eventsource_stream::Event, E>>,
    E: Display,
{
    async_stream::stream! {
        let mut text = String::new();
        let mut tool_calls: HashMap<usize, (Option<String>, String, String)> = HashMap::new();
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
                    yield ProviderEvent::Error(format!("sse: {e}"));
                    return;
                }
            };
            if event.data.trim() == "[DONE]" {
                break;
            }
            let chunk: StreamChunk = match serde_json::from_str(&event.data) {
                Ok(c) => c,
                Err(e) => {
                    yield ProviderEvent::Error(format!("chunk json: {e}"));
                    return;
                }
            };
            if let Some(u) = chunk.usage {
                usage = u;
            }
            for choice in chunk.choices {
                if let Some(r) = choice.finish_reason {
                    finish_reason = Some(r);
                }
                let delta = choice.delta;
                if let Some(content) = delta.content {
                    text.push_str(&content);
                    yield ProviderEvent::Delta(Delta::Text(content));
                }
                for tc in delta.tool_calls {
                    let entry = tool_calls.entry(tc.index).or_insert_with(|| {
                        tool_order.push(tc.index);
                        (None, String::new(), String::new())
                    });
                    if let Some(id) = tc.id {
                        entry.0 = Some(id);
                    }
                    if let Some(name) = tc.function.name {
                        entry.1.push_str(&name);
                    }
                    if let Some(args) = tc.function.arguments {
                        entry.2.push_str(&args);
                    }
                }
            }
        }

        let mut content: Content = Vec::new();
        if !text.is_empty() {
            content.push(Box::new(Text { text }));
        }
        let stop = match finish_reason.as_deref() {
            Some("stop") | None => StopReason::EndTurn,
            Some("tool_calls") => StopReason::ToolUse,
            Some("length") | Some("content_filter") => StopReason::EndTurn,
            Some(other) => {
                yield ProviderEvent::Error(format!("unknown finish_reason {other}"));
                return;
            }
        };
        for idx in tool_order {
            if let Some((id, name, args)) = tool_calls.remove(&idx) {
                let id = id.unwrap_or_default();
                let input = serde_json::from_str(&args).unwrap_or(Value::Null);
                content.push(Box::new(ToolUse { id, name, input }));
            }
        }
        yield ProviderEvent::Done {
            content,
            stop,
            usage: harness_core::provider::Usage {
                input_tokens: usage.prompt_tokens,
                output_tokens: usage.completion_tokens,
            },
        };
    }
}
