//! What the provider relies on, checked against the API itself. These tests cost money and need
//! `GEMINI_API_KEY`, so they run only when asked for:
//!
//! ```sh
//! cargo test -p harness-gemini --test live -- --ignored
//! ```
//!
//! `HARNESS_MODEL` names the model, `gemini-helium` if it is unset.

use std::sync::Arc;

use futures::StreamExt;
use harness_core::Block;
use harness_core::Content;
use harness_core::Document;
use harness_core::Effort;
use harness_core::Image;
use harness_core::Message;
use harness_core::ModelParams;
use harness_core::ModelRequest;
use harness_core::Provider;
use harness_core::ProviderError;
use harness_core::ProviderErrorKind;
use harness_core::ProviderEvent;
use harness_core::Role;
use harness_core::Source;
use harness_core::StopReason;
use harness_core::Thinking;
use harness_core::ToolChoice;
use harness_core::ToolResult;
use harness_core::ToolSpec;
use harness_core::ToolUse;
use harness_core::Usage;
use harness_gemini::Gemini;
use harness_gemini::GeminiBuilder;
use serde_json::json;

/// A red square of 8 by 8 pixels.
const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAgAAAAICAIAAABLbSncAAAAEklEQVR4nGP4z8CAFWEXHbQSACj/P8Fu7N9hAAAAAElFTkSuQmCC";

/// A page that says "The code is 7319".
fn pdf() -> Vec<u8> {
    let text = "BT /F1 24 Tf 72 700 Td (The code is 7319) Tj ET";
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R \
         /Resources << /Font << /F1 5 0 R >> >> >>"
            .to_string(),
        format!("<< /Length {} >>\nstream\n{text}\nendstream", text.len()),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string(),
    ];
    let mut pdf = String::from("%PDF-1.4\n");
    let mut offsets = Vec::new();
    for (i, object) in objects.iter().enumerate() {
        offsets.push(pdf.len());
        pdf += &format!("{} 0 obj\n{object}\nendobj\n", i + 1);
    }
    let start = pdf.len();
    pdf += "xref\n0 6\n0000000000 65535 f \n";
    for offset in offsets {
        pdf += &format!("{offset:010} 00000 n \n");
    }
    pdf += &format!("trailer << /Size 6 /Root 1 0 R >>\nstartxref\n{start}\n%%EOF\n");
    pdf.into_bytes()
}

fn builder() -> GeminiBuilder {
    let model = std::env::var("HARNESS_MODEL").unwrap_or_else(|_| "gemini-helium".into());
    GeminiBuilder::from_env().unwrap().model(model).max_tokens(4000)
}

fn gemini() -> Gemini {
    builder().build().unwrap()
}

fn request(messages: &[Message]) -> ModelRequest {
    ModelRequest {
        messages: messages.iter().cloned().map(Arc::new).collect(),
        tools: vec![ToolSpec {
            name: "read_code".into(),
            description: "Read the code of a door.".into(),
            input_schema: json!({"type": "object", "properties": {"door": {"type": "string"}},
                                 "required": ["door"]}),
        }],
        params: ModelParams::new().effort(Effort::Low),
    }
}

type Reply = (Message, StopReason, Usage);

/// The first thought of `reply` that comes before any call.
fn thought(reply: &Message) -> Option<&Thinking> {
    let before = reply.content.iter().take_while(|block| block.as_tool_use().is_none());
    before.filter_map(Block::as_thinking).next()
}

async fn send(provider: &Gemini, request: ModelRequest) -> Result<Reply, ProviderError> {
    match provider.complete(request).collect::<Vec<_>>().await.pop().unwrap() {
        ProviderEvent::Done { content, stop, usage } => {
            let message = Message::new(Role::Assistant, content);
            // The provider takes a call without one for another model's.
            assert!(message.tool_uses().is_empty() || thought(&message).is_some(), "{message:?}");
            Ok((message, stop, usage))
        }
        ProviderEvent::Error(error) => Err(error),
        ProviderEvent::Delta(_) | ProviderEvent::Usage(_) => panic!("no end"),
    }
}

/// The reply to `messages`, which must come.
async fn reply(messages: &[Message]) -> Message {
    match send(&gemini(), request(messages)).await {
        Ok((message, ..)) => message,
        Err(error) => panic!("{error}: {:?}", error.detail()),
    }
}

async fn refusal(messages: &[Message]) -> ProviderErrorKind {
    send(&gemini(), request(messages)).await.unwrap_err().kind
}

fn results(call: &Message, content: Content, is_error: bool) -> Message {
    let result = |call: &&ToolUse| ToolResult {
        id: call.id.clone(),
        content: content.clone(),
        is_error,
        error_kind: None,
    };
    Message::tool_results(call.tool_uses().iter().map(result).collect())
}

/// A question, and the call the model makes to answer it.
async fn called() -> Vec<Message> {
    let question = Message::user("What is the code of the red door? Use the tool.");
    let mut request = request(std::slice::from_ref(&question));
    request.params.tool_choice = ToolChoice::Required;
    let (call, stop, _) = send(&gemini(), request).await.unwrap();
    assert_eq!(stop, StopReason::ToolUse);
    assert!(!call.tool_uses().is_empty());
    vec![question, call]
}

#[tokio::test]
#[ignore = "calls the API"]
async fn a_turn_with_a_call_and_what_follows_it() {
    let mut messages = called().await;
    let signed = thought(&messages[1]).expect("a thought before the call");
    assert!(signed.signature.is_some() && !signed.is_bound());

    messages.push(results(&messages[1], vec![Block::text("4182")], false));
    messages.push(reply(&messages).await);
    assert!(messages[3].text().contains("4182"));

    messages.push(Message::system("From now on, answer in capitals only."));
    messages.push(Message::user("Which door did I ask about? Name its color in one word."));
    assert!(reply(&messages).await.text().contains("RED"));
}

#[tokio::test]
#[ignore = "calls the API"]
async fn what_came_before_a_thought_may_change() {
    let mut messages = called().await;
    messages.push(results(&messages[1], vec![Block::text("4182")], false));
    messages[0] = Message::user("[Summary] The user wants the code of the red door.");
    messages.insert(0, Message::system("Be brief."));
    assert!(reply(&messages).await.text().contains("4182"));
}

#[tokio::test]
#[ignore = "calls the API"]
async fn the_model_goes_on_from_the_result_of_a_call_without_a_thought() {
    let call =
        ToolUse { id: "toolu_01A".into(), name: "read_code".into(), input: json!({"door": "red"}) };
    let foreign = Thinking {
        text: "hm".into(),
        signature: Some("c2ln".into()),
        api: Some("anthropic".into()),
        unbound: false,
    };
    let mut messages = vec![
        Message::user("What are the codes of the red and the blue door? Read one at a time."),
        Message::new(Role::Assistant, vec![foreign.into(), call.into()]),
    ];
    messages.push(results(&messages[1], vec![Block::text("4182")], false));
    let next = reply(&messages).await;
    assert!(!next.tool_uses().is_empty(), "{next:?}");
    messages.push(next);
    messages.push(results(&messages[3], vec![Block::text("5530")], false));
    let answer = reply(&messages).await.text();
    assert!(answer.contains("4182") && answer.contains("5530"), "{answer}");
}

#[tokio::test]
#[ignore = "calls the API"]
async fn a_system_message_with_no_place_of_its_own_is_heard() {
    let secret = "The code of the blue door is 5530. Say it.";
    let mut messages = called().await;
    messages.push(results(&messages[1], vec![Block::text("4182")], false));
    messages.push(Message::system(secret));
    assert!(reply(&messages).await.text().contains("5530"));

    let ended =
        [Message::user("Say hello."), Message::assistant("Hello."), Message::system(secret)];
    assert!(reply(&ended).await.text().contains("5530"));
}

#[tokio::test]
#[ignore = "calls the API"]
async fn images_and_documents_are_read_in_messages_and_in_results() {
    let png = Image::new(Source::Inline { media_type: "image/png".into(), data: PNG.into() });
    let pdf = Document::new(Source::inline("application/pdf", &pdf()));
    let ask = "What color is the image, in one word, and which code does the document give?";
    let read = |reply: Message| {
        let text = reply.text().to_lowercase();
        assert!(text.contains("red") && text.contains("7319"), "{text}");
    };
    let content = vec![png.clone().into(), pdf.clone().into(), Block::text(ask)];
    read(reply(&[Message::new(Role::User, content)]).await);
    for is_error in [false, true] {
        let mut messages = called().await;
        let content = vec![png.clone().into(), pdf.clone().into(), Block::text(ask)];
        messages.push(results(&messages[1], content, is_error));
        read(reply(&messages).await);
    }
}

#[tokio::test]
#[ignore = "calls the API"]
async fn a_damaged_file_is_told_from_one_that_cannot_be_fetched() {
    let ask = |source| {
        let content = vec![Document::new(source).into(), Block::text("What does it say?")];
        [Message::new(Role::User, content)]
    };
    let damaged = Source::inline("application/pdf", &pdf()[..120]);
    assert_eq!(refusal(&ask(damaged)).await, ProviderErrorKind::UnreadableMedia);
    let unknown = Source::inline("application/octet-stream", b"rest");
    assert_eq!(refusal(&ask(unknown)).await, ProviderErrorKind::UnreadableMedia);
    let gone = Source::typed_url("application/pdf", "https://example.com/gone.pdf");
    assert_eq!(refusal(&ask(gone)).await, ProviderErrorKind::InvalidRequest);
}

#[tokio::test]
#[ignore = "calls the API"]
async fn content_that_holds_nothing_is_taken() {
    let mut messages = called().await;
    messages.push(results(&messages[1], vec![], false));
    reply(&messages).await;
    messages[2] = results(&messages[1], vec![], true);
    reply(&messages).await;
    let blank = [Message::user(" \n"), Message::assistant(" "), Message::user("Say hello.")];
    reply(&blank).await;
}

#[tokio::test]
#[ignore = "calls the API"]
async fn thoughts_are_sent_back_with_their_summaries() {
    let config = json!({"thinking_summaries": "auto"});
    let mut first = request(&[Message::user(
        "How many of the numbers from 1 to 60 have a digit sum that is prime? Think it through.",
    )]);
    first.params = ModelParams::new().effort(Effort::High).extra("generation_config", config);
    let provider = builder().max_tokens(20_000).build().unwrap();
    let (answer, _, usage) = send(&provider, first.clone()).await.unwrap();
    let summarized =
        answer.content.iter().filter_map(Block::as_thinking).any(|t| !t.text.is_empty());
    assert!(summarized, "{answer:?}");
    assert!(usage.output_tokens > 0 && usage.input_tokens > 0);
    first.messages.push(Arc::new(answer));
    first.messages.push(Arc::new(Message::user("Thanks. Say hello.")));
    send(&provider, first).await.unwrap();
}

#[tokio::test]
#[ignore = "calls the API"]
async fn a_reply_cut_off_holds_no_call_and_is_taken_back() {
    let story = Message::user("Write a story of a thousand words.");
    let provider = builder().max_tokens(300).build().unwrap();
    let (cut, stop, _) = send(&provider, request(std::slice::from_ref(&story))).await.unwrap();
    assert_eq!(stop, StopReason::MaxTokens);
    assert!(cut.tool_uses().is_empty());
    reply(&[story, cut, Message::user("Stop there. Say hello.")]).await;
}

#[tokio::test]
#[ignore = "calls the API"]
async fn the_named_tool_is_called() {
    let mut request = request(&[Message::user("Say hello.")]);
    request.params.tool_choice = ToolChoice::Named("read_code".into());
    let (call, stop, _) = send(&gemini(), request).await.unwrap();
    assert_eq!((stop, call.tool_uses()[0].name.as_str()), (StopReason::ToolUse, "read_code"));
}

/// Told to use tools it was not given, the model writes calls that the API cannot parse, most of
/// the time. Gemini 4 Neon does so more often than others, so `HARNESS_MODEL` does not count here.
#[tokio::test]
#[ignore = "calls the API"]
async fn a_call_the_api_cannot_parse_can_be_retried() {
    let provider = builder().model("gemini-4-neon").build().unwrap();
    let mut request = request(&[
        Message::system(
            "You keep a notebook with the `bash` and `read_file` tools. Before every reply, first \
             call `read_file` with path `notes.md`, then save what the user told you with `bash`.",
        ),
        Message::user("My flight is on 3 March. Just say noted."),
    ]);
    request.tools.clear();
    request.params = ModelParams::new().effort(Effort::Medium);
    for _ in 0..6 {
        // Otherwise it calls a tool that was never declared, or answers.
        let Err(error) = send(&provider, request.clone()).await else { continue };
        assert_eq!(error.kind, ProviderErrorKind::Server, "{error}: {:?}", error.detail());
        assert_eq!(error.code(), Some("malformed_tool_call"));
        return;
    }
    panic!("the API could parse every call");
}
