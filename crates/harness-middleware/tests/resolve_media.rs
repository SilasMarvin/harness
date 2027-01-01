//! `ModelCall` middleware: finding what references stand for.

mod common;

use std::sync::Arc;
use std::sync::Mutex;

use common::Recorder;
use common::request;
use harness_core::Block;
use harness_core::Document;
use harness_core::Error;
use harness_core::Harness;
use harness_core::Image;
use harness_core::Message;
use harness_core::NoopJournal;
use harness_core::Role;
use harness_core::Source;
use harness_core::ToolResult;
use harness_core::ToolUse;
use harness_core::json_content;
use harness_middleware::ResolveMedia;
use serde_json::json;

fn document(source: Source) -> Block {
    Document::new(source).with_title("a title").into()
}

fn image(source: Source) -> Block {
    Image::new(source).into()
}

/// A conversation with `a` twice, one of them in a tool result, `b`, and media held elsewhere.
fn messages() -> Vec<Arc<Message>> {
    let url = Source::url("https://example.com/c.png");
    let content = vec![document(Source::reference("a")), image(url), Block::text("hi")];
    let call = ToolUse { id: "c1".into(), name: "t".into(), input: json!({}) };
    let result = ToolResult {
        id: "c1".into(),
        content: vec![image(Source::reference("a")), document(Source::reference("b"))],
        is_error: false,
        error_kind: None,
    };
    vec![
        Arc::new(Message::new(Role::User, content).with_id("m")),
        Arc::new(Message::new(Role::Assistant, vec![Block::ToolUse(call)])),
        Arc::new(Message::tool_results(vec![result])),
    ]
}

#[tokio::test(flavor = "multi_thread")]
async fn each_reference_is_resolved_once_wherever_it_is_and_the_history_keeps_it() {
    let asked = Arc::new(Mutex::new(Vec::new()));
    let resolve = ResolveMedia::new({
        let asked = asked.clone();
        move |reference| {
            asked.lock().unwrap().push(reference.clone());
            async move { Ok(Source::file("api", format!("file-{reference}"))) }
        }
    });
    let messages = messages();
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let terminal = Arc::new(Recorder::default());
    let req = request(messages.clone());
    common::call(&harness, Arc::new(resolve), terminal.clone(), req).await.unwrap();

    let sent = terminal.requests().remove(0).messages;
    let file = |name: &str| Source::file("api", format!("file-{name}"));
    assert_eq!(sent[0].content[0], document(file("a")));
    assert_eq!(sent[0].content[1..], messages[0].content[1..]);
    assert_eq!(sent[0].id.as_deref(), Some("m"));
    assert!(Arc::ptr_eq(&sent[1], &messages[1]), "an untouched message is not copied");
    let result = sent[2].content[0].as_tool_result().unwrap();
    assert_eq!(result.content, [image(file("a")), document(file("b"))]);

    let mut asked = asked.lock().unwrap().clone();
    asked.sort();
    assert_eq!(asked, ["a", "b"]);
    assert_eq!(messages, self::messages(), "the history has changed");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reference_that_cannot_be_resolved_fails_the_call() {
    let resolve = || {
        ResolveMedia::new(|reference| async move {
            match reference.as_str() {
                "a" => Ok(Source::inline("application/pdf", b"a")),
                _ => Err(Error::Failed(format!("no `{reference}`"))),
            }
        })
    };
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let terminal = Arc::new(Recorder::default());
    let error = common::call(&harness, Arc::new(resolve()), terminal.clone(), request(messages()))
        .await
        .err()
        .expect("the call must fail");
    assert!(error.to_string().contains("no `b`"), "{error}");
    assert!(terminal.requests().is_empty(), "the provider was called");

    let mut unchanged = request(messages());
    resolve().apply(&mut unchanged).await.unwrap_err();
    assert_eq!(unchanged.messages, messages());
}

#[tokio::test(flavor = "multi_thread")]
async fn blocks_take_the_place_of_the_image_or_document_wherever_it_is() {
    let found = |reference: &str| match reference {
        "a" => [vec![Block::text("a.txt:")], json_content([1, 2]).unwrap()].concat(),
        _ => vec![image(Source::inline("image/png", b"b"))],
    };
    let resolve = ResolveMedia::blocks(move |reference| async move { Ok(found(&reference)) });
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let terminal = Arc::new(Recorder::default());
    let req = request(messages());
    common::call(&harness, Arc::new(resolve), terminal.clone(), req).await.unwrap();

    let sent = terminal.requests().remove(0).messages;
    let rest = messages()[0].content[1..].to_vec();
    assert_eq!(sent[0].content, [found("a"), rest].concat());
    let result = sent[2].content[0].as_tool_result().unwrap();
    assert_eq!(result.content, [found("a"), found("b")].concat());
}

#[tokio::test]
async fn a_reference_is_not_resolved_to_nothing_or_to_what_is_no_input() {
    let call = ToolUse { id: "c2".into(), name: "t".into(), input: json!({}) };
    for (content, expected) in [
        (vec![], "no blocks"),
        (vec![Block::text("fine"), Block::ToolUse(call)], "a `tool_use` block"),
    ] {
        let resolve = ResolveMedia::blocks(move |_| {
            let content = content.clone();
            async move { Ok(content) }
        });
        let mut request = request(messages());
        let error = resolve.apply(&mut request).await.unwrap_err().to_string();
        assert!(error.contains(expected), "{error}");
        assert_eq!(request.messages, messages());
    }
}
