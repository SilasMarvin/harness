//! The TypeScript a code tool describes its tools with.

use std::sync::Arc;

use harness_core::DynTool;
use serde_json::Value;

fn schema_type(schema: &Value) -> String {
    if let Some(choices) = schema["anyOf"].as_array().or(schema["oneOf"].as_array()) {
        return choices.iter().map(schema_type).collect::<Vec<_>>().join(" | ");
    }
    if let Some(value) = schema.get("const") {
        return value.to_string();
    }
    if let Some(choices) = schema["enum"].as_array() {
        return choices.iter().map(Value::to_string).collect::<Vec<_>>().join(" | ");
    }
    if schema.get("$ref").is_some() || schema.get("allOf").is_some() {
        return "unknown".into();
    }
    if let Some(types) = schema["type"].as_array() {
        let each = |kind: &Value| {
            let mut one = schema.clone();
            one["type"] = kind.clone();
            schema_type(&one)
        };
        return types.iter().map(each).collect::<Vec<_>>().join(" | ");
    }
    match schema["type"].as_str() {
        Some("string") => "string".into(),
        Some("integer" | "number") => "number".into(),
        Some("boolean") => "boolean".into(),
        Some("null") => "null".into(),
        Some("array") => format!("Array<{}>", schema_type(&schema["items"])),
        Some("object") => {
            let Some(properties) = schema["properties"].as_object() else {
                return "Record<string, unknown>".into();
            };
            let fields = properties
                .iter()
                .map(|(name, property)| {
                    let required = schema["required"]
                        .as_array()
                        .is_some_and(|names| names.iter().any(|n| n == name));
                    format!(
                        "{}{}{}: {}",
                        property["description"].as_str().map(doc_comment).unwrap_or_default(),
                        serde_json::to_string(name).unwrap_or_default(),
                        if required { "" } else { "?" },
                        schema_type(property)
                    )
                })
                .collect::<Vec<_>>()
                .join("; ");
            format!("{{ {fields} }}")
        }
        _ => "unknown".into(),
    }
}
/// TypeScript declarations of `tools` for the model, with each tool's description and full
/// schemas, since the types alone drop constraints.
pub(crate) fn declarations(tools: &[Arc<dyn DynTool>]) -> String {
    let mut result = "type NativeImage = { type: \"image\"; media_type: string; data: string };\ndeclare const tools: {\n".to_string();
    for tool in tools {
        let (schema, output_schema) = (tool.schema(), tool.output_schema());
        let output = output_schema
            .as_ref()
            .map(schema_type)
            .unwrap_or("unknown /* one value, or an array of several; no output schema */".into());
        result.push_str(&format!("  // Input JSON Schema: {schema}\n"));
        if let Some(schema) = &output_schema {
            result.push_str(&format!("  // Output JSON Schema: {schema}\n"));
        }
        result.push_str(&format!(
            "  {}\n  {}(args: {}): Promise<{}>;\n",
            doc_comment(tool.description()).trim_end(),
            serde_json::to_string(tool.name()).unwrap(),
            schema_type(&schema),
            output
        ));
    }
    result.push_str("};\ndeclare function callTool(name: string, args: unknown): Promise<unknown>;\ndeclare function text(value: unknown): void;\ndeclare function image(result: NativeImage): void;\n");
    result
}
fn doc_comment(description: &str) -> String {
    format!(
        "/** {} */ ",
        description.split_whitespace().collect::<Vec<_>>().join(" ").replace("*/", "* /")
    )
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use async_trait::async_trait;
    use harness_core::Content;
    use harness_core::Cx;
    use harness_core::DynTool;
    use serde_json::Value;
    use serde_json::json;

    use super::declarations;
    use super::schema_type;

    #[test]
    fn type_lists_and_one_of_become_unions() {
        assert_eq!(schema_type(&json!({"type": ["integer", "null"]})), "number | null");
        let either = json!({"oneOf": [{"const": "a"}, {"type": "object", "properties": {"n": {"type": "integer"}}, "required": ["n"]}]});
        assert_eq!(schema_type(&either), r#""a" | { "n": number }"#);
    }

    #[test]
    fn declarations_retain_tool_and_nested_property_documentation() {
        struct Documented;
        #[async_trait]
        impl DynTool for Documented {
            fn name(&self) -> &str {
                "documented"
            }
            fn description(&self) -> &str {
                "Look up a local fixture. */ Safe comment"
            }
            fn schema(&self) -> Value {
                json!({"type":"object","required":["query"],"properties":{"query":{"type":"object","description":"Query options","properties":{"label":{"type":"string","description":"The fixture label"}}}}})
            }
            fn output_schema(&self) -> Option<Value> {
                Some(json!({"type":"array","items":{"type":"integer"}}))
            }
            async fn call(&self, _: Value, _: Cx) -> harness_core::Result<Content> {
                unreachable!()
            }
        }
        let actual = declarations(&[Arc::new(Documented)]);
        assert!(actual.contains("Look up a local fixture. * / Safe comment"));
        assert!(actual.contains("/** Query options */"));
        assert!(actual.contains("/** The fixture label */"));
        assert!(actual.contains("Promise<Array<number>>"));
    }
}
