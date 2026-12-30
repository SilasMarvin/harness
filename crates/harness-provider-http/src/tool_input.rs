use serde_json::Value;
use serde_json::json;

/// The input of a [`ToolUse`](harness_core::ToolUse) the model finished writing, from the JSON
/// text it wrote. Text that is not a JSON object is kept as a JSON string of that text, so the
/// model can be shown its mistake; no tool takes such an input.
///
/// Not for a call that was cut off: a reply must hold none, as
/// [`Provider`](harness_core::Provider) says.
pub fn parse_tool_input(text: &str) -> Value {
    match serde_json::from_str(text) {
        Ok(input @ Value::Object(_)) => input,
        _ => Value::String(text.into()),
    }
}

/// `input` as the JSON object an API takes for a past call's arguments. An input that is not an
/// object, as [`parse_tool_input`] keeps invalid text, becomes `{"raw_arguments": "<its text>"}`.
pub fn tool_input_object(input: &Value) -> Value {
    match input {
        Value::Object(_) => input.clone(),
        Value::String(text) => json!({ "raw_arguments": text }),
        other => json!({ "raw_arguments": other.to_string() }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arguments_that_are_an_object_are_kept_as_one() {
        let input = parse_tool_input(r#" {"a": 1} "#);
        assert_eq!(input, json!({"a": 1}));
        assert_eq!(tool_input_object(&input), input);
    }

    #[test]
    fn any_other_arguments_are_kept_as_text_and_sent_in_an_object() {
        for text in ["", "{", "[1]", "null", "\"{}\"", "{} {}", "{\"a\":1e999}"] {
            let input = parse_tool_input(text);
            assert_eq!(input, json!(text));
            assert_eq!(tool_input_object(&input), json!({"raw_arguments": text}));
        }
        assert_eq!(tool_input_object(&json!([1])), json!({"raw_arguments": "[1]"}));
    }
}
