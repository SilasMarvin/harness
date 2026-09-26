//! `ToolCall` middleware: schema validation, approval, and output validation.

use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use async_trait::async_trait;
use harness_core::Agent;
use harness_core::Content;
use harness_core::Cx;
use harness_core::Harness;
use harness_core::Middleware;
use harness_core::Role;
use harness_core::Text;
use harness_core::Tool;
use harness_core::ToolCall;
use harness_core::ToolResult;
use harness_middleware::Approval;
use harness_middleware::Approver;
use harness_middleware::OutputValidator;
use harness_middleware::SchemaValidation;
use harness_middleware::ValidateOutput;
use harness_policies::Chat;
use harness_testing::EchoTool;
use harness_testing::ScriptedProvider;
use harness_testing::text_of;
use serde_json::Value;
use serde_json::json;

/// Runs one tool call named `name` with `input` through `mw`, then returns the text and error flag
/// of the tool result the model saw on its next call.
async fn run_one_call(
    tools: Vec<Arc<dyn Tool>>,
    mw: Arc<dyn Middleware<ToolCall>>,
    name: &str,
    input: Value,
) -> (String, bool) {
    let provider = ScriptedProvider::builder().tool_call("c1", name, input).text("done").build();
    let mut agent = Agent::new(provider.clone(), Arc::new(Chat)).layer_tool(mw);
    for tool in tools {
        agent = agent.tool(tool);
    }
    let harness = Harness::builder().build();
    let msg = harness.spawn(agent).prompt("go").execute().await.unwrap().join().await.unwrap();
    assert_eq!(msg.text(), "done");

    let requests = provider.requests();
    let tool_msg = requests[1].messages.last().unwrap();
    assert_eq!(tool_msg.role, Role::Tool);
    let result = tool_msg.content[0].as_any().downcast_ref::<ToolResult>().unwrap();
    (text_of(&result.content), result.is_error)
}

#[derive(Default)]
struct CountingTool {
    calls: AtomicUsize,
}

#[async_trait]
impl Tool for CountingTool {
    fn name(&self) -> &str {
        "count"
    }
    fn description(&self) -> &str {
        "Count how many times it is called."
    }
    fn schema(&self) -> Value {
        json!({"type": "object"})
    }
    async fn call(&self, _input: Value, _cx: Cx) -> harness_core::Result<Content> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(vec![Box::new(Text { text: "counted".into() })])
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn schema_validation_rejects_bad_input() {
    let (text, is_error) = run_one_call(
        vec![Arc::new(EchoTool)],
        Arc::new(SchemaValidation::new()),
        "echo",
        json!({}),
    )
    .await;
    assert!(is_error, "missing required field must be an error result, got: {text}");
    assert!(text.contains("invalid input for tool `echo`"), "got: {text}");
}

#[tokio::test(flavor = "multi_thread")]
async fn schema_validation_passes_valid_input() {
    let (text, is_error) = run_one_call(
        vec![Arc::new(EchoTool)],
        Arc::new(SchemaValidation::new()),
        "echo",
        json!({"text": "hi"}),
    )
    .await;
    assert!(!is_error);
    assert_eq!(text, "echoed: hi");
}

#[tokio::test(flavor = "multi_thread")]
async fn schema_validation_leaves_unknown_tools_to_the_terminal() {
    let (text, is_error) = run_one_call(
        vec![Arc::new(EchoTool)],
        Arc::new(SchemaValidation::new()),
        "ghost",
        json!({}),
    )
    .await;
    assert!(is_error);
    assert!(text.contains("unknown tool: ghost"), "got: {text}");
}

#[tokio::test(flavor = "multi_thread")]
async fn schema_validation_fails_calls_to_a_tool_with_an_invalid_schema() {
    struct BadSchema;
    #[async_trait]
    impl Tool for BadSchema {
        fn name(&self) -> &str {
            "bad"
        }
        fn description(&self) -> &str {
            "A tool whose schema is invalid."
        }
        fn schema(&self) -> Value {
            json!({"type": 42})
        }
        async fn call(&self, _input: Value, _cx: Cx) -> harness_core::Result<Content> {
            panic!("must not run");
        }
    }

    let (text, is_error) = run_one_call(
        vec![Arc::new(BadSchema)],
        Arc::new(SchemaValidation::new()),
        "bad",
        json!({}),
    )
    .await;
    assert!(is_error);
    assert!(text.contains("invalid schema"), "got: {text}");
}

struct AllowOnly(&'static str);

#[async_trait]
impl Approver for AllowOnly {
    async fn approve(&self, name: &str, _input: &Value) -> bool {
        name == self.0
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn approval_denial_is_an_error_and_skips_the_tool() {
    let tool = Arc::new(CountingTool::default());
    let (text, is_error) = run_one_call(
        vec![tool.clone()],
        Arc::new(Approval::new(Arc::new(AllowOnly("other")))),
        "count",
        json!({}),
    )
    .await;
    assert!(is_error);
    assert!(text.contains("approval denied"), "got: {text}");
    assert_eq!(tool.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn approval_grant_runs_the_tool() {
    let tool = Arc::new(CountingTool::default());
    let (text, is_error) = run_one_call(
        vec![tool.clone()],
        Arc::new(Approval::new(Arc::new(AllowOnly("count")))),
        "count",
        json!({}),
    )
    .await;
    assert!(!is_error);
    assert_eq!(text, "counted");
    assert_eq!(tool.calls.load(Ordering::SeqCst), 1);
}

struct RejectText(&'static str);

impl OutputValidator for RejectText {
    fn validate(&self, _name: &str, output: &Content) -> bool {
        text_of(output) != self.0
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn validate_output_rejection_is_an_error() {
    let (text, is_error) = run_one_call(
        vec![Arc::new(CountingTool::default())],
        Arc::new(ValidateOutput::new(Arc::new(RejectText("counted")))),
        "count",
        json!({}),
    )
    .await;
    assert!(is_error);
    assert!(text.contains("failed validation"), "got: {text}");
}

#[tokio::test(flavor = "multi_thread")]
async fn validate_output_passes_accepted_output() {
    let (text, is_error) = run_one_call(
        vec![Arc::new(CountingTool::default())],
        Arc::new(ValidateOutput::new(Arc::new(RejectText("something else")))),
        "count",
        json!({}),
    )
    .await;
    assert!(!is_error);
    assert_eq!(text, "counted");
}
