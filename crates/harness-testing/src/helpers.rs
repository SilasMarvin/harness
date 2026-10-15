use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use harness_core::Event;
use harness_core::Events;
use harness_core::Message;
use harness_core::Record;
use harness_core::ToolResult;
use harness_core::ToolUse;

/// Checks that every tool use in `messages` is answered by exactly one tool result before the
/// next assistant message, and that every tool result answers an earlier tool use. Returns a
/// description of the first violation.
pub fn check_tool_pairing(messages: &[Arc<Message>]) -> Result<(), String> {
    let mut pending: HashSet<String> = HashSet::new();
    for (i, message) in messages.iter().enumerate() {
        let uses: Vec<&ToolUse> =
            message.content.iter().filter_map(|b| b.as_any().downcast_ref::<ToolUse>()).collect();
        if !uses.is_empty() {
            if !pending.is_empty() {
                return Err(format!("message {i} uses tools while {pending:?} are unanswered"));
            }
            for tu in uses {
                if !pending.insert(tu.id.clone()) {
                    return Err(format!("message {i} repeats tool use id {}", tu.id));
                }
            }
            continue;
        }
        for result in message.content.iter().filter_map(|b| b.as_any().downcast_ref::<ToolResult>())
        {
            if !pending.remove(&result.id) {
                return Err(format!(
                    "message {i} has a tool result for {}, which is not an unanswered tool use",
                    result.id
                ));
            }
        }
        if message.role == harness_core::Role::Assistant && !pending.is_empty() {
            return Err(format!("assistant message {i} follows unanswered tool uses {pending:?}"));
        }
    }
    if pending.is_empty() { Ok(()) } else { Err(format!("tool uses {pending:?} are unanswered")) }
}

/// Every message appended to an agent's history, in order: the messages of its
/// `MessageAppended` records. Every other event is ignored, context checkpoints included, so this
/// keeps messages a checkpoint has since removed from the history; [`harness_core::history`]
/// rebuilds the history as a resume does. Pass one agent's records, as
/// [`Journal::load`](harness_core::Journal::load) returns them: another agent's messages would be
/// interleaved.
pub fn transcript(records: impl IntoIterator<Item = Record>) -> Vec<Arc<Message>> {
    let appended = records.into_iter().filter_map(|r| match &*r.event {
        Event::MessageAppended(appended) => Some(appended.message.clone()),
        _ => None,
    });
    appended.collect()
}

/// Collect events from `events` until `finished` `AgentFinished` events have been seen or the
/// subscription ends. Lag markers are collected like any other event. Panics after `timeout`.
pub async fn drain_events(
    mut events: Events,
    finished: usize,
    timeout: Duration,
) -> Vec<Arc<Event>> {
    let drain = async {
        let mut out = Vec::new();
        let mut seen = 0;
        while seen < finished {
            let Ok(ev) = events.recv().await else { break };
            if matches!(*ev, Event::AgentFinished(_)) {
                seen += 1;
            }
            out.push(ev);
        }
        out
    };
    tokio::time::timeout(timeout, drain).await.unwrap_or_else(|_| {
        panic!("drain_events: timed out after {timeout:?} waiting for {finished} AgentFinished")
    })
}

/// Answers the first HTTP request on a local port with `status` (e.g. `"429 Too Many Requests"`)
/// and the JSON `body`, then closes. Returns the server's base URL and a handle that yields the raw
/// request (head and body) once the response is written.
pub async fn serve_once(status: &str, body: &str) -> (String, tokio::task::JoinHandle<String>) {
    use tokio::io::AsyncReadExt;
    use tokio::io::AsyncWriteExt;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let url = format!("http://{}", listener.local_addr().expect("local addr"));
    let response = format!(
        "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\
         connection: close\r\n\r\n{body}",
        body.len()
    );
    let server = tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.expect("accept");
        let mut read = Vec::new();
        let mut buf = vec![0u8; 16 * 1024];
        // Consume the whole request so the client is not reset mid-write.
        while !http_request_complete(&read) {
            let n = sock.read(&mut buf).await.expect("read");
            if n == 0 {
                break;
            }
            read.extend_from_slice(&buf[..n]);
        }
        sock.write_all(response.as_bytes()).await.expect("write");
        sock.shutdown().await.expect("shutdown");
        String::from_utf8_lossy(&read).into_owned()
    });
    (url, server)
}

fn http_request_complete(read: &[u8]) -> bool {
    let text = String::from_utf8_lossy(read);
    let Some(header_end) = text.find("\r\n\r\n") else { return false };
    let content_length = text[..header_end]
        .lines()
        .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:")?.trim().parse().ok())
        .unwrap_or(0usize);
    read.len() >= header_end + 4 + content_length
}

#[cfg(test)]
mod tests {
    use super::*;

    fn uses(ids: &[&str]) -> Arc<Message> {
        let content = ids
            .iter()
            .map(|id| {
                Box::new(ToolUse {
                    id: (*id).into(),
                    name: "t".into(),
                    input: serde_json::json!({}),
                }) as _
            })
            .collect();
        Arc::new(Message { role: harness_core::Role::Assistant, content })
    }

    fn results(ids: &[&str]) -> Arc<Message> {
        let results = ids
            .iter()
            .map(|id| ToolResult { id: (*id).into(), content: Vec::new(), is_error: false })
            .collect();
        Arc::new(Message::tool_results(results))
    }

    #[test]
    fn tool_pairing() {
        let user = Arc::new(Message::user("go"));
        let done = Arc::new(Message::assistant("done"));
        let ok = [user.clone(), uses(&["a", "b"]), results(&["b", "a"]), done.clone()];
        assert!(check_tool_pairing(&ok).is_ok());

        for bad in [
            vec![user.clone(), uses(&["a", "b"]), results(&["a"])],
            vec![user.clone(), uses(&["a"]), done.clone()],
            vec![user.clone(), uses(&["a"]), uses(&["b"]), results(&["a", "b"])],
            vec![user.clone(), results(&["a"])],
            vec![user.clone(), uses(&["a"]), results(&["a", "a"])],
            vec![user, uses(&["a", "a"]), results(&["a"])],
        ] {
            assert!(check_tool_pairing(&bad).is_err(), "{:?}", check_tool_pairing(&bad));
        }
    }
}
