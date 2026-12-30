//! Reads a streamed reply from the bytes of its response body: no IO, no clock, no tasks.
//!
//! [`Reader`] splits the bytes into server-sent events and hands each event's data to a [`Reply`],
//! which knows the API's events. How the bytes are cut into chunks never changes what is read.

use harness_core::Delta;
use harness_core::ProviderError;
use harness_core::ProviderErrorKind;
use harness_core::ProviderEvent;
use serde_json::Value;

/// The most bytes one server-sent event may hold.
const MAX_EVENT: usize = 16 << 20;

/// The most bytes a reply may accumulate over its events.
const MAX_REPLY: usize = 64 << 20;

/// A reply being assembled from the data of its events.
pub(crate) trait Reply: Send + 'static {
    /// Read the next event's data, pushing what it streams to `deltas`. Returns
    /// [`ProviderEvent::Done`] for the event that ends the reply; it is not called again after
    /// that, or after an error.
    fn read(
        &mut self,
        data: &str,
        deltas: &mut Vec<Delta>,
    ) -> Result<Option<ProviderEvent>, ProviderError>;
}

/// Turns the bytes of one response body into a [`Reply`]'s events. The last event is a `Done` or
/// an `Error`; bytes after it are ignored.
pub(crate) struct Reader<R> {
    events: EventSplitter,
    /// `None` once the last event was returned.
    reply: Option<R>,
}

impl<R: Reply> Reader<R> {
    pub(crate) fn new(reply: R) -> Self {
        Self { events: EventSplitter::new(MAX_EVENT), reply: Some(reply) }
    }

    pub(crate) fn is_finished(&self) -> bool {
        self.reply.is_none()
    }

    /// Read the next bytes of the body.
    pub(crate) fn feed(&mut self, mut bytes: &[u8]) -> Vec<ProviderEvent> {
        let mut out = Vec::new();
        let mut deltas = Vec::new();
        while let Some(reply) = &mut self.reply {
            let last = match self.events.next(&mut bytes) {
                Ok(None) => break,
                Ok(Some(data)) => reply.read(&data, &mut deltas),
                Err(e) => Err(e),
            };
            out.extend(deltas.drain(..).map(ProviderEvent::Delta));
            if let Some(last) = last.unwrap_or_else(|e| Some(ProviderEvent::Error(e))) {
                out.push(last);
                self.reply = None;
            }
        }
        out
    }

    /// The body ended. Returns an error unless the reply had already finished.
    pub(crate) fn end(&mut self) -> Vec<ProviderEvent> {
        self.fail(ProviderError::transport("the response ended before the reply was complete"))
    }

    /// Reading the body failed with `error`, which is returned unless the reply had already
    /// finished.
    pub(crate) fn fail(&mut self, error: ProviderError) -> Vec<ProviderEvent> {
        self.reply.take().map(|_| ProviderEvent::Error(error)).into_iter().collect()
    }
}

/// Splits bytes into the data of server-sent events, as the [HTML standard] defines them. Only the
/// `data` field is kept. An event the body ends in the middle of is never returned.
///
/// [HTML standard]: https://html.spec.whatwg.org/multipage/server-sent-events.html#parsing-an-event-stream
struct EventSplitter {
    /// The line being read, without its end.
    line: Vec<u8>,
    /// The `data` lines of the event being read, each followed by a line feed.
    data: Vec<u8>,
    /// Whether a line was completed, so a byte order mark can no longer follow.
    past_first_line: bool,
    /// Whether the last byte read was a carriage return, so a line feed belongs to the same line
    /// end.
    after_cr: bool,
    max_event: usize,
}

impl EventSplitter {
    fn new(max_event: usize) -> Self {
        Self {
            line: Vec::new(),
            data: Vec::new(),
            past_first_line: false,
            after_cr: false,
            max_event,
        }
    }

    /// The data of the next event completed by `bytes`, which is advanced past what was read.
    /// `None` once all of `bytes` was read.
    fn next(&mut self, bytes: &mut &[u8]) -> Result<Option<String>, ProviderError> {
        while !bytes.is_empty() {
            if std::mem::take(&mut self.after_cr) && bytes[0] == b'\n' {
                *bytes = &bytes[1..];
                continue;
            }
            let end = bytes.iter().position(|b| matches!(b, b'\n' | b'\r'));
            let (text, rest) = bytes.split_at(end.unwrap_or(bytes.len()));
            if self.line.len() + self.data.len() + text.len() > self.max_event {
                return Err(ProviderError::stream(format!(
                    "a server-sent event is longer than {} bytes",
                    self.max_event
                )));
            }
            self.line.extend_from_slice(text);
            *bytes = rest;
            if let Some((end, rest)) = rest.split_first() {
                self.after_cr = *end == b'\r';
                *bytes = rest;
                if let Some(data) = self.end_line()? {
                    return Ok(Some(data));
                }
            }
        }
        Ok(None)
    }

    /// Read the completed `line`, returning the event's data if it ends one.
    fn end_line(&mut self) -> Result<Option<String>, ProviderError> {
        let mut line = self.line.as_slice();
        if !std::mem::replace(&mut self.past_first_line, true) {
            line = line.strip_prefix(b"\xef\xbb\xbf").unwrap_or(line);
        }
        if line.is_empty() {
            self.line.clear();
            let mut data = std::mem::take(&mut self.data);
            return match data.pop() {
                None => Ok(None),
                Some(_) => String::from_utf8(data).map(Some).map_err(|e| {
                    ProviderError::stream(format!("a server-sent event is not UTF-8: {e}"))
                }),
            };
        }
        let value = match line.strip_prefix(b"data") {
            Some([]) => Some(&[][..]),
            Some([b':', b' ', value @ ..] | [b':', value @ ..]) => Some(value),
            _ => None,
        };
        if let Some(value) = value {
            self.data.extend_from_slice(value);
            self.data.push(b'\n');
        }
        self.line.clear();
        Ok(None)
    }
}

/// How many more bytes a reply may accumulate.
pub(crate) struct Room(usize);

impl Default for Room {
    fn default() -> Self {
        Self(MAX_REPLY)
    }
}

impl Room {
    #[cfg(test)]
    pub(crate) fn of(bytes: usize) -> Self {
        Self(bytes)
    }

    /// Use up `bytes`, failing if fewer are left.
    pub(crate) fn take(&mut self, bytes: usize) -> Result<(), ProviderError> {
        self.0 = self.0.checked_sub(bytes).ok_or_else(|| {
            ProviderError::stream("the reply is larger than this provider accepts")
        })?;
        Ok(())
    }
}

/// The input of a finished call of `tool`, from the JSON text the model wrote. Text that is not a
/// JSON object is an error, and a retryable one, since the model may write valid JSON next time.
pub(crate) fn tool_input(tool: &str, json: &str) -> Result<Value, ProviderError> {
    const SHOWN: usize = 200;
    match serde_json::from_str(json) {
        Ok(input @ Value::Object(_)) => Ok(input),
        _ => {
            let shown: String = json.chars().take(SHOWN).collect();
            Err(ProviderError::new(
                ProviderErrorKind::Server,
                format!("the model called `{tool}` with input that is not a JSON object: {shown}"),
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use hegel::TestCase;
    use hegel::generators as gs;

    use super::*;

    /// The events in `bytes` fed `chunk` bytes at a time, and the error that ended them.
    fn split(bytes: &[u8], chunk: usize, max: usize) -> (Vec<String>, Option<String>) {
        let mut splitter = EventSplitter::new(max);
        let mut events = Vec::new();
        for mut piece in bytes.chunks(chunk) {
            loop {
                match splitter.next(&mut piece) {
                    Ok(Some(event)) => events.push(event),
                    Ok(None) => break,
                    Err(e) => return (events, Some(e.message)),
                }
            }
        }
        (events, None)
    }

    #[test]
    fn events_are_split_as_the_standard_says() {
        for (bytes, expected) in [
            ("data: a\n\ndata:b\n\n", &["a", "b"][..]),
            ("data: a\r\n\r\ndata: b\r\rdata: c\n\r\n", &["a", "b", "c"]),
            ("\u{feff}data: a\n\n", &["a"]),
            ("\n\n: comment\n\nevent: x\nid: 1\nretry: 5\n\ndata: a\n\n", &["a"]),
            ("data: a\ndata:  b\ndata\n\n", &["a\n b\n"]),
            ("data\n\ndata:\n\n", &["", ""]),
            ("database: x\ndata : y\n data: z\n\n", &[]),
            ("data: a\n\ndata: cut off\n", &["a"]),
        ] {
            for chunk in 1..=bytes.len() {
                let (events, error) = split(bytes.as_bytes(), chunk, 100);
                assert_eq!(events, expected, "{bytes:?} in chunks of {chunk}");
                assert_eq!(error, None);
            }
        }
    }

    #[test]
    fn data_that_is_not_utf8_is_an_error_and_other_lines_are_not_read() {
        let (events, error) = split(b": \xff\nevent: \xff\ndata: a\n\ndata: \xff\n\n", 3, 100);
        assert_eq!(events, ["a"]);
        assert!(error.unwrap().contains("not UTF-8"));
    }

    #[test]
    fn an_event_longer_than_the_limit_is_an_error_however_it_is_spread() {
        for bytes in ["data: 0123456789".to_string(), "x".repeat(20), "data: 012\n".repeat(5)] {
            for chunk in [1, 7, 100] {
                let (events, error) = split(bytes.as_bytes(), chunk, 15);
                assert_eq!(events, [""; 0]);
                assert!(error.expect(&bytes).contains("longer than 15 bytes"));
            }
        }
        let short = "data: 0123\n\n".repeat(50);
        assert_eq!(split(short.as_bytes(), 5, 15).0.len(), 50);
    }

    #[hegel::test(test_cases = 1000)]
    fn chunk_boundaries_never_change_the_events(tc: TestCase) {
        let tokens = gs::sampled_from(vec![
            &b"data"[..],
            b":",
            b" ",
            b"\n",
            b"\r",
            b"\r\n",
            b"\n\n",
            b"\xef\xbb\xbf",
            b"x",
            b"\xc3",
            b"\xa9",
            b"event: e",
            b"data: y",
        ]);
        let bytes = tc.draw(gs::vecs(tokens).max_size(40)).concat();
        let chunk = tc.draw(gs::integers::<usize>().min_value(1).max_value(9));
        let max = tc.draw(gs::sampled_from(vec![12, 1000]));
        assert_eq!(split(&bytes, chunk, max), split(&bytes, bytes.len().max(1), max));
    }

    #[test]
    fn tool_input_is_an_object_or_a_retryable_error() {
        assert_eq!(tool_input("t", r#" {"a": 1} "#).unwrap(), serde_json::json!({"a": 1}));
        for json in ["", "{", "[1]", "null", "\"{}\"", "{} {}", "{\"a\":1e999}"] {
            let err = tool_input("read", json).unwrap_err();
            assert!(err.is_retryable(), "{json}");
            assert!(err.message.contains("`read`") && err.message.ends_with(json), "{err}");
        }
    }
}
