//! `ToolCall` middleware: schema validation of input and output.

use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use async_trait::async_trait;
use harness_core::Agent;
use harness_core::Cx;
use harness_core::DynTool;
use harness_core::Harness;
use harness_core::NoopJournal;
use harness_core::Part;
use harness_core::Role;
use harness_core::ToolError;
use harness_core::ToolSpec;
use harness_core::ToolValue;
use harness_core::middleware::Middleware;
use harness_core::middleware::Next;
use harness_core::middleware::ToolCall;
use harness_core::middleware::ToolCallReq;
use harness_core::render_text;
use harness_middleware::SchemaValidation;
use harness_policies::Chat;
use harness_policies::OnMaxTokens;
use harness_policies::OnRefused;
use harness_policies::Turns;
use harness_testing::EchoTool;
use harness_testing::ScriptedProvider;
use harness_testing::Step;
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
    let provider =
        Arc::new(ScriptedProvider::new([Step::tool_use("c1", name, input), Step::text("done")]));
    let mut agent = Agent::new(provider.clone(), Arc::new(Chat::new(turns()))).layer_tool(mw);
    for tool in tools {
        agent = agent.tool(tool);
    }
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let msg = harness.spawn(agent).prompt("go").execute().await.unwrap().join().await.unwrap();
    assert_eq!(msg.text(), "done");
    last_result(&provider)
}

/// The text and error flag of the tool result the model saw on its second call.
fn last_result(provider: &ScriptedProvider) -> (String, bool) {
    let requests = provider.requests();
    let tool_msg = requests[1].messages.last().unwrap();
    assert_eq!(tool_msg.role, Role::Tool);
    let result = tool_msg.content[0].as_tool_result().unwrap();
    (render_text(&result.content), result.is_error)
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
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "declared".into(),
            description: "Return a fixed result.".into(),
            input_schema: json!({"type": "object"}),
        }
    }
    fn output_schema(&self) -> Value {
        json!({"type": "object", "required": ["n"], "properties": {"n": {"type": "integer"}}})
    }
    async fn invoke(&self, _input: Value, _cx: Cx) -> harness_core::Result<ToolValue, ToolError> {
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
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "screenshot".into(),
                description: "Return an image.".into(),
                input_schema: json!({"type": "object"}),
            }
        }
        fn output_schema(&self) -> Value {
            self.0.clone()
        }
        async fn invoke(
            &self,
            _input: Value,
            _cx: Cx,
        ) -> harness_core::Result<ToolValue, ToolError> {
            let image = harness_core::Image::new(harness_core::Source::Inline {
                media_type: "image/png".into(),
                data: "iVBORw0KGgo=".into(),
            });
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
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "bad_output".into(),
                description: "A tool whose output schema is invalid.".into(),
                input_schema: json!({"type": "object"}),
            }
        }
        fn output_schema(&self) -> Value {
            json!({"type": 42})
        }
        async fn invoke(
            &self,
            _input: Value,
            _cx: Cx,
        ) -> harness_core::Result<ToolValue, ToolError> {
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
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "bad".into(),
                description: "A tool whose schema is invalid.".into(),
                input_schema: json!({"type": "object", "properties": {"x": {"type": 42}}}),
            }
        }
        fn output_schema(&self) -> Value {
            json!({})
        }
        async fn invoke(
            &self,
            _input: Value,
            _cx: Cx,
        ) -> harness_core::Result<ToolValue, ToolError> {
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

/// Takes `{"name": string, "tags": [integer]}`.
struct Shaped;

#[async_trait]
impl DynTool for Shaped {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "shaped".into(),
            description: "Takes a name and integer tags.".into(),
            input_schema: json!({
                "type": "object",
                "required": ["name", "tags"],
                "properties": {
                    "name": {"type": "string"},
                    "tags": {"type": "array", "items": {"type": "integer"}},
                },
            }),
        }
    }
    fn output_schema(&self) -> Value {
        json!({})
    }
    async fn invoke(&self, _input: Value, _cx: Cx) -> harness_core::Result<ToolValue, ToolError> {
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

/// Takes `{"name": string, "note"?: string, "items"?: [{"id": integer, "label"?: string}]}`, the
/// item shape behind a `$ref`, and echoes its input.
struct Optional;

#[async_trait]
impl DynTool for Optional {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "optional".into(),
            description: "Takes a name and optional fields.".into(),
            input_schema: json!({
                "type": "object",
                "required": ["name"],
                "properties": {
                    "name": {"type": "string"},
                    "note": {"type": "string"},
                    "items": {"type": "array", "items": {"$ref": "#/$defs/Item"}},
                },
                "$defs": {"Item": {
                    "type": "object",
                    "required": ["id"],
                    "properties": {"id": {"type": "integer"}, "label": {"type": "string"}},
                }},
            }),
        }
    }
    fn output_schema(&self) -> Value {
        json!({})
    }
    async fn invoke(&self, input: Value, _cx: Cx) -> harness_core::Result<ToolValue, ToolError> {
        Ok(ToolValue::text(input.to_string()))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn schema_validation_reads_null_for_an_optional_property_as_absent() {
    let input = json!({"name": "a", "note": null, "items": [{"id": 1, "label": null}]});
    let (text, is_error) = run_one_call(
        vec![Arc::new(Optional)],
        Arc::new(SchemaValidation::new()),
        "optional",
        input.clone(),
    )
    .await;
    assert!(!is_error, "got: {text}");
    assert_eq!(serde_json::from_str::<Value>(&text).unwrap(), input);

    for input in [json!({"name": null}), json!({"name": "a", "items": [{"id": null}]})] {
        let (text, is_error) = run_one_call(
            vec![Arc::new(Optional)],
            Arc::new(SchemaValidation::new()),
            "optional",
            input,
        )
        .await;
        assert!(is_error, "a null for a required property is still invalid, got: {text}");
    }
}

/// Returns its input nested `.0` arrays deep.
struct Nests(usize);

#[async_trait]
impl DynTool for Nests {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "nests".into(),
            description: "Nests.".into(),
            input_schema: json!({"type": "object"}),
        }
    }
    fn output_schema(&self) -> Value {
        json!({})
    }
    async fn invoke(&self, input: Value, _: Cx) -> harness_core::Result<ToolValue, ToolError> {
        Ok(ToolValue::Json((0..self.0).fold(input, |inner, _| Value::Array(vec![inner]))))
    }
}

fn nested(value: Value, levels: usize) -> Value {
    (0..levels).fold(value, |inner, _| Value::Array(vec![inner]))
}

/// Nests the property `a` of its input and the result `.0` and `.1` arrays deeper.
struct Deepen(usize, usize);

#[async_trait]
impl Middleware<ToolCall> for Deepen {
    async fn handle(
        &self,
        mut req: ToolCallReq,
        next: Next<ToolCall>,
    ) -> harness_core::Result<ToolValue, ToolError> {
        let input = req.input["a"].take();
        req.input["a"] = nested(input, self.0);
        match next.run(req).await? {
            ToolValue::Json(value) => Ok(ToolValue::Json(nested(value, self.1))),
            value => Ok(value),
        }
    }
}

/// 127 levels is the most `serde_json` parses. Core refuses a tool's own input and result that nest
/// deeper, so another middleware makes these.
#[tokio::test(flavor = "multi_thread")]
async fn schema_validation_refuses_json_nested_too_deep() {
    for (input, result, expected) in [
        (125, 0, None),
        (126, 0, Some("invalid input for tool `nests`:\n- /: it nests more than 127 levels deep")),
        (1_000_000, 0, Some("- /: it nests more than 127 levels deep")),
        (0, 125, None),
        (0, 126, Some("its result nests more than 127 levels deep")),
        (0, 1_000_000, Some("its result nests more than 127 levels deep")),
    ] {
        let provider = Arc::new(ScriptedProvider::new([
            Step::tool_use("c1", "nests", json!({"a": []})),
            Step::text("done"),
        ]));
        let harness = Harness::builder(Arc::new(NoopJournal)).build();
        let agent = Agent::new(provider.clone(), Arc::new(Chat::new(turns())))
            .tool(Arc::new(Nests(0)))
            .layer_tool(Arc::new(Deepen(input, 0)))
            .layer_tool(Arc::new(SchemaValidation::new()))
            .layer_tool(Arc::new(Deepen(0, result)));
        harness.spawn(agent).prompt("go").execute().await.unwrap().join().await.unwrap();
        let (text, is_error) = last_result(&provider);
        assert_eq!(is_error, expected.is_some(), "{text}");
        assert!(text.contains(expected.unwrap_or("[")), "{text}");
        harness.shutdown().await;
    }
}

/// Declares the input schema `{"properties": {}}`, which has no root `type`.
struct Untyped;

#[async_trait]
impl DynTool for Untyped {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "untyped".into(),
            description: "Takes anything its schema allows.".into(),
            input_schema: json!({"properties": {}}),
        }
    }
    fn output_schema(&self) -> Value {
        json!({})
    }
    async fn invoke(&self, _input: Value, _cx: Cx) -> harness_core::Result<ToolValue, ToolError> {
        Ok(ToolValue::text("ran"))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn schema_validation_checks_the_schema_the_model_is_shown() {
    let (text, is_error) = run_one_call(
        vec![Arc::new(Untyped)],
        Arc::new(SchemaValidation::new()),
        "untyped",
        json!(5),
    )
    .await;
    assert!(is_error, "the set gives the schema `\"type\": \"object\"`, got: {text}");
    assert!(text.contains("- /: 5 is not of type \"object\""), "got: {text}");
}

/// Named `counted`, returning `{"n": 1}`, with the output schema it is given.
struct Counted(Value);

#[async_trait]
impl DynTool for Counted {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "counted".into(),
            description: "Return a count.".into(),
            input_schema: json!({"type": "object"}),
        }
    }
    fn output_schema(&self) -> Value {
        self.0.clone()
    }
    async fn invoke(&self, _input: Value, _cx: Cx) -> harness_core::Result<ToolValue, ToolError> {
        Ok(ToolValue::Json(json!({"n": 1})))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn one_validator_checks_each_tool_against_its_own_output_schema() {
    let schema = |kind: &str| json!({"type": "object", "properties": {"n": {"type": kind}}});
    let integer: Arc<dyn DynTool> = Arc::new(Counted(schema("integer")));
    let string: Arc<dyn DynTool> = Arc::new(Counted(schema("string")));
    let mw: Arc<dyn Middleware<ToolCall>> = Arc::new(SchemaValidation::new());
    for (tool, fails) in [(&integer, false), (&string, true), (&integer, false), (&string, true)] {
        let (text, is_error) =
            run_one_call(vec![tool.clone()], mw.clone(), "counted", json!({})).await;
        assert_eq!(is_error, fails, "got: {text}");
    }
}

fn turns() -> Turns {
    Turns {
        on_max_tokens: OnMaxTokens::Fail,
        max_turns: None,
        on_refused: OnRefused::Fail,
        max_tool_concurrency: NonZeroUsize::new(16).unwrap(),
    }
}
