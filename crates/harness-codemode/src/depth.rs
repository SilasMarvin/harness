//! How deep the JSON a tool built in memory nests. Cloning, serializing or dropping a value
//! recurses as deep as it nests, and running out of stack aborts the process.

use harness_core::Block;
use harness_core::Part;
use harness_core::ToolValue;
use serde_json::Value;

/// The deepest JSON taken from a tool, which is the deepest `serde_json` parses.
pub(crate) const MAX_DEPTH: usize = 127;

/// Whether `value` nests at most `levels` arrays and objects deep. Recurses no deeper than that.
pub(crate) fn fits(value: &Value, levels: usize) -> bool {
    match value {
        Value::Array(items) => levels > 0 && items.iter().all(|item| fits(item, levels - 1)),
        Value::Object(fields) => levels > 0 && fields.values().all(|field| fits(field, levels - 1)),
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => true,
    }
}

/// [`fits`] for the JSON a program receives `value` as.
pub(crate) fn tool_value_fits(value: &ToolValue, levels: usize) -> bool {
    match value {
        ToolValue::Json(value) => fits(value, levels),
        ToolValue::Block(block) => block_fits(block, levels),
        ToolValue::Parts(parts) => {
            levels > 0
                && parts.iter().all(|part| match part {
                    Part::Json(value) => fits(value, levels - 1),
                    Part::Block(block) => block_fits(block, levels - 1),
                })
        }
    }
}

fn block_fits(block: &Block, levels: usize) -> bool {
    levels > 0
        && match block {
            Block::Json(json) => fits(&json.value, levels - 1),
            Block::ToolUse(call) => fits(&call.input, levels - 1),
            Block::Custom(custom) => custom.data().values().all(|field| fits(field, levels - 1)),
            // The block holds an array of blocks.
            Block::ToolResult(result) => {
                levels > 1 && result.content.iter().all(|block| block_fits(block, levels - 2))
            }
            Block::Text(_) | Block::Image(_) | Block::Thinking(_) | Block::RedactedThinking(_) => {
                true
            }
        }
}

#[cfg(test)]
mod tests {
    use harness_core::Json;
    use harness_core::ToolResult;
    use serde_json::json;

    use super::*;

    fn nested(levels: usize) -> Value {
        (0..levels).fold(
            json!(1),
            |inner, i| if i % 2 == 0 { json!([inner]) } else { json!({"a": inner}) },
        )
    }

    #[test]
    fn what_fits_is_what_serde_json_parses() {
        for levels in [0, 1, MAX_DEPTH, MAX_DEPTH + 1] {
            let value = nested(levels);
            let parses = serde_json::from_str::<Value>(&value.to_string()).is_ok();
            assert_eq!(parses, levels <= MAX_DEPTH);
            assert_eq!(fits(&value, MAX_DEPTH), parses);
        }
    }

    #[test]
    fn a_tool_value_is_as_deep_as_its_json() {
        let json = |levels| Block::Json(Json { value: nested(levels) });
        let result = |content| ToolResult { id: "a".into(), content, is_error: false };
        for value in [
            ToolValue::Json(nested(5)),
            ToolValue::Block(Block::text("x")),
            ToolValue::Block(json(4)),
            ToolValue::Parts(vec![Part::text("x"), Part::Json(nested(3)), Part::Block(json(3))]),
            ToolValue::Block(result(vec![result(vec![json(2)]).into()]).into()),
        ] {
            let depth = (0..).find(|&levels| fits(&value.to_json().unwrap(), levels)).unwrap();
            assert!(tool_value_fits(&value, depth) && !tool_value_fits(&value, depth - 1));
        }
    }

    #[test]
    fn a_value_deeper_than_the_stack_is_refused() {
        let mut value = json!([]);
        for _ in 0..1_000_000 {
            value = Value::Array(vec![value]);
        }
        let value = ToolValue::Json(value);
        assert!(!tool_value_fits(&value, MAX_DEPTH));
        std::mem::forget(value);
    }
}
