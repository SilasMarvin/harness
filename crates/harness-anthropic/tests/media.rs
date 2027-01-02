//! Images and documents from every source, in user messages and in tool results, from an agent to
//! the bytes of its HTTP requests.

use std::num::NonZeroUsize;
use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use harness_anthropic::Anthropic;
use harness_core::Agent;
use harness_core::AgentId;
use harness_core::Block;
use harness_core::Cx;
use harness_core::Document;
use harness_core::Empty;
use harness_core::Error;
use harness_core::Harness;
use harness_core::Image;
use harness_core::Message;
use harness_core::Part;
use harness_core::ProviderErrorKind;
use harness_core::Result;
use harness_core::Role;
use harness_core::Source;
use harness_core::Tool;
use harness_core::ToolError;
use harness_core::ToolValue;
use harness_journal_jsonl::JsonlJournal;
use harness_middleware::ResolveMedia;
use harness_policies::Chat;
use harness_policies::OnMaxTokens;
use harness_policies::OnRefused;
use harness_policies::Turns;
use serde_json::Value;
use serde_json::json;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;

const PNG: &[u8] = b"\x89PNG\r\n\x1a\nrest";
const PDF: &[u8] = b"%PDF-1.4 rest";

/// An API that calls `read` when it is sent no tool result, and says "done" when it is.
struct Api {
    url: String,
    bodies: Arc<Mutex<Vec<Vec<u8>>>>,
}

impl Api {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let bodies = Arc::new(Mutex::new(Vec::new()));
        let received = bodies.clone();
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
                let answered = String::from_utf8_lossy(&body).contains("tool_result");
                received.lock().unwrap().push(body);
                let (block, stop) = if answered {
                    (json!({"type": "text", "text": "done"}), "end_turn")
                } else {
                    (
                        json!({"type": "tool_use", "id": "t", "name": "read", "input": {}}),
                        "tool_use",
                    )
                };
                let events = [
                    json!({"type": "message_start", "message": {"usage": {"input_tokens": 1}}}),
                    json!({"type": "content_block_start", "index": 0, "content_block": block}),
                    json!({"type": "content_block_stop", "index": 0}),
                    json!({"type": "message_delta", "delta": {"stop_reason": stop}}),
                    json!({"type": "message_stop"}),
                ];
                let events: String = events.iter().map(|e| format!("data: {e}\n\n")).collect();
                let head =
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close";
                let reply = format!("{head}\r\ncontent-length: {}\r\n\r\n{events}", events.len());
                socket.write_all(reply.as_bytes()).await.unwrap();
            }
        });
        Self { url, bodies }
    }

    /// The messages of each request so far, as they were sent.
    fn requests(&self) -> Vec<Vec<String>> {
        let bodies = self.bodies.lock().unwrap();
        let messages = |body: &Vec<u8>| -> Vec<String> {
            let body: Value = serde_json::from_slice(body).unwrap();
            body["messages"].as_array().unwrap().iter().map(Value::to_string).collect()
        };
        bodies.iter().map(messages).collect()
    }

    fn agent(&self, tool: Read) -> Agent {
        let provider = Anthropic::builder().api_key("key").model("m").max_tokens(9);
        let provider = provider.base_url(&self.url).build().unwrap();
        let chat = Chat::new(Turns {
            on_max_tokens: OnMaxTokens::Fail,
            max_turns: None,
            on_refused: OnRefused::Fail,
            max_tool_concurrency: NonZeroUsize::MIN,
        });
        Agent::new(Arc::new(provider), Arc::new(chat)).tool(Arc::new(tool))
    }
}

/// Returns `media`, or fails with it.
#[derive(Clone)]
struct Read {
    media: [Block; 2],
    fails: bool,
}

impl Tool for Read {
    type Input = Empty;
    type Output = ToolValue;
    fn name(&self) -> &str {
        "read"
    }
    fn description(&self) -> &str {
        "Read the files."
    }
    async fn call(&self, _: Empty, _: Cx) -> Result<ToolValue, ToolError> {
        let parts = ToolValue::Parts(self.media.clone().map(Part::Block).into());
        if self.fails { Err(ToolError::failed(parts)) } else { Ok(parts) }
    }
}

fn media(image: Source, document: Source) -> [Block; 2] {
    [Image::new(image).into(), Document::new(document).with_title("lease.pdf").into()]
}

/// Finds `image` and `document`, and nothing else.
fn uploads() -> ResolveMedia {
    ResolveMedia::new(|reference| async move {
        match reference.as_str() {
            "image" => Ok(Source::inline("image/png", PNG)),
            "document" => Ok(Source::inline("application/pdf", PDF)),
            _ => Err(Error::Failed(format!("no upload is called {reference}"))),
        }
    })
}

async fn harness(path: &Path) -> Harness {
    Harness::builder(Arc::new(JsonlJournal::open(path).await.unwrap())).build()
}

async fn run(
    harness: &Harness,
    agent: Agent,
    media: [Block; 2],
) -> (AgentId, Result<Arc<Message>>) {
    let input = Arc::new(Message::new(Role::User, media.into()));
    let handle = harness.spawn(agent).seed([input].into()).execute().await.unwrap();
    let result = tokio::time::timeout(Duration::from_secs(30), handle.join()).await.unwrap();
    (handle.id(), result)
}

#[tokio::test]
async fn every_source_is_sent_from_both_places_and_the_same_after_a_resume() {
    let inline = |media_type, bytes| match Source::inline(media_type, bytes) {
        Source::Inline { media_type, data } => {
            json!({"type": "base64", "media_type": media_type, "data": data})
        }
        _ => unreachable!(),
    };
    let (image, document) = (inline("image/png", PNG), inline("application/pdf", PDF));
    let url = |url| json!({"type": "url", "url": url});
    let file = |id| json!({"type": "file", "file_id": id});
    let anthropic = |id: &str| Source::file(Anthropic::API, id);
    let cases = [
        (
            media(Source::inline("image/png", PNG), Source::inline("application/pdf", PDF)),
            [image.clone(), document.clone()],
        ),
        (
            media(Source::url("https://a.b/c.png"), Source::url("https://a.b/c.pdf")),
            [url("https://a.b/c.png"), url("https://a.b/c.pdf")],
        ),
        (media(anthropic("f1"), anthropic("f2")), [file("f1"), file("f2")]),
        (
            media(Source::url("https://a.b/c.png"), Source::inline("text/plain", "é".as_bytes())),
            [
                url("https://a.b/c.png"),
                json!({"type": "text", "media_type": "text/plain", "data": "é"}),
            ],
        ),
        (media(Source::reference("image"), Source::reference("document")), [image, document]),
    ];
    for (media, [image, document]) in cases {
        let sent = json!([
            {"type": "image", "source": image},
            {"type": "document", "title": "lease.pdf", "source": document},
        ]);
        let api = Api::start().await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal.jsonl");
        let read = Read { media: media.clone(), fails: false };
        let agent = || api.agent(read.clone()).layer_model(Arc::new(uploads()));

        let before = harness(&path).await;
        let (id, result) = run(&before, agent(), media.clone()).await;
        assert_eq!(result.unwrap().text(), "done");
        before.shutdown().await;
        drop(before);
        let journal = std::fs::read_to_string(&path).unwrap();
        for block in &media {
            let kept = serde_json::to_string(block).unwrap();
            assert_eq!(journal.matches(&kept).count(), 2, "{kept} in {journal}");
        }

        let after = harness(&path).await;
        let handle = after.resume(id, agent()).prompt("again").execute().await.unwrap();
        assert_eq!(handle.join().await.unwrap().text(), "done");
        after.shutdown().await;

        let requests = api.requests();
        let [first, second, third] = requests.as_slice() else { panic!("{requests:?}") };
        let message = |json: &str| serde_json::from_str::<Value>(json).unwrap();
        assert_eq!(message(&first[0])["content"], sent);
        assert_eq!(message(&second[2])["content"][0]["content"], sent);
        assert_eq!(second[..1], first[..]);
        assert_eq!(third[..3], second[..], "the same bytes after a resume");
    }
}

#[tokio::test]
async fn a_reference_that_is_not_resolved_fails_the_call_before_it_is_sent() {
    let api = Api::start().await;
    let dir = tempfile::tempdir().unwrap();
    let harness = harness(&dir.path().join("journal.jsonl")).await;
    let read = |media| Read { media, fails: false };
    let known = || media(Source::reference("image"), Source::reference("document"));
    let gone = || media(Source::reference("image"), Source::reference("gone"));

    let (_, unresolved) = run(&harness, api.agent(read(known())), known()).await;
    let error = unresolved.unwrap_err();
    assert!(
        matches!(&error, Error::Provider(e) if e.kind == ProviderErrorKind::Unsupported),
        "{error}"
    );
    assert!(error.to_string().contains("ResolveMedia"), "{error}");
    let agent = || api.agent(read(gone())).layer_model(Arc::new(uploads()));
    let (_, failed) = run(&harness, agent(), known()).await;
    assert!(failed.unwrap_err().to_string().contains("no upload is called gone"));
    assert_eq!(api.requests().len(), 1, "only the request before the tool returned `gone`");
    let (_, failed) = run(&harness, agent(), gone()).await;
    assert!(failed.is_err());
    assert_eq!(api.requests().len(), 1);
    harness.shutdown().await;
}

#[tokio::test]
async fn a_failed_tool_result_cannot_hold_them() {
    let api = Api::start().await;
    let dir = tempfile::tempdir().unwrap();
    let harness = harness(&dir.path().join("journal.jsonl")).await;
    let media = media(Source::url("https://a.b/c.png"), Source::url("https://a.b/c.pdf"));
    let read = Read { media: media.clone(), fails: true };
    let (_, result) = run(&harness, api.agent(read), media).await;
    assert!(result.unwrap_err().to_string().contains("in a failed tool result"));
    harness.shutdown().await;
}
