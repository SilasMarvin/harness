//! `ToolCall` middleware: schema validation, approval, and output validation.

use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use async_trait::async_trait;
use harness_core::Agent;
use harness_core::Cx;
use harness_core::DynTool;
use harness_core::Harness;
use harness_core::Middleware;
use harness_core::Part;
use harness_core::Role;
use harness_core::ToolCall;
use harness_core::ToolError;
use harness_core::ToolInvoke;
use harness_core::ToolResult;
use harness_core::ToolValue;
use harness_core::render_text;
use harness_middleware::Approval;
use harness_middleware::Approver;
use harness_middleware::OutputValidator;
use harness_middleware::SchemaValidation;
use harness_middleware::ValidateOutput;
use harness_policies::Chat;
use harness_testing::EchoTool;
use harness_testing::ScriptedProvider;
use serde_json::Value;
use serde_json::json;

/// Runs one tool call named `name` with `input` through `mw`, then returns the text and error flag
/// of the tool result the model saw on its next call.
async fn run_one_call(
    tools: Vec<Arc<dyn DynTool>>,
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
    (render_text(&result.content), result.is_error)
}

#[derive(Default)]
struct CountingTool {
    calls: AtomicUsize,
}

#[async_trait]
impl DynTool for CountingTool {
    fn name(&self) -> &str {
        "count"
    }
    fn description(&self) -> &str {
        "Count how many times it is called."
    }
    fn schema(&self) -> Value {
        json!({"type": "object"})
    }
    fn output_schema(&self) -> Value {
        json!({})
    }
    async fn call(&self, _input: Value, _cx: Cx) -> harness_core::Result<ToolValue, ToolError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(ToolValue::text("counted"))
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

/// Returns the value its function makes, declaring an object with an integer `n`.
struct Declared(fn() -> ToolValue);

#[async_trait]
impl DynTool for Declared {
    fn name(&self) -> &str {
        "declared"
    }
    fn description(&self) -> &str {
        "Return a fixed result."
    }
    fn schema(&self) -> Value {
        json!({"type": "object"})
    }
    fn output_schema(&self) -> Value {
        json!({"type": "object", "required": ["n"], "properties": {"n": {"type": "integer"}}})
    }
    async fn call(&self, _input: Value, _cx: Cx) -> harness_core::Result<ToolValue, ToolError> {
        Ok((self.0)())
    }
}

/// A result for `Declared` to return, and the error it should cause, if any.
type Case = (fn() -> ToolValue, Option<&'static str>);

#[tokio::test(flavor = "multi_thread")]
async fn schema_validation_checks_a_declared_output() {
    let cases: [Case; 4] = [
        (|| ToolValue::Json(json!({"n": 1})), None),
        (|| ToolValue::Json(json!({"n": "one"})), Some("does not match its output schema")),
        // A string is checked as a string, which is not the declared object.
        (|| ToolValue::text(r#"{"n": 1}"#), Some("does not match its output schema")),
        // A list is checked as an array.
        (
            || ToolValue::Parts(vec![Part::Json(json!({"n": 1})), Part::Json(json!({"n": 2}))]),
            Some("does not match its output schema"),
        ),
    ];
    for (content, error) in cases {
        let (text, is_error) = run_one_call(
            vec![Arc::new(Declared(content))],
            Arc::new(SchemaValidation::new()),
            "declared",
            json!({}),
        )
        .await;
        match error {
            None => assert!(!is_error, "got: {text}"),
            Some(error) => assert!(is_error && text.contains(error), "got: {text}"),
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn schema_validation_checks_an_image_as_its_json() {
    struct Screenshot(Value);
    #[async_trait]
    impl DynTool for Screenshot {
        fn name(&self) -> &str {
            "screenshot"
        }
        fn description(&self) -> &str {
            "Return an image."
        }
        fn schema(&self) -> Value {
            json!({"type": "object"})
        }
        fn output_schema(&self) -> Value {
            self.0.clone()
        }
        async fn call(&self, _input: Value, _cx: Cx) -> harness_core::Result<ToolValue, ToolError> {
            let image =
                harness_core::Image { media_type: "image/png".into(), data: "iVBORw0KGgo=".into() };
            Ok(image.into())
        }
    }
    let declared = <harness_core::Image as harness_core::ToolOutput>::schema();
    let jpeg_only =
        json!({"type": "object", "properties": {"media_type": {"const": "image/jpeg"}}});
    for (schema, error) in [(declared, None), (jpeg_only, Some("does not match its output schema"))]
    {
        let (text, is_error) = run_one_call(
            vec![Arc::new(Screenshot(schema))],
            Arc::new(SchemaValidation::new()),
            "screenshot",
            json!({}),
        )
        .await;
        match error {
            None => assert!(!is_error, "got: {text}"),
            Some(error) => assert!(is_error && text.contains(error), "got: {text}"),
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_invalid_output_schema_fails_the_call_before_the_tool_runs() {
    #[derive(Default)]
    struct BadOutput(AtomicUsize);
    #[async_trait]
    impl DynTool for BadOutput {
        fn name(&self) -> &str {
            "bad_output"
        }
        fn description(&self) -> &str {
            "A tool whose output schema is invalid."
        }
        fn schema(&self) -> Value {
            json!({"type": "object"})
        }
        fn output_schema(&self) -> Value {
            json!({"type": 42})
        }
        async fn call(&self, _input: Value, _cx: Cx) -> harness_core::Result<ToolValue, ToolError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(ToolValue::text("ran"))
        }
    }

    let tool = Arc::new(BadOutput::default());
    let (text, is_error) = run_one_call(
        vec![tool.clone()],
        Arc::new(SchemaValidation::new()),
        "bad_output",
        json!({}),
    )
    .await;
    assert!(is_error && text.contains("invalid output schema"), "got: {text}");
    assert_eq!(tool.0.load(Ordering::SeqCst), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn schema_validation_fails_calls_to_a_tool_with_an_invalid_schema() {
    struct BadSchema;
    #[async_trait]
    impl DynTool for BadSchema {
        fn name(&self) -> &str {
            "bad"
        }
        fn description(&self) -> &str {
            "A tool whose schema is invalid."
        }
        fn schema(&self) -> Value {
            json!({"type": "object", "properties": {"x": {"type": 42}}})
        }
        fn output_schema(&self) -> Value {
            json!({})
        }
        async fn call(&self, _input: Value, _cx: Cx) -> harness_core::Result<ToolValue, ToolError> {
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
    assert!(text.contains("invalid input schema"), "got: {text}");
}

struct AllowOnly(&'static str);

#[async_trait]
impl Approver for AllowOnly {
    async fn approve(&self, invoke: &ToolInvoke) -> Result<(), String> {
        if invoke.name == self.0 { Ok(()) } else { Err(format!("only `{}` may run", self.0)) }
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
    assert_eq!(text, "approval denied for tool `count`: only `other` may run");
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

#[async_trait::async_trait]
impl OutputValidator for RejectText {
    async fn validate(
        &self,
        _invoke: &harness_core::ToolInvoke,
        output: &ToolValue,
    ) -> Result<(), String> {
        if output.to_string() == self.0 { Err(format!("output was {:?}", self.0)) } else { Ok(()) }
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

/// Takes `{"name": string, "tags": [integer]}`.
struct Shaped;

#[async_trait]
impl DynTool for Shaped {
    fn name(&self) -> &str {
        "shaped"
    }
    fn description(&self) -> &str {
        "Takes a name and integer tags."
    }
    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "required": ["name", "tags"],
            "properties": {
                "name": {"type": "string"},
                "tags": {"type": "array", "items": {"type": "integer"}},
            },
        })
    }
    fn output_schema(&self) -> Value {
        json!({})
    }
    async fn call(&self, _input: Value, _cx: Cx) -> harness_core::Result<ToolValue, ToolError> {
        Ok(ToolValue::Parts(Vec::new()))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn schema_validation_reports_every_violation_with_its_path() {
    let (text, is_error) = run_one_call(
        vec![Arc::new(Shaped)],
        Arc::new(SchemaValidation::new()),
        "shaped",
        json!({"tags": [1, "two", 3, "four"]}),
    )
    .await;
    assert!(is_error);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines[0], "invalid input for tool `shaped`:");
    assert_eq!(lines.len(), 4, "got: {text}");
    assert!(lines[1..].iter().any(|l| l.starts_with("- /: ") && l.contains("name")), "{text}");
    assert!(lines[1..].iter().any(|l| l.starts_with("- /tags/1: ")), "{text}");
    assert!(lines[1..].iter().any(|l| l.starts_with("- /tags/3: ")), "{text}");
}
