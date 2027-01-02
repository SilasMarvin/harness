//! Local stand-ins for the two APIs, which refuse what the real ones refuse of the reasoning they
//! are sent back, and an agent with one tool to talk to them.

use std::num::NonZeroUsize;
use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use harness_core::Agent;
use harness_core::Cx;
use harness_core::Empty;
use harness_core::Harness;
use harness_core::Provider;
use harness_core::Tool;
use harness_core::ToolError;
use harness_core::ToolValue;
use harness_journal_jsonl::JsonlJournal;
use harness_policies::Chat;
use harness_policies::OnMaxTokens;
use harness_policies::OnRefused;
use harness_policies::Turns;
use serde_json::Value;
use serde_json::json;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;

/// The events that answer a request, or the message of the 400 that refuses it.
type Answer = fn(&Value) -> Result<Vec<Value>, String>;

pub struct Api {
    pub url: String,
    requests: Arc<Mutex<Vec<Value>>>,
}

impl Api {
    pub async fn start(answer: Answer) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let received = requests.clone();
        tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                let body = loop {
                    socket.read_buf(&mut request).await.unwrap();
                    let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") else {
                        continue;
                    };
                    let head = String::from_utf8_lossy(&request[..end]).to_lowercase();
                    let length = head.split_once("content-length: ").unwrap().1;
                    let length: usize = length.lines().next().unwrap().parse().unwrap();
                    if request.len() == end + 4 + length {
                        break request.split_off(end + 4);
                    }
                };
                let body: Value = serde_json::from_slice(&body).unwrap();
                let (status, reply) = match answer(&body) {
                    Ok(events) => {
                        ("200 OK", events.iter().map(|e| format!("data: {e}\n\n")).collect())
                    }
                    Err(message) => {
                        let kind = "invalid_request";
                        let error = json!({"type": kind, "code": kind, "message": message});
                        ("400 Bad Request", json!({ "error": error }).to_string())
                    }
                };
                received.lock().unwrap().push(body);
                let head = format!("HTTP/1.1 {status}\r\nconnection: close");
                let reply = format!("{head}\r\ncontent-length: {}\r\n\r\n{reply}", reply.len());
                socket.write_all(reply.as_bytes()).await.unwrap();
            }
        });
        Self { url, requests }
    }

    /// The body of each request so far.
    pub fn requests(&self) -> Vec<Value> {
        self.requests.lock().unwrap().clone()
    }
}

/// Whether the model calls the tool, given the text that was said to it last: it does when asked to
/// look, and again after the tool's first answer of two.
fn calls(said: &str) -> bool {
    said.starts_with("look") || said.parse().is_ok_and(|n: usize| n % 2 == 1)
}

/// Claude with preserved thinking. The signature of its reasoning covers all that came before.
pub fn anthropic(body: &Value) -> Result<Vec<Value>, String> {
    let messages = body["messages"].as_array().unwrap();
    let signature = |before: &[Value], own: &[Value]| {
        let covered = json!([body["system"], body["tools"], before, own]).to_string();
        // FNV-1a
        let hash = covered.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
        });
        format!("claude-{hash:016x}")
    };
    for (m, message) in messages.iter().enumerate() {
        let content = message["content"].as_array().unwrap();
        for (b, block) in content.iter().enumerate() {
            let sent = match block["type"].as_str().unwrap() {
                "thinking" => block["signature"].as_str().unwrap_or_default(),
                "redacted_thinking" => block["data"].as_str().unwrap(),
                _ => continue,
            };
            if !sent.starts_with("claude-") {
                return Err("Invalid `signature` in `thinking` block".into());
            }
            if sent != signature(&messages[..m], &content[..b]) {
                return Err("The block is bound to a different conversation.".into());
            }
        }
    }
    let last = &messages.last().unwrap()["content"][0];
    let said = last["text"].as_str().or(last["content"][0]["text"].as_str()).unwrap();
    let signed = signature(messages, &[]);
    let thinking = json!({"type": "thinking", "thinking": "", "signature": signed});
    let redacted = json!({"type": "redacted_thinking", "data": signature(messages, std::slice::from_ref(&thinking))});
    let (block, stop) = if calls(said) {
        let id = format!("toolu_{}", messages.len());
        (json!({"type": "tool_use", "id": id, "name": "look", "input": {}}), "tool_use")
    } else {
        (json!({"type": "text", "text": "claude answers"}), "end_turn")
    };
    let mut events = vec![json!({"type": "message_start", "message": {}})];
    for (index, block) in [thinking, redacted, block].into_iter().enumerate() {
        events.push(json!({"type": "content_block_start", "index": index, "content_block": block}));
        events.push(json!({"type": "content_block_stop", "index": index}));
    }
    events.push(json!({"type": "message_delta", "delta": {"stop_reason": stop}}));
    events.push(json!({"type": "message_stop"}));
    Ok(events)
}

/// Gemini. A call it made since the user last spoke needs the thought before it, whatever came
/// before that.
pub fn gemini(body: &Value) -> Result<Vec<Value>, String> {
    let steps = body["input"].as_array().unwrap();
    let is = |step: Option<&Value>, kind: &str| step.is_some_and(|step| step["type"] == kind);
    let turn = steps.iter().rposition(|step| step["type"] == "user_input").unwrap();
    let mut thought = false;
    for (at, step) in steps.iter().enumerate() {
        match step["type"].as_str().unwrap() {
            "thought" => {
                if !step["signature"].as_str().is_some_and(|s| s.starts_with("gemini-")) {
                    return Err("Corrupted thought signature.".into());
                }
                thought = true;
            }
            "function_call" if at > turn && !thought => {
                return Err("Function call is missing a thought_signature".into());
            }
            "function_result" => {
                let call = steps[..at].iter().rfind(|call| call["id"] == step["call_id"]);
                if call.is_none_or(|call| call["name"] != step["name"]) {
                    return Err("function_result without the name of its call".into());
                }
                thought = false;
            }
            "system_input" => {
                let after_result = at > 0 && is(steps.get(at - 1), "function_result");
                if after_result || !is(steps.get(at + 1), "user_input") {
                    return Err("system_input must come directly before a user_input step".into());
                }
            }
            _ => {}
        }
    }
    // The provider says it where the model takes over.
    let asks = |step: &&Value| step["content"][0]["text"] != "Continue from here.";
    let last = steps.iter().rfind(asks).unwrap();
    let said = last["content"][0]["text"].as_str().or(last["result"][0]["text"].as_str()).unwrap();
    let signature = format!("gemini-{}", steps.len());
    let (step, status) = if calls(said) {
        let id = format!("call_{}", steps.len());
        (
            json!({"type": "function_call", "id": id, "name": "look", "arguments": {}}),
            "requires_action",
        )
    } else {
        let content = json!([{"type": "text", "text": "gemini answers"}]);
        (json!({"type": "model_output", "content": content}), "completed")
    };
    Ok(vec![
        json!({"event_type": "interaction.created", "interaction": {"status": "in_progress"}}),
        json!({"event_type": "step.start", "index": 0, "step": {"type": "thought"}}),
        json!({"event_type": "step.delta", "index": 0,
               "delta": {"type": "thought_signature", "signature": signature}}),
        json!({"event_type": "step.stop", "index": 0}),
        json!({"event_type": "step.start", "index": 1, "step": step}),
        json!({"event_type": "step.stop", "index": 1}),
        json!({"event_type": "interaction.completed", "interaction": {"status": status}}),
    ])
}

/// Says how often it was called.
pub struct Look(AtomicUsize);

impl Tool for Look {
    type Input = Empty;
    type Output = ToolValue;
    fn name(&self) -> &str {
        "look"
    }
    fn description(&self) -> &str {
        "Look again."
    }
    async fn call(&self, _: Empty, _: Cx) -> Result<ToolValue, ToolError> {
        Ok(ToolValue::text((self.0.fetch_add(1, Ordering::SeqCst) + 1).to_string()))
    }
}

pub fn agent(provider: impl Provider + 'static) -> Agent {
    let chat = Chat::new(Turns {
        on_max_tokens: OnMaxTokens::Fail,
        max_turns: None,
        on_refused: OnRefused::Fail,
        max_tool_concurrency: NonZeroUsize::MIN,
    });
    Agent::new(Arc::new(provider), Arc::new(chat)).tool(Arc::new(Look(AtomicUsize::new(0))))
}

pub async fn harness(journal: &Path) -> Harness {
    Harness::builder(Arc::new(JsonlJournal::open(journal).await.unwrap())).build()
}
