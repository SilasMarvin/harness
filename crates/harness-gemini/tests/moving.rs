//! A conversation goes on with another provider and comes back, and loses no reasoning that the
//! provider it is with has to be sent.

mod support;

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use harness_anthropic::Anthropic;
use harness_core::AgentId;
use harness_core::Block;
use harness_core::Harness;
use harness_core::Message;
use harness_core::ModelParams;
use harness_core::ModelRequest;
use harness_core::Provider;
use harness_core::ProviderEvent;
use harness_core::Role;
use harness_core::ToolResult;
use harness_core::ToolUse;
use harness_gemini::Gemini;
use harness_middleware::Summarize;
use harness_middleware::SummarizeOptions;
use harness_testing::ScriptedProvider;
use harness_testing::Step;
use serde_json::Value;
use support::Api;
use support::agent;
use support::harness;

/// Journaled by a build that did not record which API wrote a block: a turn of two tool calls with
/// Claude.
const BEFORE_API: &str = include_str!("fixtures/journal-before-api.jsonl");

struct Apis {
    anthropic: Api,
    gemini: Api,
}

impl Apis {
    async fn start() -> Self {
        Self {
            anthropic: Api::start(support::anthropic).await,
            gemini: Api::start(support::gemini).await,
        }
    }

    fn claude(&self) -> Anthropic {
        let builder = Anthropic::builder().api_key("k").model("claude-opus-5-6").max_tokens(9);
        builder.base_url(&self.anthropic.url).build().unwrap()
    }

    fn gemini(&self) -> Gemini {
        let builder = Gemini::builder().api_key("k").model("gemini-helium");
        builder.base_url(&self.gemini.url).build().unwrap()
    }
}

/// The reply of the agent `id`, resumed on `provider` to look twice more.
async fn look(harness: &Harness, id: AgentId, provider: impl Provider + 'static) -> String {
    let resumed = harness.resume(id, agent(provider).instructions("Be brief.")).prompt("look");
    let handle = resumed.execute().await.unwrap();
    let joined = tokio::time::timeout(Duration::from_secs(30), handle.join()).await.unwrap();
    joined.unwrap().text()
}

fn count(requests: &[Value], text: &str) -> usize {
    requests.last().unwrap().to_string().matches(text).count()
}

/// Goes on with the agent `id` of `journal`, which spoke with Claude for a turn of three replies.
async fn move_there_and_back(journal: &Path, apis: &Apis, id: AgentId) {
    let harness = harness(journal).await;

    assert_eq!(look(&harness, id, apis.gemini()).await, "gemini answers");
    assert_eq!(count(&apis.gemini.requests(), "claude-"), 0);
    assert_eq!(count(&apis.gemini.requests(), "\"gemini-"), 3, "the model and two signatures");

    assert_eq!(look(&harness, id, apis.claude()).await, "claude answers");
    assert_eq!(count(&apis.anthropic.requests(), "gemini-"), 0);
    // Two for each reply so far, and the model.
    assert_eq!(count(&apis.anthropic.requests(), "\"claude-"), 2 * 5 + 1);

    assert_eq!(look(&harness, id, apis.gemini()).await, "gemini answers");
    assert_eq!(count(&apis.gemini.requests(), "claude-"), 0);
    assert_eq!(count(&apis.gemini.requests(), "\"gemini-"), 6);
    harness.shutdown().await;
}

#[tokio::test]
async fn a_conversation_moves_to_gemini_and_back() {
    let apis = Apis::start().await;
    let dir = tempfile::tempdir().unwrap();
    let journal = dir.path().join("journal.jsonl");
    let first = harness(&journal).await;
    let spawned = first.spawn(agent(apis.claude()).instructions("Be brief.")).prompt("look");
    let handle = spawned.execute().await.unwrap();
    assert_eq!(handle.join().await.unwrap().text(), "claude answers");
    first.shutdown().await;
    move_there_and_back(&journal, &apis, handle.id()).await;
}

#[tokio::test]
async fn a_journal_from_before_blocks_named_their_api_goes_on_with_either() {
    let start = |journal: &Path| std::fs::write(journal, BEFORE_API).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let journal = dir.path().join("moved.jsonl");
    start(&journal);
    let first: Value = serde_json::from_str(BEFORE_API.lines().next().unwrap()).unwrap();
    let id = serde_json::from_value(first["event"]["agent"].clone()).unwrap();
    move_there_and_back(&journal, &Apis::start().await, id).await;

    let apis = Apis::start().await;
    let journal = dir.path().join("stayed.jsonl");
    start(&journal);
    let harness = harness(&journal).await;
    assert_eq!(look(&harness, id, apis.claude()).await, "claude answers");
    assert_eq!(count(&apis.anthropic.requests(), "\"claude-"), 2 * 5 + 1);
    harness.shutdown().await;
}

async fn last(provider: &impl Provider, messages: Vec<Message>) -> ProviderEvent {
    use futures::StreamExt;
    let messages = messages.into_iter().map(Arc::new).collect();
    let request = ModelRequest { messages, tools: vec![], params: ModelParams::new() };
    provider.complete(request).collect::<Vec<_>>().await.pop().unwrap()
}

#[tokio::test]
async fn a_conversation_moves_to_gemini_after_the_result_of_a_call() {
    let apis = Apis::start().await;
    let call = ToolUse { id: "toolu_1".into(), name: "look".into(), input: serde_json::json!({}) };
    let result = ToolResult {
        id: "toolu_1".into(),
        content: vec![Block::text("look again")],
        is_error: false,
        error_kind: None,
    };
    let mut messages = vec![
        Message::user("look"),
        Message::new(Role::Assistant, vec![call.into()]),
        Message::tool_results(vec![result]),
    ];
    for _ in 0..2 {
        let event = last(&apis.gemini(), messages.clone()).await;
        let ProviderEvent::Done { content, .. } = event else { panic!("{event:?}") };
        let reply = Message::new(Role::Assistant, content);
        let uses = reply.tool_uses();
        assert_eq!(uses.len(), 1);
        let results = uses.iter().map(|call| ToolResult {
            id: call.id.clone(),
            content: vec![Block::text("look again")],
            is_error: false,
            error_kind: None,
        });
        let results = Message::tool_results(results.collect());
        messages.extend([reply, results]);
    }
}

#[tokio::test]
async fn the_thoughts_of_the_turn_in_progress_survive_a_summary() {
    let apis = Apis::start().await;
    let dir = tempfile::tempdir().unwrap();
    let harness = harness(&dir.path().join("journal.jsonl")).await;
    let summaries = Arc::new(ScriptedProvider::new((0..9).map(|_| Step::text("so far"))));
    let summarize = Summarize::new(SummarizeOptions {
        provider: summaries.clone(),
        trigger_tokens: 1,
        keep_recent_tokens: 1,
        params: ModelParams::new(),
        max_input_bytes: None,
        max_summary_bytes: 1000,
        timeout: Duration::from_secs(30),
        instructions: "Summarize.".into(),
    });
    let agent = agent(apis.gemini()).layer_context(Arc::new(summarize));
    let handle = harness.spawn(agent).prompt("look").execute().await.unwrap();
    assert_eq!(handle.join().await.unwrap().text(), "gemini answers");
    assert!(summaries.calls() > 0);
    let summarized = apis.gemini.requests().pop().unwrap()["input"].clone();
    let kinds: Vec<_> = summarized.as_array().unwrap().iter().map(|s| &s["type"]).collect();
    assert_eq!(kinds, ["user_input", "thought", "function_call", "function_result"]);
    harness.shutdown().await;
}
