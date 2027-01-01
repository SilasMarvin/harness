//! `ModelCall` middleware: block lowering.

mod common;

use std::sync::Arc;

use common::Recorder;
use common::request;
use harness_core::Block;
use harness_core::Harness;
use harness_core::Image;
use harness_core::Message;
use harness_core::NoopJournal;
use harness_core::Role;
use harness_core::Source;
use harness_core::ToolResult;
use harness_core::ToolUse;
use harness_middleware::LowerBlocks;
use serde_json::json;

fn uses(ids: &[&str]) -> Arc<Message> {
    let content = ids
        .iter()
        .map(|id| {
            Block::ToolUse(ToolUse { id: (*id).into(), name: "t".into(), input: json!({}) }) as _
        })
        .collect();
    Arc::new(Message::new(Role::Assistant, content))
}

#[tokio::test(flavor = "multi_thread")]
async fn lower_blocks_rewrites_matching_blocks_inside_tool_results_too() {
    let image = || {
        Block::Image(Image::new(Source::Inline {
            media_type: "image/png".into(),
            data: "AA".into(),
        }))
    };
    let result =
        ToolResult { id: "c1".into(), content: vec![image()], is_error: false, error_kind: None };
    let messages = vec![
        Arc::new(Message::new(Role::User, vec![image(), Block::text("hi")]).with_id("m")),
        uses(&["c1"]),
        Arc::new(Message::tool_results(vec![result])),
    ];
    let lower = LowerBlocks::new(|block| {
        matches!(block, Block::Image(_)).then(|| vec![Block::text("[image]")])
    });
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let terminal = Arc::new(Recorder::default());
    let req = request(messages.clone());
    common::call(&harness, Arc::new(lower), terminal.clone(), req).await.unwrap();
    let out = terminal.requests().remove(0).messages;
    assert_eq!(out[0].text(), "[image]\nhi");
    assert_eq!(out[0].id.as_deref(), Some("m"));
    assert!(Arc::ptr_eq(&out[1], &messages[1]), "an untouched message is not copied");
    let result = out[2].content[0].as_tool_result().unwrap();
    assert_eq!(harness_core::render_text(&result.content), "[image]");
}
