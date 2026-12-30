//! Moves the bytes of one HTTP exchange into a [`Reader`]. Dropping the stream drops the request
//! or the response with it, which closes the connection.

use futures::stream::BoxStream;
use harness_core::ProviderError;
use harness_core::ProviderErrorKind;
use harness_core::ProviderEvent;
use reqwest::RequestBuilder;
use reqwest::Response;
use reqwest::header::HeaderMap;

use crate::reader::Reader;
use crate::reader::Reply;

/// The most bytes read of the body of a response that is not a success.
const MAX_ERROR_BODY: usize = 64 << 10;

/// Send `request` and read its response as `reply`. A response that is not a success fails with
/// [`ProviderError::http`], refined by `classify` from the body and then by the retry headers.
pub(crate) fn stream(
    request: RequestBuilder,
    reply: impl Reply,
    classify: fn(ProviderError, &str) -> ProviderError,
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
            let events = match response.chunk().await {
                Ok(Some(bytes)) => reader.feed(&bytes),
                Ok(None) => reader.end(),
                Err(e) => reader.fail(ProviderError::transport(with_causes(&e))),
            };
            for event in events {
                yield event;
            }
        }
    })
}

/// A request that could not be built, as with an invalid URL, fails the same way every time; any
/// other failure to send one is a failed connection.
fn request_error(e: &reqwest::Error) -> ProviderError {
    let kind = if e.is_builder() {
        ProviderErrorKind::InvalidRequest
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
    classify: fn(ProviderError, &str) -> ProviderError,
) -> ProviderError {
    let status = response.status().as_u16();
    let headers = std::mem::take(response.headers_mut());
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
    with_retry_headers(error, &headers)
}

/// Applies `x-should-retry`, which overrides the status, and the rule that a 408 or 409 can be
/// retried. The wait a `retry-after` header asks for is added to the message as the server wrote
/// it.
fn with_retry_headers(mut error: ProviderError, headers: &HeaderMap) -> ProviderError {
    let header = |name| headers.get(name).and_then(|v| v.to_str().ok());
    let retry = match header("x-should-retry") {
        Some("true") => true,
        Some("false") => false,
        _ => error.is_retryable() || matches!(error.status, Some(408 | 409)),
    };
    if retry != error.is_retryable() {
        error.kind = if retry { ProviderErrorKind::Server } else { ProviderErrorKind::Other };
    }
    for name in ["retry-after-ms", "retry-after"] {
        if let Some(wait) = header(name) {
            error.message.push_str(&format!(" ({name}: {wait})"));
        }
    }
    error
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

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
        let events = stream(reqwest::Client::new().get(url), Echo, |error, _| error);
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
            let head = "HTTP/1.1 500 Oops\r\nretry-after: 7\r\n\r\n";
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
        assert!(error.message.len() < 3000, "{}", error.message.len());
        assert!(error.message.ends_with("(retry-after: 7)"), "{error}");
    }

    #[tokio::test]
    async fn a_request_that_cannot_be_built_is_not_retryable_and_one_that_cannot_be_sent_is() {
        for (url, retryable) in [("not a url", false), ("http://127.0.0.1:1/", true)] {
            let mut events = stream(reqwest::Client::new().get(url), Echo, |error, _| error);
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
    fn the_wait_the_server_asks_for_is_in_the_message() {
        let error = refined(429, &[("retry-after", "30"), ("retry-after-ms", "29500")]);
        assert_eq!(error.message, "http 429: body (retry-after-ms: 29500) (retry-after: 30)");
        assert_eq!(error.kind, ProviderErrorKind::RateLimited);
    }
}
