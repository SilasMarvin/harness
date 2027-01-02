use std::num::NonZeroU32;
use std::num::NonZeroUsize;
use std::path::Path;
use std::sync::Arc;

use harness_core::Agent;
use harness_core::Block;
use harness_core::Cx;
use harness_core::Lifetime;
use harness_core::Message;
use harness_core::Policy;
use harness_core::Provider;
use harness_core::Tool;
use harness_core::ToolError;
use harness_policies::CONTINUE_PROMPT;
use harness_policies::Collaborative;
use harness_policies::OnMaxTokens;
use harness_policies::OnRefused;
use harness_policies::Turns;
use harness_tools::BashOptions;
use harness_tools::BashTool;
use harness_tools::ReadFileOptions;
use harness_tools::ReadFileTool;
use schemars::JsonSchema;
use serde::Deserialize;
use tokio::sync::watch;

use crate::broadcast::BroadcastTool;
use crate::broadcast::Peer;
use crate::finish_review::FinishReviewTool;
use crate::finish_review::extract_summary;
use crate::repo_context;

/// Default system prompt for review agents.
pub const DEFAULT_REVIEW_SYSTEM_PROMPT: &str = "You are one of two agents doing a review. Discuss the work with the other agent. When you are done, you MUST call finish_review with your summary to end your turn — the review is not complete until you do.";

/// The `review` tool. When the parent calls it with a task, the tool spawns two symmetric agents,
/// wires them to each other via reserved inboxes, kicks off the conversation, and returns the
/// joined `finish_review` summaries as the synthesis.
pub struct ReviewTool {
    provider: Arc<dyn Provider>,
    system_prompt: String,
}

impl ReviewTool {
    /// Review agents call `provider` and start from `system_prompt`.
    pub fn new(provider: Arc<dyn Provider>, system_prompt: impl Into<String>) -> Self {
        Self { provider, system_prompt: system_prompt.into() }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ReviewInput {
    /// What the agents should work on.
    task: String,
}

impl Tool for ReviewTool {
    type Input = ReviewInput;
    type Output = String;

    fn name(&self) -> &str {
        "review"
    }

    fn description(&self) -> &str {
        "Launch two collaborating sub-agents and return their joined summaries."
    }

    async fn call(&self, input: ReviewInput, cx: Cx) -> harness_core::Result<String, ToolError> {
        let ReviewInput { task } = input;
        if task.trim().is_empty() {
            return Err(ToolError::message("task must be non-empty"));
        }

        let turns = Turns {
            on_max_tokens: OnMaxTokens::Continue {
                in_a_row: NonZeroU32::new(3).unwrap(),
                prompt: CONTINUE_PROMPT.into(),
            },
            max_turns: None,
            on_refused: OnRefused::Fail,
            max_tool_concurrency: NonZeroUsize::new(16).unwrap(),
        };
        let policy: Arc<dyn Policy> =
            Arc::new(Collaborative::new(turns).finish_on_tool("finish_review"));

        // Each agent needs the other's id as a peer before either is spawned.
        let m1 = cx.reserve_inbox();
        let m2 = cx.reserve_inbox();
        let (name1, name2) = ("reviewer-1", "reviewer-2");
        let (done1, finished1) = watch::channel(false);
        let (done2, finished2) = watch::channel(false);
        let peer1 = Peer { id: m1.id(), finished: finished1 };
        let peer2 = Peer { id: m2.id(), finished: finished2 };
        let a1 = build_agent(name1, self.provider.clone(), policy.clone(), peer2)?;
        let a2 = build_agent(name2, self.provider.clone(), policy.clone(), peer1)?;

        // The kickoff is each agent's prompt, so it is the first message its model sees, whatever
        // the other agent has already sent.
        let ctx = repo_context::load(Path::new("."));
        let kickoff =
            format!("{}\n\nTask: {}{}", self.system_prompt, task, repo_context::render(&ctx));

        let h1 = cx.spawn(a1, Lifetime::Call).prompt(kickoff.clone()).inbox(&m1).execute().await?;
        let h2 = cx.spawn(a2, Lifetime::Call).prompt(kickoff).inbox(&m2).execute().await?;

        // The Collaborative policy finishes when the agent dispatches finish_review. Wait for both;
        // if either fails, this call returns, which cancels the other. One that has finished ends
        // the other's wait for a message from it.
        let join1 = async {
            let joined = h1.join().await;
            done1.send_replace(true);
            joined.map_err(|e| join_error(name1, e))
        };
        let join2 = async {
            let joined = h2.join().await;
            done2.send_replace(true);
            joined.map_err(|e| join_error(name2, e))
        };
        let (m1_msg, m2_msg) = tokio::try_join!(join1, join2)?;

        let s1 = extract_summary(&m1_msg);
        let s2 = extract_summary(&m2_msg);
        let body = match (s1, s2) {
            (Some(a), Some(b)) => format!("--- Agent 1 ---\n{a}\n\n--- Agent 2 ---\n{b}"),
            (Some(s), None) | (None, Some(s)) => {
                format!("(only one agent called finish_review)\n\n{s}")
            }
            (None, None) => {
                let diag = format!(
                    "neither agent called finish_review.\n\nagent 1 last message: {}\n\nagent 2 last message: {}",
                    describe_last(&m1_msg),
                    describe_last(&m2_msg),
                );
                eprintln!("[review] {diag}");
                return Err(ToolError::message(diag));
            }
        };
        Ok(body)
    }
}

/// A failure naming `reviewer`, except that a cancellation or shutdown stays a cancellation.
fn join_error(reviewer: &str, e: harness_core::Error) -> ToolError {
    match e {
        harness_core::Error::Cancelled | harness_core::Error::ShutDown => ToolError::from(e),
        e => ToolError::message(format!("{reviewer} join: {e}")),
    }
}

fn build_agent(
    name: &str,
    provider: Arc<dyn Provider>,
    policy: Arc<dyn Policy>,
    peer: Peer,
) -> Result<Agent, ToolError> {
    let cwd = std::env::current_dir().map_err(ToolError::message)?;
    Ok(Agent::new(provider, policy)
        .name(name)
        .tool(Arc::new(BroadcastTool::new(vec![peer])))
        .tool(Arc::new(FinishReviewTool))
        .tool(Arc::new(
            ReadFileTool::new(&cwd, ReadFileOptions::default()).map_err(ToolError::message)?,
        ))
        .tool(Arc::new(BashTool::new(&cwd, BashOptions::default()).map_err(ToolError::message)?)))
}

/// `s` cut to its first 200 characters, marked with `…` when cut.
fn clip(s: &str) -> String {
    match s.char_indices().nth(200) {
        Some((end, _)) => format!("{}…", &s[..end]),
        None => s.to_string(),
    }
}

fn describe_last(msg: &Message) -> String {
    let mut parts: Vec<String> = Vec::new();
    for block in &msg.content {
        match block {
            Block::ToolUse(tu) => {
                parts.push(format!("tool_use {} input={}", tu.name, clip(&tu.input.to_string())));
            }
            Block::Text(t) => parts.push(format!("text: {}", clip(t.text.trim()))),
            Block::Image(_)
            | Block::Document(_)
            | Block::Json(_)
            | Block::ToolResult(_)
            | Block::Thinking(_)
            | Block::RedactedThinking(_)
            | Block::Custom(_) => parts.push(block.tag().to_string()),
        }
    }
    if parts.is_empty() { "<empty>".into() } else { parts.join(" | ") }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use harness_core::Block;
    use harness_core::Content;
    use harness_core::Cx;
    use harness_core::DynTool;
    use harness_core::Harness;
    use harness_core::Message;
    use harness_core::NoopJournal;
    use harness_core::Role;
    use harness_core::ToolChoice;
    use harness_core::ToolUse;
    use harness_testing::PreservedThinking;
    use harness_testing::ScriptedProvider;
    use harness_testing::Step;
    use serde_json::json;

    use super::*;

    fn last_assistant_with_summary(summary: &str) -> Message {
        let mut content: Content = Vec::new();
        content.push(Block::text(format!("ok: {summary}")));
        content.push(Block::ToolUse(ToolUse {
            id: "t".into(),
            name: "finish_review".into(),
            input: json!({ "summary": summary }),
        }));
        Message::new(Role::Assistant, content)
    }

    #[test]
    fn extract_summary_picks_summary_field() {
        let msg = last_assistant_with_summary("hello");
        assert_eq!(extract_summary(&msg).as_deref(), Some("hello"));
    }

    #[test]
    fn extract_summary_returns_none_for_empty_string() {
        let msg = last_assistant_with_summary("   ");
        assert_eq!(extract_summary(&msg), None);
    }

    #[test]
    fn extract_summary_returns_none_when_finish_review_not_called() {
        let msg = Message::new(Role::Assistant, vec![Block::text("no tool call")]);
        assert_eq!(extract_summary(&msg), None);
    }

    #[test]
    fn describe_last_summarizes_text_and_tool_calls() {
        let msg = Message::new(
            Role::Assistant,
            vec![
                Block::text("thinking"),
                Block::ToolUse(ToolUse {
                    id: "t".into(),
                    name: "broadcast_message".into(),
                    input: json!({ "content": "hi" }),
                }),
            ],
        );
        let desc = describe_last(&msg);
        assert!(desc.contains("text: thinking"), "got: {desc}");
        assert!(desc.contains("broadcast_message"), "got: {desc}");
    }

    #[tokio::test]
    async fn review_tool_drives_two_round_conversation_and_returns_synthesis() {
        // Each agent runs in its own loop and calls finish_review
        // when done. With a script of two finish_review steps,
        // whichever agent calls complete() first gets the first
        // step. The synthesis joins both summaries.
        let combined = Arc::new(ScriptedProvider::new(vec![
            Step::tool_use("t", "finish_review", json!({ "summary": "summary 1" }))
                .text_before("summary 1"),
            Step::tool_use("t", "finish_review", json!({ "summary": "summary 2" }))
                .text_before("summary 2"),
        ]));
        let combined = Arc::new(PreservedThinking::new(combined));
        let tool = ReviewTool::new(combined, DEFAULT_REVIEW_SYSTEM_PROMPT);
        let harness = Harness::builder(Arc::new(NoopJournal)).build();
        let cx = Cx::for_test(&harness);
        let out =
            tool.invoke(json!({ "task": "design the review API" }), cx).await.expect("review call");
        let text = out.to_string();
        assert!(text.contains("summary 1"), "got: {text}");
        assert!(text.contains("summary 2"), "got: {text}");
        assert!(text.contains("--- Agent 1 ---"), "got: {text}");
        assert!(text.contains("--- Agent 2 ---"), "got: {text}");
        harness.shutdown().await;
    }

    /// Some models refuse a request that forces a tool.
    #[tokio::test]
    async fn a_reviewer_is_not_forced_to_use_a_tool() {
        let finish = Step::tool_use("f", "finish_review", json!({ "summary": "Fine." }));
        let provider = Arc::new(ScriptedProvider::new([finish.clone(), finish]));
        let tool = ReviewTool::new(provider.clone(), DEFAULT_REVIEW_SYSTEM_PROMPT);
        let harness = Harness::builder(Arc::new(NoopJournal)).build();
        tool.invoke(json!({ "task": "review it" }), Cx::for_test(&harness)).await.unwrap();
        harness.shutdown().await;
        for request in provider.requests() {
            assert_eq!(request.params.tool_choice, ToolChoice::Auto);
        }
    }

    #[tokio::test]
    async fn a_reviewer_stops_waiting_for_one_that_has_finished() {
        // The first reviewer to call the model finishes; the other asks it something and waits,
        // in turn after it has finished and while it is still at work.
        for (finishes_after, asks_after) in [(0, 100), (100, 0)] {
            let after = |ms| tokio::time::sleep(Duration::from_millis(ms));
            let finish =
                |summary| Step::tool_use("f", "finish_review", json!({ "summary": summary }));
            let ask = json!({ "content": "What do you think?", "wait_for_response": true });
            let provider = Arc::new(ScriptedProvider::new([
                finish("Looks fine.").after(after(finishes_after)),
                Step::tool_use("b", "broadcast_message", ask).after(after(asks_after)),
                finish("Fine here too."),
            ]));
            let checked = Arc::new(PreservedThinking::new(provider.clone()));
            let tool = ReviewTool::new(checked, DEFAULT_REVIEW_SYSTEM_PROMPT);
            let harness = Harness::builder(Arc::new(NoopJournal)).build();
            let review = tool.invoke(json!({ "task": "review it" }), Cx::for_test(&harness));
            let review = tokio::time::timeout(Duration::from_secs(10), review).await;
            harness.shutdown().await;
            let review = review.expect("the review hangs").unwrap().to_string();
            assert!(review.contains("Looks fine.") && review.contains("Fine here too."));
        }
    }

    #[tokio::test]
    async fn review_tool_validates_task_non_empty() {
        let provider = Arc::new(ScriptedProvider::new([]));
        let tool = ReviewTool::new(provider, DEFAULT_REVIEW_SYSTEM_PROMPT);
        let harness = Harness::builder(Arc::new(NoopJournal)).build();
        let cx = Cx::for_test(&harness);
        let err = tool
            .invoke(json!({ "task": "  " }), cx)
            .await
            .expect_err("empty task must be rejected");
        assert!(err.to_string().contains("non-empty"));
        harness.shutdown().await;
    }
}
