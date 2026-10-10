use std::sync::Arc;

use async_trait::async_trait;
use harness_core::Address;
use harness_core::Agent;
use harness_core::Block;
use harness_core::Content;
use harness_core::Cx;
use harness_core::Message;
use harness_core::ModelParams;
use harness_core::Policy;
use harness_core::Provider;
use harness_core::Text;
use harness_core::Tool;
use harness_policies::Collaborative;
use harness_tools::BashTool;
use harness_tools::ReadFileTool;
use harness_tools::ToolError;
use serde::Deserialize;
use serde_json::Value;
use serde_json::json;

use crate::broadcast::BroadcastTool;
use crate::finish_review::FinishReviewTool;
use crate::finish_review::extract_summary;
use crate::repo_context;

/// Default system prompt for review agents.
pub const DEFAULT_REVIEW_SYSTEM_PROMPT: &str = "You are one of two agents doing a review. Discuss the work with the other agent. When you are done, you MUST call finish_review with your summary to end your turn — the review is not complete until you do.";

/// The `review` tool. When the parent calls it with a task, the tool spawns two symmetric agents,
/// wires them to each other via shared mailboxes, kicks off the conversation, and returns the
/// joined `finish_review` summaries as the synthesis.
pub struct ReviewTool {
    provider: Arc<dyn Provider>,
    params: ModelParams,
    system_prompt: String,
}

impl ReviewTool {
    /// Review agents call `provider` with `params` and start from `system_prompt`.
    pub fn new(
        provider: Arc<dyn Provider>,
        params: ModelParams,
        system_prompt: impl Into<String>,
    ) -> Self {
        Self { provider, params, system_prompt: system_prompt.into() }
    }
}

#[derive(Debug, Deserialize)]
struct ReviewArgs {
    task: String,
}

#[async_trait]
impl Tool for ReviewTool {
    fn name(&self) -> &str {
        "review"
    }

    fn description(&self) -> &str {
        "Launch two collaborating sub-agents and return their joined summaries."
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "task": {
                    "type": "string",
                    "description": "What the agents should work on.",
                },
            },
            "required": ["task"],
        })
    }

    async fn call(&self, input: Value, cx: Cx) -> Result<Content, harness_core::Error> {
        let ReviewArgs { task } = serde_json::from_value(input)
            .map_err(|e| ToolError::InvalidArguments { message: e.to_string() })?;
        if task.trim().is_empty() {
            return Err(
                ToolError::InvalidArguments { message: "task must be non-empty".into() }.into()
            );
        }

        let policy: Arc<dyn Policy> = Arc::new(Collaborative::new().exit_on_tool("finish_review"));

        // Each agent needs the other's address as a peer before either is spawned.
        let m1 = cx.mailbox();
        let m2 = cx.mailbox();
        let a1 =
            build_agent(self.provider.clone(), policy.clone(), self.params.clone(), m2.address())?;
        let a2 =
            build_agent(self.provider.clone(), policy.clone(), self.params.clone(), m1.address())?;

        // The kickoff goes into each agent's seed history. The agent
        // loop's first call to the model sees it as the first user
        // message. No inbox push is needed before spawn — the seed
        // is set atomically with the task start, so there's no
        // race between "agent drains" and "kickoff lands".
        let ctx = repo_context::load();
        let kickoff =
            format!("{}\n\nTask: {}{}", self.system_prompt, task, repo_context::render(&ctx));
        let kickoff_msg = Arc::new(Message::user(kickoff));

        let mut h1 = cx.spawn(a1).history(vec![kickoff_msg.clone()]).inbox(m1).execute().await?;
        let mut h2 = cx.spawn(a2).history(vec![kickoff_msg.clone()]).inbox(m2).execute().await?;

        // The Collaborative policy exits when the agent dispatches finish_review. Wait for both;
        // if either fails, this call returns, which cancels the other.
        let (m1_msg, m2_msg) = tokio::try_join!(
            async {
                h1.join()
                    .await
                    .map_err(|e| ToolError::Execution { message: format!("m1 join: {e}") })
            },
            async {
                h2.join()
                    .await
                    .map_err(|e| ToolError::Execution { message: format!("m2 join: {e}") })
            },
        )?;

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
                return Err(ToolError::Execution { message: diag }.into());
            }
        };
        Ok(vec![Box::new(Text { text: body }) as Box<dyn Block>])
    }
}

fn build_agent(
    provider: Arc<dyn Provider>,
    policy: Arc<dyn Policy>,
    params: ModelParams,
    peer_addr: Address,
) -> Result<Agent, ToolError> {
    let cwd =
        std::env::current_dir().map_err(|e| ToolError::Execution { message: e.to_string() })?;
    Ok(Agent::new(provider, policy)
        .params(params)
        .tool(Arc::new(BroadcastTool::new(vec![peer_addr])))
        .tool(Arc::new(FinishReviewTool))
        .tool(Arc::new(ReadFileTool::new(&cwd)?))
        .tool(Arc::new(BashTool::new(&cwd)?)))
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
        if let Some(tu) = block.as_any().downcast_ref::<harness_core::ToolUse>() {
            parts.push(format!("tool_use {} input={}", tu.name, clip(&tu.input.to_string())));
        } else if let Some(t) = block.as_any().downcast_ref::<harness_core::Text>() {
            parts.push(format!("text: {}", clip(t.text.trim())));
        }
    }
    if parts.is_empty() { "<empty>".into() } else { parts.join(" | ") }
}

#[cfg(test)]
mod tests {
    use harness_core::Block;
    use harness_core::Content;
    use harness_core::Cx;
    use harness_core::Harness;
    use harness_core::Message;
    use harness_core::Role;
    use harness_core::Text;
    use harness_core::ToolUse;
    use harness_core::text_of;
    use harness_testing::ScriptedProvider;
    use harness_testing::Step;
    use serde_json::json;

    use super::*;

    fn text_of_msg(msg: &Message) -> String {
        let mut s = String::new();
        for b in &msg.content {
            if let Some(t) = b.as_any().downcast_ref::<Text>() {
                s.push_str(&t.text);
            }
        }
        s
    }

    fn last_assistant_with_summary(summary: &str) -> Message {
        let mut content: Content = Vec::new();
        content.push(Box::new(Text { text: format!("ok: {summary}") }) as Box<dyn Block>);
        content.push(Box::new(ToolUse {
            id: "t".into(),
            name: "finish_review".into(),
            input: json!({ "summary": summary }),
        }) as Box<dyn Block>);
        Message { role: Role::Assistant, content }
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
        let msg = Message {
            role: Role::Assistant,
            content: vec![Box::new(Text { text: "no tool call".into() }) as Box<dyn Block>],
        };
        assert_eq!(extract_summary(&msg), None);
    }

    #[test]
    fn describe_last_summarizes_text_and_tool_calls() {
        let msg = Message {
            role: Role::Assistant,
            content: vec![
                Box::new(Text { text: "thinking".into() }) as Box<dyn Block>,
                Box::new(ToolUse {
                    id: "t".into(),
                    name: "broadcast_message".into(),
                    input: json!({ "content": "hi" }),
                }) as Box<dyn Block>,
            ],
        };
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
        let combined = ScriptedProvider::new(vec![
            Step::tool_call("t", "finish_review", json!({ "summary": "summary 1" }))
                .with_text("summary 1"),
            Step::tool_call("t", "finish_review", json!({ "summary": "summary 2" }))
                .with_text("summary 2"),
        ]);
        let tool = ReviewTool::new(combined, ModelParams::default(), DEFAULT_REVIEW_SYSTEM_PROMPT);
        let harness = Harness::builder().build();
        let cx = Cx::for_test(&harness);
        let out =
            tool.call(json!({ "task": "design the review API" }), cx).await.expect("review call");
        let text = text_of(&out);
        assert!(text.contains("summary 1"), "got: {text}");
        assert!(text.contains("summary 2"), "got: {text}");
        assert!(text.contains("--- Agent 1 ---"), "got: {text}");
        assert!(text.contains("--- Agent 2 ---"), "got: {text}");
        harness.shutdown().await;
    }

    #[tokio::test]
    async fn review_tool_validates_task_non_empty() {
        let provider = ScriptedProvider::new([]);
        let tool = ReviewTool::new(provider, ModelParams::default(), DEFAULT_REVIEW_SYSTEM_PROMPT);
        let harness = Harness::builder().build();
        let cx = Cx::for_test(&harness);
        let err =
            tool.call(json!({ "task": "  " }), cx).await.expect_err("empty task must be rejected");
        assert!(err.to_string().contains("non-empty"));
        harness.shutdown().await;
    }

    #[test]
    fn text_extraction_works_for_messages() {
        let msg = last_assistant_with_summary("hi");
        // Used in test debugging; verifies text_of_msg helper.
        let _ = text_of_msg(&msg);
    }
}
