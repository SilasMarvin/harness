use harness_core::Delta;
use harness_core::ProviderError;
use harness_core::ProviderEvent;
use harness_core::Usage;

/// The most bytes one server-sent event may hold.
const MAX_EVENT: usize = 16 << 20;

/// The most bytes of data the events of one reply may hold together.
const MAX_REPLY: usize = 256 << 20;

/// A reply being assembled from the data of its server-sent events. What it returns must hold what
/// [`Provider`](harness_core::Provider) requires of a reply.
pub trait Reply: Send + 'static {
    /// Read the next event's data, pushing what it streams to `deltas`. The event that ends the
    /// reply returns [`ProviderEvent::Done`], and one that shows the reply cannot be read an error;
    /// `read` is not called again after either.
    fn read(
        &mut self,
        data: &str,
        deltas: &mut Vec<Delta>,
    ) -> Result<Option<ProviderEvent>, ProviderError>;

    /// What the events read so far say the call used; `None` if they say nothing. Core records it
    /// for a call that fails or is stopped before its reply is complete.
    fn usage(&self) -> Option<Usage> {
        None
    }
}

/// Reads a [`Reply`] from the bytes of a response body, with no IO of its own. How the bytes are
/// cut into chunks never changes what is read.
///
/// The bytes are server-sent events, of which only the `data` is used. An event of more than 16
/// MiB, or a reply whose events hold more than 256 MiB, is an error.
pub struct Reader<R> {
    events: EventSplitter,
    /// How many more bytes of data the reply's events may hold.
    room: usize,
    /// `None` once the last event was returned.
    reply: Option<R>,
    /// The usage last returned.
    usage: Option<Usage>,
    /// The body's first [`ProviderError::MAX_DETAIL_LEN`] bytes, until an event was read.
    start: Option<Vec<u8>>,
}

impl<R: Reply> Reader<R> {
    /// A reader of the body from its first byte.
    pub fn new(reply: R) -> Self {
        let events = EventSplitter::new(MAX_EVENT);
        Self {
            events,
            room: MAX_REPLY,
            reply: Some(reply),
            usage: None,
            start: Some(Vec::new()),
        }
    }

    pub(crate) fn is_finished(&self) -> bool {
        self.reply.is_none()
    }

    /// Read the next bytes of the body, returning the events they complete. The last event of a
    /// reply is a [`Done`](ProviderEvent::Done) or an [`Error`](ProviderEvent::Error); bytes after
    /// it are ignored.
    pub fn feed(&mut self, mut bytes: &[u8]) -> Vec<ProviderEvent> {
        let mut out = Vec::new();
        let mut deltas = Vec::new();
        if let Some(start) = &mut self.start {
            let more = bytes.len().min(ProviderError::MAX_DETAIL_LEN - start.len());
            start.extend_from_slice(&bytes[..more]);
        }
        while let Some(reply) = &mut self.reply {
            let last = match self.events.next(&mut bytes) {
                Ok(None) => break,
                Ok(Some(data)) => {
                    self.start = None;
                    match self.room.checked_sub(data.len()) {
                        Some(room) => {
                            self.room = room;
                            reply.read(&data, &mut deltas)
                        }
                        None => Err(ProviderError::stream("the reply is too large to read")),
                    }
                }
                Err(e) => Err(e),
            };
            out.extend(deltas.drain(..).map(ProviderEvent::Delta));
            // A `Done` says itself what the call used.
            if !matches!(last, Ok(Some(ProviderEvent::Done { .. })))
                && let Some(usage) = reply.usage()
                && self.usage.replace(usage) != Some(usage)
            {
                out.push(ProviderEvent::Usage(usage));
            }
            if let Some(last) = last.unwrap_or_else(|e| Some(ProviderEvent::Error(e))) {
                out.push(last);
                self.reply = None;
            }
        }
        out
    }

    /// The body ended. Returns a retryable
    /// [`Transport`](harness_core::ProviderErrorKind::Transport) error, unless the last event
    /// was already returned. If the body held no event, as an error page or a JSON error does, its
    /// start is the error's [`detail`](ProviderError::detail).
    pub fn end(&mut self) -> Option<ProviderEvent> {
        let mut message = String::from("the response ended before the reply was complete");
        let start = self.start.take().unwrap_or_default();
        let start = String::from_utf8_lossy(&start);
        if !start.trim().is_empty() {
            message.push_str(", with no event in it");
        }
        self.fail(ProviderError::transport(message).with_detail(&start))
    }

    /// Reading the body failed with `error`, which is returned unless the last event was already.
    pub(crate) fn fail(&mut self, error: ProviderError) -> Option<ProviderEvent> {
        self.reply.take().map(|_| ProviderEvent::Error(error))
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

#[cfg(test)]
mod tests {
    use harness_core::ProviderErrorKind;
    use hegel::TestCase;
    use hegel::generators as gs;

    use super::*;

    /// Streams each event's data and never finishes.
    struct Endless;

    impl Reply for Endless {
        fn read(
            &mut self,
            data: &str,
            deltas: &mut Vec<Delta>,
        ) -> Result<Option<ProviderEvent>, ProviderError> {
            deltas.push(Delta::Text(data.into()));
            Ok(None)
        }
    }

    #[test]
    fn a_reply_that_never_ends_is_cut_off() {
        let mut reader = Reader { room: 10, ..Reader::new(Endless) };
        let events = reader.feed("data: 1234\n\n".repeat(5).as_bytes());
        let [ProviderEvent::Delta(_), ProviderEvent::Delta(_), ProviderEvent::Error(error)] =
            events.as_slice()
        else {
            panic!("{events:?}");
        };
        assert_eq!(error.kind, ProviderErrorKind::Stream);
        assert!(error.message.contains("too large"), "{error}");
        assert!(reader.feed(b"data: late\n\n").is_empty() && reader.end().is_none());
    }

    #[test]
    fn a_body_that_is_no_event_stream_is_shown_in_the_error() {
        const ENDED: &str = "the response ended before the reply was complete";
        let json = r#"{"error": {"message": "Bad key"}}"#;
        let page = format!("<!doctype html>\n\n<p>data: none</p>\n{}", "x".repeat(5000));
        let start = &page[..ProviderError::MAX_DETAIL_LEN];
        for (body, shown) in [
            ("", None),
            (" \n\n", None),
            ("data: a\n\n{", None),
            (json, Some(json)),
            (&page, Some(start)),
        ] {
            for chunk in [1, 7, 5000] {
                let mut reader = Reader::new(Endless);
                for bytes in body.as_bytes().chunks(chunk) {
                    reader.feed(bytes);
                }
                let Some(ProviderEvent::Error(error)) = reader.end() else { panic!("{body}") };
                let blank = if shown.is_some() { ", with no event in it" } else { "" };
                assert_eq!(error.message, format!("{ENDED}{blank}"));
                assert_eq!(error.detail().map(|d| d.trim_end_matches('…')), shown);
                assert_eq!(error.kind, ProviderErrorKind::Transport);
            }
        }
    }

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
}
