//! SSE chunk → `ProviderEvent` assembly for OpenAI Chat Completions.
//!
//! Tracks in-flight tool calls by their `index` (the delta stream doesn't
//! guarantee `id` is present on every chunk — it arrives with the first one).
//! Splits inline `<think>...</think>` markers out of the text stream so
//! reasoning never reaches `TextDelta` consumers as ordinary prose.

use std::collections::HashMap;
use std::fmt::Display;

use futures::stream::Stream;
use futures::stream::StreamExt;
use harness_core::content::Content;
use harness_core::content::Reasoning;
use harness_core::content::Text;
use harness_core::content::ToolUse;
use harness_core::provider::Delta;
use harness_core::provider::ProviderEvent;
use harness_core::provider::StopReason;
use serde_json::Value;

use crate::wire::StreamChunk;
use crate::wire::Usage;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ThinkState {
    Text,
    Reasoning,
}

const THINK_OPEN: &str = "<think>";
const THINK_CLOSE: &str = "</think>";

/// State machine that splits text deltas on `<think>`/`</think>` boundaries.
/// Maintains a one-delta lookahead so a tag split across two SSE chunks is
/// reassembled: the tail of one feed becomes the head of the next.
struct ThinkSplitter {
    state: ThinkState,
    text_buf: String,
    reasoning_buf: String,
    /// Bytes carried over from the previous feed that could be the start of
    /// the next open/close tag. Always a (possibly empty) ASCII prefix of
    /// either `<think>` or `</think>`; never crosses a state boundary.
    pending: String,
}

impl ThinkSplitter {
    fn new() -> Self {
        Self {
            state: ThinkState::Text,
            text_buf: String::new(),
            reasoning_buf: String::new(),
            pending: String::new(),
        }
    }

    /// Process one SSE content delta, returning any `Delta` events it yields.
    /// The pending buffer is updated in place; the caller does not need to
    /// thread it through subsequent calls.
    fn feed(&mut self, delta: &str) -> Vec<Delta> {
        let mut out = Vec::new();
        let mut rest = format!("{}{}", self.pending, delta);
        self.pending.clear();

        while !rest.is_empty() {
            match self.state {
                ThinkState::Text => {
                    if let Some(idx) = rest.find(THINK_OPEN) {
                        let before = &rest[..idx];
                        if !before.is_empty() {
                            out.push(Delta::Text(before.to_string()));
                            self.text_buf.push_str(before);
                        }
                        rest.drain(..idx + THINK_OPEN.len());
                        self.state = ThinkState::Reasoning;
                    } else {
                        let partial = longest_prefix_suffix(&rest, THINK_OPEN);
                        if partial > 0 {
                            let split_at = rest.len() - partial;
                            let safe = rest[..split_at].to_string();
                            let tail = rest[split_at..].to_string();
                            self.pending = tail;
                            if !safe.is_empty() {
                                out.push(Delta::Text(safe.clone()));
                                self.text_buf.push_str(&safe);
                            }
                        } else {
                            out.push(Delta::Text(rest.clone()));
                            self.text_buf.push_str(&rest);
                        }
                        rest.clear();
                    }
                }
                ThinkState::Reasoning => {
                    if let Some(idx) = rest.find(THINK_CLOSE) {
                        let before = &rest[..idx];
                        if !before.is_empty() {
                            out.push(Delta::Reasoning(before.to_string()));
                            self.reasoning_buf.push_str(before);
                        }
                        rest.drain(..idx + THINK_CLOSE.len());
                        self.state = ThinkState::Text;
                    } else {
                        let partial = longest_prefix_suffix(&rest, THINK_CLOSE);
                        if partial > 0 {
                            let split_at = rest.len() - partial;
                            let safe = rest[..split_at].to_string();
                            let tail = rest[split_at..].to_string();
                            self.pending = tail;
                            if !safe.is_empty() {
                                out.push(Delta::Reasoning(safe.clone()));
                                self.reasoning_buf.push_str(&safe);
                            }
                        } else {
                            out.push(Delta::Reasoning(rest.clone()));
                            self.reasoning_buf.push_str(&rest);
                        }
                        rest.clear();
                    }
                }
            }
        }
        out
    }
}

/// Longest proper prefix of `tag` that also appears as a suffix of `s`.
/// Returns 0 if no prefix of length ≥ 1 matches. Both arguments are assumed
/// to be valid UTF-8; `tag` is ASCII.
fn longest_prefix_suffix(s: &str, tag: &str) -> usize {
    let max = std::cmp::min(s.len(), tag.len().saturating_sub(1));
    for k in (1..=max).rev() {
        if s.ends_with(&tag[..k]) {
            return k;
        }
    }
    0
}

pub(crate) fn assemble<S, E>(events: S) -> impl Stream<Item = ProviderEvent>
where
    S: Stream<Item = Result<eventsource_stream::Event, E>>,
    E: Display,
{
    async_stream::stream! {
        let mut splitter = ThinkSplitter::new();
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
                    for segment in splitter.feed(&content) {
                        yield ProviderEvent::Delta(segment);
                    }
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

        // Mirrors OpenAI Responses API ordering: reasoning first, then text,
        // then tool_use.
        let mut content: Content = Vec::new();
        if !splitter.reasoning_buf.is_empty() {
            content.push(Box::new(Reasoning { text: std::mem::take(&mut splitter.reasoning_buf) }));
        }
        if !splitter.text_buf.is_empty() {
            content.push(Box::new(Text { text: std::mem::take(&mut splitter.text_buf) }));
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_pure_text_passes_through() {
        let mut s = ThinkSplitter::new();
        let segs = s.feed("hello");
        assert_eq!(segs, vec![Delta::Text("hello".into())]);
        assert_eq!(s.text_buf, "hello");
        assert_eq!(s.reasoning_buf, "");
        assert_eq!(s.pending, "");
    }

    #[test]
    fn split_think_tag_at_start() {
        let mut s = ThinkSplitter::new();
        let segs = s.feed("<think>foo");
        assert_eq!(s.state, ThinkState::Reasoning);
        assert_eq!(segs, vec![Delta::Reasoning("foo".into())]);
        assert_eq!(s.text_buf, "");
        assert_eq!(s.reasoning_buf, "foo");
    }

    #[test]
    fn split_close_tag_at_end_of_delta() {
        // The closing tag only matters when already in Reasoning state.
        // A `</think>` in Text state is plain text (no implicit reasoning
        // was opened).
        let mut s = ThinkSplitter::new();
        let segs = s.feed("foo</think>");
        assert_eq!(s.state, ThinkState::Text);
        assert_eq!(segs, vec![Delta::Text("foo</think>".into())]);
        assert_eq!(s.text_buf, "foo</think>");
        assert_eq!(s.reasoning_buf, "");
    }

    #[test]
    fn split_complete_pair_in_one_delta() {
        let mut s = ThinkSplitter::new();
        let segs = s.feed("<think>thinking</think>");
        assert_eq!(s.state, ThinkState::Text);
        assert_eq!(segs, vec![Delta::Reasoning("thinking".into())]);
        assert_eq!(s.reasoning_buf, "thinking");
        assert_eq!(s.text_buf, "");
    }

    #[test]
    fn split_text_then_think_in_one_delta() {
        let mut s = ThinkSplitter::new();
        let segs = s.feed("hello<think>thinking");
        assert_eq!(s.state, ThinkState::Reasoning);
        assert_eq!(segs, vec![Delta::Text("hello".into()), Delta::Reasoning("thinking".into())]);
        assert_eq!(s.text_buf, "hello");
        assert_eq!(s.reasoning_buf, "thinking");
    }

    #[test]
    fn split_think_then_text_in_one_delta() {
        let mut s = ThinkSplitter::new();
        s.state = ThinkState::Reasoning;
        let segs = s.feed("mid</think>end");
        assert_eq!(s.state, ThinkState::Text);
        assert_eq!(segs, vec![Delta::Reasoning("mid".into()), Delta::Text("end".into())]);
        assert_eq!(s.text_buf, "end");
        assert_eq!(s.reasoning_buf, "mid");
    }

    #[test]
    fn split_text_think_text_spanning_one_delta() {
        let mut s = ThinkSplitter::new();
        let segs = s.feed("a<think>b</think>c");
        assert_eq!(s.state, ThinkState::Text);
        assert_eq!(
            segs,
            vec![Delta::Text("a".into()), Delta::Reasoning("b".into()), Delta::Text("c".into()),]
        );
        assert_eq!(s.text_buf, "ac");
        assert_eq!(s.reasoning_buf, "b");
    }

    #[test]
    fn split_tag_split_across_two_deltas() {
        let mut s = ThinkSplitter::new();
        let segs1 = s.feed("hello<thi");
        assert_eq!(segs1, vec![Delta::Text("hello".into())]);
        assert_eq!(s.pending, "<thi");
        assert_eq!(s.state, ThinkState::Text);

        let segs2 = s.feed("nk>foo</think>");
        assert_eq!(s.state, ThinkState::Text);
        assert_eq!(segs2, vec![Delta::Reasoning("foo".into())]);
        assert_eq!(s.text_buf, "hello");
        assert_eq!(s.reasoning_buf, "foo");
    }

    #[test]
    fn split_multiple_think_pairs() {
        let mut s = ThinkSplitter::new();
        let segs = s.feed("<think>a</think><think>b</think>");
        assert_eq!(s.state, ThinkState::Text);
        assert_eq!(segs, vec![Delta::Reasoning("a".into()), Delta::Reasoning("b".into())]);
        assert_eq!(s.reasoning_buf, "ab");
        assert_eq!(s.text_buf, "");
    }

    #[test]
    fn split_multiple_think_pairs_with_text_around() {
        let mut s = ThinkSplitter::new();
        let segs = s.feed("x<think>a</think>y<think>b</think>z");
        assert_eq!(s.state, ThinkState::Text);
        assert_eq!(
            segs,
            vec![
                Delta::Text("x".into()),
                Delta::Reasoning("a".into()),
                Delta::Text("y".into()),
                Delta::Reasoning("b".into()),
                Delta::Text("z".into()),
            ]
        );
        assert_eq!(s.text_buf, "xyz");
        assert_eq!(s.reasoning_buf, "ab");
    }

    #[test]
    fn split_close_tag_split_across_two_deltas() {
        let mut s = ThinkSplitter::new();
        s.state = ThinkState::Reasoning;
        let segs1 = s.feed("foo</thin");
        assert_eq!(segs1, vec![Delta::Reasoning("foo".into())]);
        assert_eq!(s.pending, "</thin");
        assert_eq!(s.state, ThinkState::Reasoning);

        let segs2 = s.feed("k>tail");
        assert_eq!(s.state, ThinkState::Text);
        assert_eq!(segs2, vec![Delta::Text("tail".into())]);
        assert_eq!(s.reasoning_buf, "foo");
        assert_eq!(s.text_buf, "tail");
    }

    #[test]
    fn longest_prefix_suffix_matches_partial_tag() {
        // We only ever call this when the full tag is NOT in the string
        // (otherwise `find` returns Some). So we expect proper-prefix matches.
        assert_eq!(longest_prefix_suffix("abc<thi", "<think>"), 4);
        assert_eq!(longest_prefix_suffix("abc<th", "<think>"), 3);
        assert_eq!(longest_prefix_suffix("abc<t", "<think>"), 2);
        assert_eq!(longest_prefix_suffix("abc<", "<think>"), 1);
        assert_eq!(longest_prefix_suffix("abcd", "<think>"), 0);
        assert_eq!(longest_prefix_suffix("hello", "<think>"), 0);
        // Closing tag analogue.
        assert_eq!(longest_prefix_suffix("foo</thi", "</think>"), 5);
        assert_eq!(longest_prefix_suffix("foo</th", "</think>"), 4);
    }
}
