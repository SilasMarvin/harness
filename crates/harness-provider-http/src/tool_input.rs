use serde_json::Value;
use serde_json::json;

/// The input of a [`ToolUse`](harness_core::ToolUse) the model finished writing, from the JSON
/// text it wrote. Text that is not a JSON object is kept as a JSON string of that text, so the
/// model can be shown its mistake; no tool takes such an input. So is an object holding an integer
/// that neither an `i64` nor a `u64` holds, which a [`Value`] would round.
///
/// Not for a call that was cut off: a reply must hold none, as
/// [`Provider`](harness_core::Provider) says.
pub fn parse_tool_input(text: &str) -> Value {
    match serde_json::from_str(text) {
        Ok(input @ Value::Object(_)) if !holds_a_rounded_integer(text) => input,
        _ => Value::String(text.into()),
    }
}

/// Whether `json`, which is valid, holds an integer that parsing it rounds.
fn holds_a_rounded_integer(json: &str) -> bool {
    let is_rounded = |token: &str| {
        let digits = token.strip_prefix('-').unwrap_or(token);
        !digits.is_empty()
            && digits.bytes().all(|b| b.is_ascii_digit())
            && token.parse::<i64>().is_err()
            && token.parse::<u64>().is_err()
    };
    let mut rest = json;
    loop {
        let (outside, string) = rest.split_once('"').unwrap_or((rest, ""));
        let in_number = |c: char| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.');
        if outside.split(|c| !in_number(c)).any(is_rounded) {
            return true;
        }
        let mut escaped = false;
        let end = string.find(|c| {
            let ends = c == '"' && !escaped;
            escaped = c == '\\' && !escaped;
            ends
        });
        match end {
            Some(end) => rest = &string[end + 1..],
            None => return false,
        }
    }
}

/// `input` as the JSON object an API takes for a past call's arguments. An input that is not an
/// object, as [`parse_tool_input`] keeps text it cannot hold as one, becomes `{"raw_arguments":
/// "<its text>"}`.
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

    #[test]
    fn a_number_too_large_to_hold_is_not_changed() {
        for number in
            ["123456789012345678901234567890", "18446744073709551616", "-9223372036854775809"]
        {
            for written in [
                format!(r#"{{"id":{number}}}"#),
                format!(r#"{{"\"a\\": "\\\"", "b": [1, {{"c": [2,{number}]}}]}}"#),
            ] {
                let input = parse_tool_input(&written);
                let sent_back = tool_input_object(&input).to_string();
                assert!(sent_back.contains(number), "{input:?} is {sent_back}");
                assert_eq!(input, json!(written));
            }
        }
    }

    #[test]
    fn numbers_that_are_held_and_digits_in_text_leave_an_object() {
        for written in [
            r#"{"id":18446744073709551615,"least":-9223372036854775808,"zero":-0}"#,
            r#"{"long": 1234567890123456789012.5, "exponent": 1e30, "other": 1E+30}"#,
            r#"{"text": "123456789012345678901234567890", "123456789012345678901234567890": 1}"#,
            r#"{"quoted": "\\\" 123456789012345678901234567890 \"", "n": 1}"#,
        ] {
            let input = parse_tool_input(written);
            assert!(input.is_object(), "{written}");
        }
    }
}
