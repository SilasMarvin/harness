//! The middleware over the real providers, whose APIs check more than a scripted provider does.

use std::hash::DefaultHasher;
use std::hash::Hash;
use std::hash::Hasher;
use std::num::NonZeroU32;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;

use harness_anthropic::Anthropic;
use harness_core::Agent;
use harness_core::Harness;
use harness_core::ModelParams;
use harness_core::NoopJournal;
use harness_core::Provider;
use harness_core::text_content;
use harness_middleware::SUMMARY_INSTRUCTIONS;
use harness_middleware::Summarize;
use harness_middleware::SummarizeOptions;
use harness_middleware::TurnLimit;
use harness_openai::OpenAI;
use harness_policies::Chat;
use harness_policies::OnMaxTokens;
use harness_policies::Service;
use harness_policies::Turns;
use harness_testing::EchoTool;
use harness_testing::ScriptedProvider;
use harness_testing::Step;
use serde_json::Value;
use serde_json::json;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;

/// Serve every request on a local port with the status and body `reply` gives for its JSON body;
/// the server's URL.
async fn serve(reply: impl Fn(&Value) -> (&'static str, String) + Send + 'static) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut read = Vec::new();
            let body = loop {
                assert_ne!(socket.read_buf(&mut read).await.unwrap(), 0, "a whole request");
                let text = String::from_utf8_lossy(&read);
                let Some((head, body)) = text.split_once("\r\n\r\n") else { continue };
                let head = head.to_ascii_lowercase();
                let length = head.lines().find_map(|line| line.strip_prefix("content-length: "));
                if body.len() == length.unwrap().parse::<usize>().unwrap() {
                    break serde_json::from_str(body).unwrap();
                }
            };
            let (status, reply) = reply(&body);
            let kind = if status == "200 OK" { "text/event-stream" } else { "application/json" };
            let head = format!(
                "HTTP/1.1 {status}\r\ncontent-type: {kind}\r\ncontent-length: {}\r\n\
                 connection: close\r\n\r\n",
                reply.len()
            );
            socket.write_all(format!("{head}{reply}").as_bytes()).await.unwrap();
        }
    });
    url
}

/// The signature of a thinking block that follows `blocks` in the message after `messages`: a
/// fingerprint of its prefix, which is `system`, `tools` and every earlier block but thinking.
fn signature(request: &Value, messages: &[Value], blocks: &[Value]) -> String {
    let content = |blocks: &[Value]| -> Vec<Value> {
        let thinking = |b: &Value| b["type"] == "thinking" || b["type"] == "redacted_thinking";
        blocks.iter().filter(|b| !thinking(b)).cloned().collect()
    };
    let mut prefix = vec![request["system"].clone(), request["tools"].clone()];
    for message in messages {
        prefix.push(json!([message["role"], content(message["content"].as_array().unwrap())]));
    }
    prefix.push(json!(["assistant", content(blocks)]));
    let mut hasher = DefaultHasher::new();
    json!(prefix).to_string().hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

/// A Claude model with preserved thinking, as
/// <https://platform.claude.com/docs/en/build-with-claude/preserved-thinking/prefix-checks>
/// describes it: a request with a thinking block whose prefix is not the one it was written after
/// fails. It thinks before each reply, and calls `echo` once if it is offered.
fn claude(request: &Value) -> (&'static str, String) {
    let messages = request["messages"].as_array().unwrap();
    for (i, message) in messages.iter().enumerate() {
        let blocks = message["content"].as_array().unwrap();
        for (j, block) in blocks.iter().enumerate().filter(|(_, b)| b["type"] == "thinking") {
            if block["signature"] != signature(request, &messages[..i], &blocks[..j]) {
                let message = format!(
                    "messages.{i}.content.{j}: Invalid `signature` in `thinking` block. The block is \
                     bound to a different conversation."
                );
                let error = json!({"type": "invalid_request_error", "message": message});
                let body = json!({"type": "error", "error": error});
                return ("400 Bad Request", body.to_string());
            }
        }
    }
    let calls = messages.iter().filter(|m| m["role"] == "assistant").count();
    let (block, delta, stop) = if request.get("tools").is_some() && calls < 2 {
        let id = format!("toolu_{calls}");
        (
            json!({"type": "tool_use", "id": id, "name": "echo", "input": {}}),
            json!({"type": "input_json_delta", "partial_json": "{\"text\": \"hi\"}"}),
            "tool_use",
        )
    } else {
        (
            json!({"type": "text", "text": ""}),
            json!({"type": "text_delta", "text": "Noted."}),
            "end_turn",
        )
    };
    let signature = signature(request, messages, &[]);
    let usage = json!({"input_tokens": request.to_string().len() / 4, "output_tokens": 1});
    let message = json!({"id": "msg", "type": "message", "role": "assistant", "content": [],
        "model": "claude", "stop_reason": null, "stop_sequence": null, "usage": usage});
    let events = [
        json!({"type": "message_start", "message": message}),
        json!({"type": "content_block_start", "index": 0,
            "content_block": {"type": "thinking", "thinking": "", "signature": ""}}),
        json!({"type": "content_block_delta", "index": 0,
            "delta": {"type": "thinking_delta", "thinking": "Hm."}}),
        json!({"type": "content_block_delta", "index": 0,
            "delta": {"type": "signature_delta", "signature": signature}}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "content_block_start", "index": 1, "content_block": block}),
        json!({"type": "content_block_delta", "index": 1, "delta": delta}),
        json!({"type": "content_block_stop", "index": 1}),
        json!({"type": "message_delta", "delta": {"stop_reason": stop, "stop_sequence": null},
            "usage": {"output_tokens": 9}}),
        json!({"type": "message_stop"}),
    ];
    let event =
        |event: &Value| format!("event: {}\ndata: {event}\n\n", event["type"].as_str().unwrap());
    ("200 OK", events.iter().map(event).collect())
}

async fn anthropic() -> Arc<dyn Provider> {
    let url = serve(claude).await;
    let builder = Anthropic::builder().api_key("key").base_url(url).model("claude");
    Arc::new(builder.max_tokens(1_000).build().unwrap())
}

fn chat() -> Chat {
    Chat::new(Turns {
        on_max_tokens: OnMaxTokens::Fail,
        max_turns: NonZeroU32::new(8),
        max_tool_concurrency: NonZeroUsize::MIN,
    })
}

fn summarize(provider: Arc<dyn Provider>) -> Summarize {
    Summarize::new(SummarizeOptions {
        provider,
        trigger_tokens: 2_000,
        keep_recent_tokens: 1_000,
        params: ModelParams::new(),
        max_input_bytes: None,
        max_summary_bytes: 4_096,
        timeout: Duration::from_secs(5),
        instructions: SUMMARY_INSTRUCTIONS.into(),
    })
}

/// What `agent`, a service, answers each of four messages of about 750 tokens.
async fn converse(agent: Agent) -> Vec<Result<String, String>> {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let service = harness.spawn(agent).execute().await.unwrap();
    let mut answers = Vec::new();
    for _ in 0..4 {
        let said = text_content("word ".repeat(600));
        let answer = harness.endpoint().request(service.id(), said, Duration::from_secs(10)).await;
        answers.push(answer.map(|a| a.text()).map_err(|e| e.to_string()));
    }
    harness.shutdown().await;
    answers
}

/// The reasoning in the messages a summary leaves in place was written after the messages it
/// replaced, and the API takes it only after those.
#[tokio::test]
async fn a_summarized_conversation_goes_on_with_a_model_that_checks_its_thinking() {
    let service = async || Agent::new(anthropic().await, Arc::new(Service::new(Arc::new(chat()))));
    let noted: Vec<Result<String, String>> = vec![Ok("Noted.".into()); 4];
    assert_eq!(converse(service().await).await, noted, "without a summary");

    let summarizer = Arc::new(ScriptedProvider::new((0..4).map(|_| Step::text("So far, words."))));
    let agent = service().await.layer_context(Arc::new(summarize(summarizer.clone())));
    let answers = converse(agent).await;
    assert!(summarizer.calls() > 0, "the conversation is long enough to summarize");
    assert_eq!(answers, noted, "with a summary");
}

/// The note is in one request only, so it changes what the reasoning so far was written after.
#[tokio::test]
async fn a_warned_agent_goes_on_with_a_model_that_checks_its_thinking() {
    let warns = TurnLimit::new(3).warn_within(2, |left| format!("{left} left"));
    for (limit, which) in [(TurnLimit::new(3), "unwarned"), (warns, "warned")] {
        let agent = Agent::new(anthropic().await, Arc::new(chat()))
            .instructions("Be brief.")
            .tool(Arc::new(EchoTool))
            .layer_model(Arc::new(limit));
        let harness = Harness::builder(Arc::new(NoopJournal)).build();
        let handle = harness.spawn(agent).prompt("Say hi twice.").execute().await.unwrap();
        let answer = handle.join().await.map(|a| a.text()).map_err(|e| e.to_string());
        harness.shutdown().await;
        assert_eq!(answer, Ok("Noted.".into()), "{which}");
    }
}

/// The Chat Completions API: a `tool_choice` needs `tools`.
fn gpt(request: &Value) -> (&'static str, String) {
    if request.get("tool_choice").is_some() && request.get("tools").is_none() {
        let error = json!({
            "message": "Invalid value for 'tool_choice': 'tool_choice' is only allowed when \
                        'tools' are specified.",
            "type": "invalid_request_error", "param": "tool_choice", "code": null,
        });
        return ("400 Bad Request", json!({"error": error}).to_string());
    }
    let chunk = |delta: Value, finish: Value| {
        let choice = json!({"index": 0, "delta": delta, "finish_reason": finish});
        json!({"id": "c", "object": "chat.completion.chunk", "created": 0, "model": "gpt",
            "choices": [choice]})
    };
    let text = chunk(json!({"role": "assistant", "content": "Noted."}), Value::Null);
    let done = chunk(json!({}), json!("stop"));
    let usage = json!({"id": "c", "object": "chat.completion.chunk", "created": 0, "model": "gpt",
        "choices": [], "usage": {"prompt_tokens": request.to_string().len() / 4,
        "completion_tokens": 2, "total_tokens": request.to_string().len() / 4 + 2}});
    ("200 OK", format!("data: {text}\n\ndata: {done}\n\ndata: {usage}\n\ndata: [DONE]\n\n"))
}

#[tokio::test]
async fn a_conversation_on_the_openai_api_is_summarized() {
    let url = serve(gpt).await;
    let openai = OpenAI::builder().api_key("key").base_url(url).model("gpt").build().unwrap();
    let openai: Arc<dyn Provider> = Arc::new(openai);
    let agent = Agent::new(openai.clone(), Arc::new(Service::new(Arc::new(chat()))))
        .layer_context(Arc::new(summarize(openai)));
    let answers = converse(agent).await;
    assert_eq!(answers, vec![Ok::<_, String>("Noted.".to_string()); 4]);
}
