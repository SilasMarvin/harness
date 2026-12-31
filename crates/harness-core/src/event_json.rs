//! The JSON journals store: what an event may hold, and reading it back.

use std::sync::Arc;

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde::de::Error as _;

use crate::error::Error;
use crate::journal::Record;
use crate::subscription::Event;

/// How deep an event's JSON may nest. Any value a provider or tool parses with `serde_json`, which
/// stops at 127 levels, fits with the event around it.
const MAX_DEPTH: usize = 256;

/// An event nested deeper than this is encoded and decoded on a thread with [`DEEP_STACK`]: nested
/// content blocks can take tens of kilobytes of stack a level, more than the caller may have left.
const DEEP: usize = 32;
const DEEP_STACK: usize = 64 << 20;

/// The JSON a journal stores.
impl Event {
    /// The event as one line of JSON that [`from_json`](Self::from_json) reads back. A journal
    /// that stores only what this returns never holds a record it cannot load.
    ///
    /// Fails with [`Error::Journal`] for an event that does not serialize, that nests more than
    /// 256 levels deep, or that does not read back as the same kind of event of the same agent. An
    /// event refused for its depth is never freed, since freeing a value recurses as deep as it
    /// nests and could overflow the stack.
    pub fn to_json(self: &Arc<Self>) -> Result<String, Error> {
        let refuse =
            |why: String| Error::Journal(format!("`{}` cannot be journaled: {why}", self.tag()));
        let encoded = match encode(self, DEEP) {
            None => on_deep_stack(|| encode(self, MAX_DEPTH)).map_err(|e| refuse(e.to_string()))?,
            shallow => shallow,
        };
        let Some(json) = encoded else {
            std::mem::forget(self.clone());
            return Err(refuse(format!("it nests more than {MAX_DEPTH} levels deep")));
        };
        let json = json.map_err(|e| refuse(e.to_string()))?;
        let read =
            Self::from_json(&json).map_err(|e| refuse(format!("it would not load again: {e}")))?;
        if (read.tag(), read.agent()) != (self.tag(), self.agent()) {
            return Err(refuse("it would load as a different event".into()));
        }
        Ok(json)
    }

    /// The event `json` holds. An unknown tag, or a [feature](crate::event::UnknownEvent) this
    /// build lacks, reads as [`Event::Unknown`]; anything else that is not an event, and JSON nested
    /// more than 256 levels deep, is an error.
    pub fn from_json(json: &str) -> serde_json::Result<Self> {
        decode(json, MAX_DEPTH)
    }
}

impl Record {
    /// The record `json` holds, as [`Event::from_json`] reads the event in it.
    pub fn from_json(json: &str) -> serde_json::Result<Self> {
        decode(json, MAX_DEPTH + 1)
    }
}

/// `event` as JSON; `None` if it nests deeper than `max_depth`.
fn encode(event: &Event, max_depth: usize) -> Option<serde_json::Result<String>> {
    let mut json = Vec::new();
    let mut limit = DepthLimit { left: max_depth, exceeded: false };
    let written =
        event.serialize(&mut serde_json::Serializer::with_formatter(&mut json, &mut limit));
    if limit.exceeded {
        return None;
    }
    let json = written.and_then(|()| String::from_utf8(json).map_err(serde_json::Error::custom));
    Some(json)
}

/// Runs `f` on a thread with [`DEEP_STACK`].
pub(crate) fn on_deep_stack<T: Send>(f: impl FnOnce() -> T + Send) -> std::io::Result<T> {
    std::thread::scope(|scope| {
        let thread = std::thread::Builder::new().stack_size(DEEP_STACK).spawn_scoped(scope, f)?;
        Ok(thread.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic)))
    })
}

/// Parses `json` without `serde_json`'s own limit of 127 levels, refusing it past `max_depth`.
fn decode<T: DeserializeOwned + Send>(json: &str, max_depth: usize) -> serde_json::Result<T> {
    let depth = nesting(json.as_bytes());
    if depth > max_depth {
        return Err(serde_json::Error::custom(format!(
            "it nests {depth} levels deep, more than {max_depth}"
        )));
    }
    let parse = || {
        let mut deserializer = serde_json::Deserializer::from_str(json);
        deserializer.disable_recursion_limit();
        let value = T::deserialize(&mut deserializer)?;
        deserializer.end()?;
        Ok(value)
    };
    if depth <= DEEP {
        return parse();
    }
    on_deep_stack(parse).map_err(serde_json::Error::io)?
}

/// How deep the arrays and objects of `json` nest, read without recursion.
fn nesting(json: &[u8]) -> usize {
    let (mut depth, mut deepest) = (0_usize, 0);
    let mut bytes = json.iter();
    while let Some(byte) = bytes.next() {
        match byte {
            b'{' | b'[' => {
                depth += 1;
                deepest = deepest.max(depth);
            }
            b'}' | b']' => depth = depth.saturating_sub(1),
            b'"' => {
                while let Some(byte) = bytes.next() {
                    match byte {
                        b'\\' => _ = bytes.next(),
                        b'"' => break,
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    deepest
}

/// Whether `value` serializes to JSON that nests at most `levels` deep. Recurses no deeper than
/// that. Fails if it does not serialize.
pub(crate) fn serializes_within(
    value: &(impl Serialize + ?Sized),
    levels: usize,
) -> serde_json::Result<bool> {
    let mut limit = DepthLimit { left: levels, exceeded: false };
    let sink = std::io::sink();
    let written = value.serialize(&mut serde_json::Serializer::with_formatter(sink, &mut limit));
    if limit.exceeded { Ok(false) } else { written.map(|()| true) }
}

/// Writes compact JSON, and fails on entering a level too many, before serializing a deeper value
/// can overflow the stack.
struct DepthLimit {
    /// Further levels that may be entered.
    left: usize,
    exceeded: bool,
}

impl DepthLimit {
    fn enter(&mut self) -> std::io::Result<()> {
        self.exceeded |= self.left == 0;
        if self.exceeded {
            return Err(std::io::Error::other("nested too deep"));
        }
        self.left -= 1;
        Ok(())
    }
}

impl serde_json::ser::Formatter for &mut DepthLimit {
    fn begin_array<W: ?Sized + std::io::Write>(&mut self, writer: &mut W) -> std::io::Result<()> {
        self.enter()?;
        writer.write_all(b"[")
    }
    fn end_array<W: ?Sized + std::io::Write>(&mut self, writer: &mut W) -> std::io::Result<()> {
        self.left += 1;
        writer.write_all(b"]")
    }
    fn begin_object<W: ?Sized + std::io::Write>(&mut self, writer: &mut W) -> std::io::Result<()> {
        self.enter()?;
        writer.write_all(b"{")
    }
    fn end_object<W: ?Sized + std::io::Write>(&mut self, writer: &mut W) -> std::io::Result<()> {
        self.left += 1;
        writer.write_all(b"}")
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::id::AgentId;

    fn value(event: &Event) -> serde_json::Value {
        serde_json::to_value(event).unwrap()
    }

    /// A durable event holding `data`.
    fn note(data: serde_json::Value) -> Arc<Event> {
        let custom =
            crate::event::Custom { agent: AgentId::new(), kind: "n".into(), data, durable: true };
        Arc::new(custom.into())
    }

    /// `levels` arrays, one inside the other.
    fn nested(levels: usize) -> serde_json::Value {
        (0..levels).fold(json!(1), |inner, _| serde_json::Value::Array(vec![inner]))
    }

    #[test]
    fn an_event_as_deep_as_the_limit_loads_and_a_deeper_one_is_refused() {
        let deepest = note(nested(MAX_DEPTH - 1));
        let json = deepest.to_json().unwrap();
        assert_eq!(value(&Event::from_json(&json).unwrap()), value(&deepest));
        let line = format!("{{\"seq\":0,\"ts_millis\":0,\"event\":{json}}}");
        assert!(Record::from_json(&line).is_ok(), "a record adds a level of its own");

        let error = note(nested(MAX_DEPTH)).to_json().unwrap_err();
        assert!(error.to_string().contains("256 levels deep"), "got: {error}");
        assert!(Event::from_json(&json.replace("[1]", "[[1]]")).is_err());
    }

    #[test]
    fn a_value_too_deep_to_free_is_refused_without_overflowing_the_stack() {
        let event = note(nested(1_000_000));
        assert!(event.to_json().is_err());
        drop(event);
        let hostile = format!("{{\"event\":\"x\",\"a\":{}", "[".repeat(1_000_000));
        assert!(Event::from_json(&hostile).is_err());
    }

    #[test]
    fn content_nested_to_the_limit_encodes_and_decodes_on_a_small_stack() {
        let results = (MAX_DEPTH - 4) / 2;
        let open = r#"{"type":"tool_result","id":"a","content":["#;
        let json = format!(
            r#"{{"event":"message_appended","agent":"{}","message":{{"role":"tool","content":[{}{}]}}}}"#,
            AgentId::new(),
            open.repeat(results),
            r#"],"is_error":false}"#.repeat(results),
        );
        let thread = std::thread::Builder::new().stack_size(1 << 20);
        let decode = move || Arc::new(Event::from_json(&json).unwrap()).to_json().unwrap() == json;
        assert!(thread.spawn(decode).unwrap().join().unwrap());
    }

    #[test]
    fn brackets_and_quotes_in_strings_do_not_count_as_nesting() {
        let text = "[{\"\\".repeat(MAX_DEPTH);
        let event = note(json!({ "text": text }));
        let read = Event::from_json(&event.to_json().unwrap()).unwrap();
        assert_eq!(value(&read), value(&event));
    }

    #[test]
    fn floats_load_as_they_were_written() {
        for bits in (0..2_000_u64).map(|i| i.wrapping_mul(0x9E37_79B9_7F4A_7C15)) {
            let float = f64::from_bits(bits);
            if !float.is_finite() {
                continue;
            }
            let event = note(json!(float));
            let Event::Custom(read) = Event::from_json(&event.to_json().unwrap()).unwrap() else {
                panic!("not a custom event")
            };
            assert_eq!(read.data.as_f64().map(f64::to_bits), Some(bits), "{float:e}");
        }
    }

    #[test]
    fn an_event_that_would_not_load_again_is_refused() {
        // Loads as another event: the tag is one this build knows.
        let disguised = crate::event::UnknownEvent::new(
            "agent_finished".into(),
            serde_json::Map::from_iter([("agent".to_string(), json!(AgentId::new()))]),
        );
        let error = Arc::new(Event::Unknown(disguised.unwrap())).to_json().unwrap_err();
        assert!(error.to_string().contains("would not load again"), "got: {error}");
    }
}
