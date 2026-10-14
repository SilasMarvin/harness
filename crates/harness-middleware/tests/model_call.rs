//! `ModelCall` middleware: block lowering.

mod support;

use std::sync::Arc;

use harness_core::Harness;
use harness_core::Image;
use harness_core::Message;
use harness_core::NoopJournal;
use harness_core::Role;
use harness_core::Text;
use harness_core::ToolResult;
use harness_core::ToolUse;
use harness_middleware::LowerBlocks;
use serde_json::json;
use support::Recorder;
use support::request;

fn uses(ids: &[&str]) -> Arc<Message> {
    let content = ids
        .iter()
        .map(|id| Box::new(ToolUse { id: (*id).into(), name: "t".into(), input: json!({}) }) as _)
        .collect();
    Arc::new(Message { role: Role::Assistant, content })
}

#[tokio::test(flavor = "multi_thread")]
async fn lower_blocks_rewrites_matching_blocks_inside_tool_results_too() {
    let image = || Box::new(Image { media_type: "image/png".into(), data: "AA".into() }) as Box<_>;
    let result = ToolResult { id: "c1".into(), content: vec![image()], is_error: false };
    let messages = vec![
        Arc::new(Message::new(Role::User, vec![image(), Box::new(Text { text: "hi".into() })])),
        uses(&["c1"]),
        Arc::new(Message::tool_results(vec![result])),
    ];
    let lower = LowerBlocks::new(|block| {
        block.as_any().is::<Image>().then(|| vec![Box::new(Text { text: "[image]".into() }) as _])
    });
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let terminal = Arc::new(Recorder::default());
    let req = request(messages.clone());
    support::call(&harness, Arc::new(lower), terminal.clone(), req).await.unwrap();
    let out = terminal.requests().remove(0).messages;
    assert_eq!(out[0].text(), "[image]\nhi");
    assert!(Arc::ptr_eq(&out[1], &messages[1]), "an untouched message is not copied");
    let result = out[2].content[0].as_any().downcast_ref::<ToolResult>().unwrap();
    assert_eq!(harness_core::render_text(&result.content), "[image]");
}
