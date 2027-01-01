use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use harness_core::Block;
use harness_core::Event;
use harness_core::Events;
use harness_core::Message;
use harness_core::Record;
use harness_core::Role;
use harness_core::ToolResult;
use harness_core::ToolUse;

/// Checks `messages` against the history rules for tool calls, and that no call is left open.
/// Returns a description of the first violation. The rules:
///
/// - A tool use is in an assistant message, and its id differs from the others in that message. The
///   call it opens stays open until a result answers it, after which its id may be used again.
/// - A tool result is in a tool message and answers an open call. A tool message has at least one.
/// - While a call is open, only tool messages follow.
pub fn check_tool_pairing(messages: &[Arc<Message>]) -> Result<(), String> {
    let mut open: BTreeSet<&str> = BTreeSet::new();
    for (i, message) in messages.iter().enumerate() {
        let role = message.role;
        if role != Role::Tool && !open.is_empty() {
            return Err(format!("message {i}, a {role:?} message, follows open calls {open:?}"));
        }
        let mut results = 0;
        for block in &message.content {
            match block {
                Block::ToolUse(ToolUse { id, .. }) => {
                    if role != Role::Assistant {
                        return Err(format!(
                            "message {i}, a {role:?} message, has tool use {id:?}"
                        ));
                    }
                    if !open.insert(id) {
                        return Err(format!("message {i} repeats tool use id {id:?}"));
                    }
                }
                Block::ToolResult(ToolResult { id, .. }) => {
                    if role != Role::Tool {
                        return Err(format!("message {i}, a {role:?} message, has result {id:?}"));
                    }
                    if !open.remove(id.as_str()) {
                        return Err(format!("message {i} has result {id:?}, which is not open"));
                    }
                    results += 1;
                }
                Block::Text(_)
                | Block::Image(_)
                | Block::Document(_)
                | Block::Json(_)
                | Block::Thinking(_)
                | Block::RedactedThinking(_)
                | Block::Custom(_) => {}
            }
        }
        if role == Role::Tool && results == 0 {
            return Err(format!("message {i}, a tool message, has no result"));
        }
    }
    if open.is_empty() { Ok(()) } else { Err(format!("calls {open:?} are left open")) }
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
    use harness_core::ToolResult;

    use super::*;

    fn uses(ids: &[&str]) -> Arc<Message> {
        let content = ids
            .iter()
            .map(|id| {
                Block::ToolUse(ToolUse {
                    id: (*id).into(),
                    name: "t".into(),
                    input: serde_json::json!({}),
                }) as _
            })
            .collect();
        Arc::new(Message::new(Role::Assistant, content))
    }

    fn results(ids: &[&str]) -> Arc<Message> {
        let results = ids
            .iter()
            .map(|id| ToolResult {
                id: (*id).into(),
                content: Vec::new(),
                is_error: false,
                error_kind: None,
            })
            .collect();
        Arc::new(Message::tool_results(results))
    }

    fn with_role(role: Role, message: &Message) -> Arc<Message> {
        Arc::new(Message::new(role, message.content.clone()))
    }

    #[test]
    fn legal_histories_pass() {
        let user = Arc::new(Message::user("go"));
        let done = Arc::new(Message::assistant("done"));
        for legal in [
            vec![],
            vec![user.clone(), done.clone(), done.clone(), user.clone(), user.clone()],
            vec![user.clone(), uses(&["a", "b"]), results(&["b", "a"]), done.clone()],
            vec![uses(&["a", "b"]), results(&["b"]), results(&["a"]), user.clone()],
            // An answered id is free again.
            vec![uses(&["a"]), results(&["a"]), uses(&["a"]), results(&["a"])],
        ] {
            assert_eq!(check_tool_pairing(&legal), Ok(()), "{legal:?}");
        }
    }

    #[test]
    fn each_broken_rule_is_named() {
        let user = Arc::new(Message::user("go"));
        let done = Arc::new(Message::assistant("done"));
        let empty = Arc::new(Message::new(Role::Tool, Vec::new()));
        for (illegal, error) in [
            (vec![uses(&["a", "b"]), results(&["a"])], "left open"),
            (vec![uses(&["a"]), done.clone(), results(&["a"])], "follows open calls"),
            (vec![uses(&["a"]), user.clone(), results(&["a"])], "follows open calls"),
            (vec![uses(&["a", "b"]), results(&["a"]), user.clone()], "follows open calls"),
            (vec![uses(&["a"]), uses(&["b"]), results(&["a", "b"])], "follows open calls"),
            (vec![uses(&["a", "a"]), results(&["a"])], "repeats"),
            (vec![with_role(Role::User, &uses(&["a"])), results(&["a"])], "has tool use"),
            (vec![with_role(Role::Tool, &uses(&["a"]))], "has tool use"),
            (vec![user, results(&["a"])], "not open"),
            (vec![uses(&["a"]), results(&["a", "a"])], "not open"),
            (vec![with_role(Role::User, &results(&["a"]))], "has result"),
            (vec![with_role(Role::Assistant, &results(&["a"]))], "has result"),
            (vec![uses(&["a"]), empty.clone(), results(&["a"])], "has no result"),
            (vec![empty], "has no result"),
        ] {
            let found = check_tool_pairing(&illegal).expect_err(error);
            assert!(found.contains(error), "expected {error:?}, got {found:?}");
        }
    }
}
