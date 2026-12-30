//! What the provider sends, against what the Chat Completions API takes.

use std::sync::Arc;

use futures::StreamExt;
use harness_core::Block;
use harness_core::Image;
use harness_core::Message;
use harness_core::ModelParams;
use harness_core::ModelRequest;
use harness_core::Provider;
use harness_core::ProviderErrorKind;
use harness_core::ProviderEvent;
use harness_core::Role;
use harness_core::ToolChoice;
use harness_openai::OpenAI;
use harness_testing::serve_once;
use serde_json::Value;

/// The last event of a reply to `request`, and the body the server was sent, if any.
async fn send(request: ModelRequest) -> (ProviderEvent, Option<Value>) {
    let (url, server) = serve_once("400 Bad Request", "{}").await;
    let provider = OpenAI::builder().api_key("k").model("gpt").base_url(url).build().unwrap();
    let events: Vec<ProviderEvent> = provider.complete(request).collect().await;
    let last = events.into_iter().last().unwrap();
    // A request refused as unsupported never reaches the server.
    if matches!(&last, ProviderEvent::Error(e) if e.kind == ProviderErrorKind::Unsupported) {
        return (last, None);
    }
    let sent = server.await.unwrap();
    let (_, body) = sent.split_once("\r\n\r\n").unwrap();
    (last, Some(serde_json::from_str(body).unwrap()))
}

/// The API answers any `tool_choice` in a request without tools with a 400: "'tool_choice' is only
/// allowed when 'tools' are specified". `harness_middleware::Summarize` makes such requests.
#[tokio::test]
async fn a_request_without_tools_names_no_tool_choice() {
    let request = ModelRequest {
        messages: vec![Arc::new(Message::user("Summarize this."))],
        tools: Vec::new(),
        params: ModelParams::new().tool_choice(ToolChoice::None),
    };
    let body = send(request).await.1.expect("the request is sent");
    assert!(body.get("tools").is_none(), "{body}");
    assert!(body.get("tool_choice").is_none(), "{body}");
}

/// The API's assistant content parts are `text` and `refusal`.
#[tokio::test]
async fn an_image_in_an_assistant_message_is_unsupported() {
    let image = Image { media_type: "image/png".into(), data: "iVBORw0KGgo=".into() };
    let drew = Message::new(Role::Assistant, vec![Block::text("Drawn."), Block::Image(image)]);
    let request = ModelRequest {
        messages: vec![
            Arc::new(Message::user("Draw a cat.")),
            Arc::new(drew),
            Arc::new(Message::user("Now a dog.")),
        ],
        tools: Vec::new(),
        params: ModelParams::new(),
    };
    let (event, body) = send(request).await;
    assert!(body.is_none(), "sent {}", body.unwrap());
    let ProviderEvent::Error(error) = event else { panic!("{event:?}") };
    assert_eq!(error.kind, ProviderErrorKind::Unsupported, "{error}");
}
