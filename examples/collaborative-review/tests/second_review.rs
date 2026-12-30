//! The `review` tool when one reviewer is done before the other.

use std::sync::Arc;
use std::time::Duration;

use harness_core::Cx;
use harness_core::DynTool;
use harness_core::Harness;
use harness_core::NoopJournal;
use harness_testing::ScriptedProvider;
use harness_testing::Step;
use serde_json::json;

#[allow(dead_code)]
#[path = "../src/broadcast.rs"]
mod broadcast;
#[allow(dead_code)]
#[path = "../src/collaborate.rs"]
mod collaborate;
#[allow(dead_code)]
#[path = "../src/finish_review.rs"]
mod finish_review;
#[allow(dead_code)]
#[path = "../src/repo_context.rs"]
mod repo_context;

use collaborate::ReviewTool;

/// `broadcast_message` with `wait_for_response` "blocks until at least one peer replies". A peer
/// that has finished never will, and the tool sees that it "no longer accepts messages".
#[tokio::test]
async fn a_review_ends_when_a_reviewer_waits_for_one_that_has_finished() {
    let finish = |summary: &str| Step::tool_use("f", "finish_review", json!({"summary": summary}));
    let ask = json!({"content": "What do you think?", "wait_for_response": true});
    // Whichever reviewer calls the model first finishes at once. The other's first reply comes
    // once that one has finished.
    let provider = Arc::new(ScriptedProvider::new([
        finish("Looks fine."),
        Step::tool_use("b", "broadcast_message", ask)
            .after(tokio::time::sleep(Duration::from_millis(500))),
        finish("Fine here too."),
    ]));
    let tool = ReviewTool::new(provider.clone(), "Review.");
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let review = tool.invoke(json!({"task": "review it"}), Cx::for_test(&harness));
    let review = tokio::time::timeout(Duration::from_secs(5), review).await;
    harness.shutdown().await;
    let calls = provider.calls();
    let review = review.unwrap_or_else(|_| panic!("the review hangs after {calls} model calls"));
    assert!(review.unwrap().to_string().contains("Fine here too."));
}
