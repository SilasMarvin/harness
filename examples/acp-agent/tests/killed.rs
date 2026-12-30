//! The program as an editor runs it, over stdin and stdout, with a local server as its model.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use serde_json::Value;
use serde_json::json;
use tokio::io::AsyncBufReadExt;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::io::BufReader;
use tokio::net::TcpListener;
use tokio::process::Command;

/// Serves a model that calls `bash`, then says it is done. Returns the server's URL.
async fn model() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        loop {
            // One whose process is killed fails or ends early.
            let (connection, _) = listener.accept().await.unwrap();
            tokio::spawn(answer(BufReader::new(connection)));
        }
    });
    url
}

async fn answer(mut connection: BufReader<tokio::net::TcpStream>) -> std::io::Result<()> {
    let (mut line, mut length) = (String::new(), 0);
    while line != "\r\n" {
        line.clear();
        if connection.read_line(&mut line).await? == 0 {
            return Ok(());
        }
        if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            length = value.trim().parse().unwrap();
        }
    }
    let mut request = vec![0; length];
    connection.read_exact(&mut request).await?;
    let request: Value = serde_json::from_slice(&request).unwrap();
    let (block, delta, stop) = match request["messages"].to_string().contains("tool_result") {
        false => (
            json!({"type": "tool_use", "id": "t1", "name": "bash", "input": {}}),
            json!({"type": "input_json_delta", "partial_json": r#"{"command": "echo hi"}"#}),
            "tool_use",
        ),
        true => (
            json!({"type": "text", "text": ""}),
            json!({"type": "text_delta", "text": "Done."}),
            "end_turn",
        ),
    };
    let usage = json!({"input_tokens": 1, "output_tokens": 1});
    let events = [
        json!({"type": "message_start", "message": {"usage": usage}}),
        json!({"type": "content_block_start", "index": 0, "content_block": block}),
        json!({"type": "content_block_delta", "index": 0, "delta": delta}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "message_delta", "delta": {"stop_reason": stop}, "usage": usage}),
        json!({"type": "message_stop"}),
    ];
    let mut reply =
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n"
            .to_string();
    for event in events {
        reply += &format!("event: {}\ndata: {event}\n\n", event["type"].as_str().unwrap());
    }
    connection.write_all(reply.as_bytes()).await
}

/// Runs the program on the journal in `dir` until the model is done, or kills it once it has
/// written `lines` lines. The client loads `session`, or opens a new one, prompts it unless it
/// shows a prompt, and allows every call. Returns what the client was shown.
async fn run(dir: &Path, url: &str, session: &mut Value, lines: usize) -> Vec<String> {
    let mut program = Command::new(env!("CARGO_BIN_EXE_acp-agent"))
        .arg(dir.join("journal.db"))
        .env_remove("ANTHROPIC_AUTH_TOKEN")
        .envs([("ANTHROPIC_API_KEY", "key"), ("ANTHROPIC_BASE_URL", url), ("HARNESS_MODEL", "m")])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut stdin = program.stdin.take().unwrap();
    let mut send = async |mut message: Value| {
        message["jsonrpc"] = "2.0".into();
        stdin.write_all(format!("{message}\n").as_bytes()).await.unwrap();
    };
    let mut stdout = BufReader::new(program.stdout.take().unwrap()).lines();
    let (mut shown, mut waiting) = (Vec::new(), true);
    let params = json!({"protocolVersion": 1, "clientCapabilities": {}});
    send(json!({"id": "start", "method": "initialize", "params": params})).await;
    for _ in 0..lines {
        let line = stdout.next_line().await.unwrap().expect("the program goes on");
        let message: Value = serde_json::from_str(&line).unwrap();
        let (id, params) = (&message["id"], &message["params"]);
        if message["method"] == "session/update" {
            shown.extend(show(&params["update"]));
        } else if message["method"] == "session/request_permission" {
            let outcome = json!({"outcome": "selected", "optionId": "allow"});
            send(json!({"id": id, "result": {"outcome": outcome}})).await;
        } else if id == "start" {
            let method = if session.is_null() { "session/new" } else { "session/load" };
            let params = json!({"cwd": dir, "mcpServers": [], "sessionId": session});
            send(json!({"id": "open", "method": method, "params": params})).await;
        } else if id == "open" && shown.is_empty() {
            if session.is_null() {
                *session = message["result"]["sessionId"].clone();
            }
            shown.push("user: go".into());
            let prompt = json!([{"type": "text", "text": "go"}]);
            let params = json!({"sessionId": session, "prompt": prompt});
            send(json!({"id": "prompt", "method": "session/prompt", "params": params})).await;
        } else {
            assert!(message.get("result").is_some(), "{message}");
            waiting = false;
        }
        if !waiting && shown.last().is_some_and(|last| last == "agent: Done.") {
            break;
        }
    }
    program.kill().await.unwrap();
    shown
}

fn show(update: &Value) -> Option<String> {
    let text = &update["content"]["text"];
    let shown = match (update["sessionUpdate"].as_str()?, update["status"].as_str()) {
        ("user_message_chunk", _) => format!("user: {}", text.as_str()?),
        ("agent_message_chunk", _) => format!("agent: {}", text.as_str()?),
        ("tool_call", _) => format!("call {}", update["toolCallId"]),
        ("tool_call_update", Some("completed" | "failed")) => {
            format!("result of {}", update["toolCallId"])
        }
        _ => return None,
    };
    Some(shown)
}

#[tokio::test]
async fn a_session_killed_after_any_message_goes_on_when_loaded_and_shows_everything_once() {
    let conversation = ["user: go", r#"call "t1""#, r#"result of "t1""#, "agent: Done."];
    let url = model().await;
    let url = &*url;
    let sessions = (1..=14).map(|lines| async move {
        let dir = tempfile::tempdir().unwrap();
        let mut session = Value::Null;
        for lines in [lines, lines, usize::MAX, usize::MAX] {
            let shown = run(dir.path(), url, &mut session, lines).await;
            let kept = &conversation[..shown.len().min(conversation.len())];
            assert_eq!(shown, kept, "killed after {lines} lines");
            assert!(lines < usize::MAX || shown.len() == conversation.len(), "{shown:?}");
        }
    });
    // Far longer than a busy machine takes.
    tokio::time::timeout(Duration::from_secs(120), futures::future::join_all(sessions))
        .await
        .expect("the client waits for something that never comes");
}
