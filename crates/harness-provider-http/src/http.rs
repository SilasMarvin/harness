use std::time::Duration;
use std::time::SystemTime;

use futures::stream::BoxStream;
use harness_core::ProviderError;
use harness_core::ProviderErrorKind;
use harness_core::ProviderEvent;
use reqwest::Client;
use reqwest::RequestBuilder;
use reqwest::Response;
use reqwest::header::HeaderMap;
use reqwest::redirect::Policy;

use crate::reader::Reader;
use crate::reader::Reply;

/// The most bytes read of the body of a response that is not a success.
const MAX_ERROR_BODY: usize = 64 << 10;

/// The longest [`ProviderError::retry_after`] reported.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(24 * 60 * 60);

/// An HTTP client that follows no redirects, so a request goes to no host but the one it names.
/// It has no connect, read or total timeout: a stalled connection waits indefinitely.
pub fn client() -> reqwest::Result<Client> {
    Client::builder().redirect(Policy::none()).build()
}

/// Send `request` once and read the response as `reply`. The stream ends with the reply's
/// [`Done`](ProviderEvent::Done) or with an [`Error`](ProviderEvent::Error). Dropping it closes the
/// connection.
///
/// A response that is not a success fails as [`ProviderError::http`] says, with these refinements:
///
/// - `classify` may change the error for what the body says, given up to 64 KiB of it.
/// - [`request_id`](ProviderError::request_id) is what the `request-id` header says, or else
///   `x-request-id`.
/// - A 408 or 409 can be retried, and an `x-should-retry` header of `true` or `false` overrides
///   whether an error can be.
/// - [`retry_after`](ProviderError::retry_after) is what the `retry-after-ms` header asks for, or
///   else `retry-after`, in seconds or as a date. It is at most a day.
/// - A redirect the client did not follow names where it leads, and is never retryable.
///
/// A connection that fails, or a body that ends before the reply does, is a retryable
/// [`Transport`](ProviderErrorKind::Transport) error. A body with no event in it, such as an error
/// page sent as a success, is one too, and its start is in the
/// [detail](ProviderError::detail).
pub fn stream_reply(
    request: RequestBuilder,
    reply: impl Reply,
    classify: impl FnOnce(ProviderError, &str) -> ProviderError + Send + 'static,
) -> BoxStream<'static, ProviderEvent> {
    Box::pin(async_stream::stream! {
        let mut response = match request.send().await {
            Ok(response) => response,
            Err(e) => {
                yield ProviderEvent::Error(request_error(&e));
                return;
            }
        };
        if !response.status().is_success() {
            yield ProviderEvent::Error(response_error(response, classify).await);
            return;
        }
        let mut reader = Reader::new(reply);
        while !reader.is_finished() {
            match response.chunk().await {
                Ok(Some(bytes)) => {
                    for event in reader.feed(&bytes) {
                        yield event;
                    }
                }
                ended => {
                    let last = match ended {
                        Err(e) => reader.fail(ProviderError::transport(with_causes(&e))),
                        Ok(_) => reader.end(),
                    };
                    if let Some(last) = last {
                        yield last;
                    }
                }
            }
        }
    })
}

/// A request that could not be built, as with an invalid URL, or whose redirects the client refused
/// to follow, fails the same way every time; any other failure to send one is a failed connection.
fn request_error(e: &reqwest::Error) -> ProviderError {
    let kind = if e.is_builder() {
        ProviderErrorKind::InvalidRequest
    } else if e.is_redirect() {
        ProviderErrorKind::Other
    } else {
        ProviderErrorKind::Transport
    };
    ProviderError::new(kind, with_causes(e))
}

fn with_causes(e: &reqwest::Error) -> String {
    let mut message = e.to_string();
    let mut cause = std::error::Error::source(e);
    while let Some(e) = cause {
        message.push_str(&format!(": {e}"));
        cause = e.source();
    }
    message
}

async fn response_error(
    mut response: Response,
    classify: impl FnOnce(ProviderError, &str) -> ProviderError,
) -> ProviderError {
    let status = response.status().as_u16();
    let headers = std::mem::take(response.headers_mut());
    if response.status().is_redirection() {
        return redirect_error(status, &headers);
    }
    let mut body = Vec::new();
    let mut unread = None;
    while body.len() < MAX_ERROR_BODY {
        match response.chunk().await {
            Ok(Some(bytes)) => body.extend_from_slice(&bytes),
            Ok(None) => break,
            Err(e) => {
                unread = Some(format!(" <failed to read body: {}>", with_causes(&e)));
                break;
            }
        }
    }
    body.truncate(MAX_ERROR_BODY);
    let body = String::from_utf8_lossy(&body);
    let mut error = classify(ProviderError::http(status, &body), &body);
    error.message.push_str(&unread.unwrap_or_default());
    if let Some(id) = header(&headers, "request-id").or_else(|| header(&headers, "x-request-id")) {
        error = error.with_request_id(id);
    }
    with_retry_headers(error, &headers)
}

/// The query of the address is left out of the message, since it may hold a token.
fn redirect_error(status: u16, headers: &HeaderMap) -> ProviderError {
    let to = headers.get("location").map(|to| String::from_utf8_lossy(to.as_bytes()).into_owned());
    let to = to.as_deref().and_then(|to| to.split(['?', '#']).next()).unwrap_or("no address");
    let mut error = ProviderError::http(status, "").with_kind(ProviderErrorKind::Other);
    error.message.push_str(&format!(
        ": the server redirects to {to}, and the redirect was not followed"
    ));
    error
}

/// Applies `x-should-retry`, which overrides the status, and the rule that a 408 or 409 can be
/// retried, and reads the wait the server asks for.
fn with_retry_headers(mut error: ProviderError, headers: &HeaderMap) -> ProviderError {
    let retry = match header(headers, "x-should-retry") {
        Some("true") => true,
        Some("false") => false,
        _ => error.is_retryable() || matches!(error.status, Some(408 | 409)),
    };
    if retry != error.is_retryable() {
        error.kind = if retry { ProviderErrorKind::Server } else { ProviderErrorKind::Other };
    }
    error.retry_after = retry_after(headers, SystemTime::now());
    error
}

fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name)?.to_str().ok().map(str::trim)
}

/// The wait `headers` ask for, at most [`MAX_RETRY_AFTER`]; `None` if neither header holds a valid
/// one. A date is taken relative to the response's own `date`, or else to `now`, and one in the
/// past asks for no wait.
fn retry_after(headers: &HeaderMap, now: SystemTime) -> Option<Duration> {
    let max = MAX_RETRY_AFTER.as_secs_f64();
    let number = |name| {
        let value = header(headers, name)?;
        let plain = value.bytes().all(|b| b.is_ascii_digit() || b == b'.');
        value.parse::<f64>().ok().filter(|_| plain)
    };
    let date = |name| httpdate::parse_http_date(header(headers, name)?).ok();
    if let Some(ms) = number("retry-after-ms") {
        return Some(Duration::from_secs_f64((ms / 1000.0).min(max)));
    }
    if let Some(seconds) = number("retry-after") {
        return Some(Duration::from_secs_f64(seconds.min(max)));
    }
    let wait = date("retry-after")?.duration_since(date("date").unwrap_or(now));
    Some(wait.unwrap_or_default().min(MAX_RETRY_AFTER))
}

#[cfg(test)]
mod tests {
    use futures::StreamExt;
    use harness_core::Delta;
    use harness_core::StopReason;
    use tokio::io::AsyncReadExt;
    use tokio::io::AsyncWriteExt;
    use tokio::net::TcpListener;
    use tokio::net::TcpStream;

    use super::*;

    /// Streams each event's data as text, until the data is `end`.
    struct Echo;

    impl Reply for Echo {
        fn read(
            &mut self,
            data: &str,
            deltas: &mut Vec<Delta>,
        ) -> Result<Option<ProviderEvent>, ProviderError> {
            if data == "end" {
                let (content, stop) = (Vec::new(), StopReason::EndTurn);
                return Ok(Some(ProviderEvent::Done { content, stop, usage: Default::default() }));
            }
            deltas.push(Delta::Text(data.into()));
            Ok(None)
        }
    }

    /// A local server, and the stream of a request sent to it.
    async fn exchange() -> (TcpListener, BoxStream<'static, ProviderEvent>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let events = stream_reply(client().unwrap().get(url), Echo, |error, _| error);
        (listener, events)
    }

    /// Accept a connection, read the request's head and answer with `response`.
    async fn answer(listener: &TcpListener, response: &str) -> TcpStream {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            head.push(socket.read_u8().await.unwrap());
        }
        socket.write_all(response.as_bytes()).await.unwrap();
        socket
    }

    const OK: &str = "HTTP/1.1 200 OK\r\ncontent-length: 1000\r\n\r\n";

    fn error_of(event: Option<ProviderEvent>) -> ProviderError {
        match event {
            Some(ProviderEvent::Error(e)) => e,
            other => panic!("expected an error, got {other:?}"),
        }
    }

    /// Whether the client closes `socket` within a few seconds.
    async fn is_closed_by_client(mut socket: TcpStream) -> bool {
        let read = tokio::time::timeout(Duration::from_secs(5), socket.read(&mut [0; 16])).await;
        matches!(read, Ok(Ok(0) | Err(_)))
    }

    #[tokio::test]
    async fn events_are_streamed_as_they_arrive_and_the_reply_ends_the_stream() {
        let (listener, mut events) = exchange().await;
        let server = async {
            let mut socket = answer(&listener, &format!("{OK}data: a\n")).await;
            socket.write_all(b"\nda").await.unwrap();
            socket
        };
        let (mut socket, first) = tokio::join!(server, events.next());
        assert!(matches!(first, Some(ProviderEvent::Delta(Delta::Text(t))) if t == "a"));
        socket.write_all(b"ta: end\n\ndata: late\n\n").await.unwrap();
        // The body is not over, but the reply is.
        assert!(matches!(events.next().await, Some(ProviderEvent::Done { .. })));
        assert!(events.next().await.is_none());
    }

    #[tokio::test]
    async fn a_connection_that_breaks_or_ends_early_is_a_retryable_error() {
        for head in [OK, "HTTP/1.1 200 OK\r\nconnection: close\r\n\r\n"] {
            let (listener, mut events) = exchange().await;
            let response = format!("{head}data: a\n\ndata: end\n");
            let (socket, first) = tokio::join!(answer(&listener, &response), events.next());
            assert!(matches!(first, Some(ProviderEvent::Delta(_))));
            drop(socket);
            let error = error_of(events.next().await);
            assert_eq!(error.kind, ProviderErrorKind::Transport, "{error}");
            assert!(events.next().await.is_none());
        }
    }

    #[tokio::test]
    async fn dropping_the_stream_closes_the_connection() {
        let (listener, mut events) = exchange().await;
        let response = format!("{OK}data: a\n\n");
        let (socket, _) = tokio::join!(answer(&listener, &response), events.next());
        drop(events);
        assert!(is_closed_by_client(socket).await, "dropped while the reply streamed");

        let (listener, mut events) = exchange().await;
        let socket = tokio::select! {
            socket = answer(&listener, "") => socket,
            event = events.next() => panic!("nothing was sent, but got {event:?}"),
        };
        drop(events);
        assert!(is_closed_by_client(socket).await, "dropped before the response");
    }

    #[tokio::test]
    async fn an_error_response_that_never_ends_is_cut_off() {
        let (listener, mut events) = exchange().await;
        let server = async {
            let head = "HTTP/1.1 500 Oops\r\nretry-after: 7\r\nrequest-id: req_1\r\n\r\n";
            let mut socket = answer(&listener, head).await;
            while socket.write_all(&[b'x'; 8192]).await.is_ok() {}
        };
        let (_, event) = tokio::join!(server, async {
            let event = events.next().await;
            drop(events);
            event
        });
        let error = error_of(event);
        assert_eq!((error.kind, error.status), (ProviderErrorKind::Server, Some(500)));
        assert_eq!(error.message, "http 500");
        assert!(error.detail().unwrap().len() < 3000);
        assert_eq!(error.retry_after, Some(Duration::from_secs(7)));
        assert_eq!(error.request_id(), Some("req_1"));
    }

    #[tokio::test]
    async fn a_request_that_cannot_be_built_is_not_retryable_and_one_that_cannot_be_sent_is() {
        for (url, retryable) in [("not a url", false), ("http://127.0.0.1:1/", true)] {
            let mut events = stream_reply(client().unwrap().get(url), Echo, |error, _| error);
            let error = error_of(events.next().await);
            assert_eq!(error.is_retryable(), retryable, "{error}");
        }
    }

    fn refined(status: u16, headers: &[(&'static str, &str)]) -> ProviderError {
        let headers = headers.iter().map(|(k, v)| (k.parse().unwrap(), v.parse().unwrap()));
        with_retry_headers(ProviderError::http(status, "body"), &headers.collect())
    }

    #[test]
    fn x_should_retry_overrides_the_status() {
        for (status, header, retryable) in [
            (500, None, true),
            (500, Some("false"), false),
            (429, Some("false"), false),
            (400, None, false),
            (400, Some("true"), true),
            (408, None, true),
            (409, None, true),
            (409, Some("false"), false),
            (402, None, false),
            (504, None, true),
        ] {
            let headers: Vec<_> = header.map(|v| ("x-should-retry", v)).into_iter().collect();
            let error = refined(status, &headers);
            assert_eq!(error.is_retryable(), retryable, "{status} {header:?}");
            assert_eq!(error.status, Some(status));
        }
    }

    #[test]
    fn the_wait_the_server_asks_for_is_read_from_either_header() {
        const DATE: &str = "Tue, 29 Dec 2026 12:00:00 GMT";
        const LATER: &str = "Tue, 29 Dec 2026 12:01:30 GMT";
        let seconds = |s| Some(Duration::from_secs(s));
        for (headers, expected) in [
            (&[][..], None),
            (&[("retry-after", "30")], seconds(30)),
            (&[("retry-after", " 1.5 ")], Some(Duration::from_millis(1500))),
            (&[("retry-after", "0")], seconds(0)),
            (
                &[("retry-after", "30"), ("retry-after-ms", "2500")],
                Some(Duration::from_millis(2500)),
            ),
            (&[("retry-after", "30"), ("retry-after-ms", "soon")], seconds(30)),
            (&[("retry-after", "30"), ("retry-after-ms", "-1")], seconds(30)),
            (&[("retry-after", LATER), ("date", DATE)], seconds(90)),
            (&[("retry-after", LATER), ("date", "today")], seconds(60)),
            (&[("retry-after", DATE), ("date", LATER)], seconds(0)),
            (&[("retry-after", "-5")], None),
            (&[("retry-after", "NaN")], None),
            (&[("retry-after", "inf")], None),
            (&[("retry-after", "")], None),
            (&[("retry-after", "99999999999999999999999")], Some(MAX_RETRY_AFTER)),
            (&[("retry-after", "Fri, 31 Dec 9999 23:59:59 GMT")], Some(MAX_RETRY_AFTER)),
        ] {
            let map = headers.iter().map(|(k, v)| (k.parse().unwrap(), v.parse().unwrap()));
            let now = httpdate::parse_http_date("Tue, 29 Dec 2026 12:00:30 GMT").unwrap();
            assert_eq!(retry_after(&map.collect(), now), expected, "{headers:?}");
        }
        let huge = "9".repeat(400);
        let error = refined(429, &[("retry-after-ms", &huge)]);
        assert_eq!(error.retry_after, Some(MAX_RETRY_AFTER));
        assert_eq!(
            (error.kind, &*error.message),
            (ProviderErrorKind::RateLimited, "http 429")
        );
    }

    #[tokio::test]
    async fn a_redirect_is_an_error_and_the_other_host_hears_nothing() {
        let other = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let to = format!("http://{}/v2", other.local_addr().unwrap());
        for status in ["301", "302", "303", "307", "308"] {
            let (listener, mut events) = exchange().await;
            let response = format!(
                "HTTP/1.1 {status} Moved\r\nlocation: {to}?token=x\r\nx-should-retry: true\r\n\
                 content-length: 0\r\n\r\n"
            );
            let (_, event) = tokio::select! {
                answered = async {
                    tokio::join!(answer(&listener, &response), events.next())
                } => answered,
                _ = other.accept() => panic!("the other host was sent the request"),
            };
            let error = error_of(event);
            assert!(!error.is_retryable(), "{error}");
            assert_eq!(error.status, Some(status.parse().unwrap()));
            assert!(error.message.contains(&to) && !error.message.contains("token"), "{error}");
            assert!(events.next().await.is_none());
        }
    }

    #[tokio::test]
    async fn redirects_a_client_gives_up_on_are_not_retryable() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let client = Client::builder().redirect(Policy::limited(0)).build().unwrap();
        let mut events = stream_reply(client.get(&url), Echo, |error, _| error);
        let response = "HTTP/1.1 302 Found\r\nlocation: /\r\ncontent-length: 0\r\n\r\n";
        let (_, event) = tokio::join!(answer(&listener, response), events.next());
        let error = error_of(event);
        assert_eq!(error.kind, ProviderErrorKind::Other, "{error}");
    }
}
