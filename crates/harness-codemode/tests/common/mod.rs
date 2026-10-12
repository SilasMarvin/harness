//! Reading code-tool results in tests.

#![allow(dead_code)]

use harness_core::Block;
use harness_core::Image;
use harness_core::Json;
use harness_core::Text;
use serde_json::Value;
use serde_json::json;

/// `content` as a script would receive it: one block as its value, any other number as an array.
pub fn value_of(content: &[Box<dyn Block>]) -> Value {
    fn value(block: &dyn Block) -> Value {
        let any = block.as_any();
        if let Some(text) = any.downcast_ref::<Text>() {
            Value::String(text.text.clone())
        } else if let Some(json) = any.downcast_ref::<Json>() {
            json.value.clone()
        } else if let Some(image) = any.downcast_ref::<Image>() {
            json!({"type": "image", "media_type": image.media_type, "data": image.data})
        } else {
            panic!("unexpected `{}` block", harness_core::block_type(block))
        }
    }
    match content {
        [block] => value(block.as_ref()),
        blocks => Value::Array(blocks.iter().map(|b| value(b.as_ref())).collect()),
    }
}

/// The text a provider shows the model for `content`: text as written, JSON as its text.
pub fn shown(content: &[Box<dyn Block>]) -> String {
    content
        .iter()
        .filter_map(|block| {
            let any = block.as_any();
            any.downcast_ref::<Text>()
                .map(|t| t.text.clone())
                .or_else(|| any.downcast_ref::<Json>().map(|j| j.value.to_string()))
        })
        .collect()
}

/// What a code tool's result shows after its header: the script's output and, if it failed, the
/// error after `Script error:`, which is all a result without output shows.
pub fn body(content: &[Box<dyn Block>]) -> String {
    let text = shown(content);
    let output = text.split_once("\nOutput:\n").map_or(text.as_str(), |(_, output)| output);
    output.strip_prefix("Script error:\n").unwrap_or(output).to_string()
}

/// What a code tool's script returned when it output nothing else: its result's body as JSON, or
/// as a string when it is not JSON. Any other tool's text is read the same way.
pub fn returned(content: &[Box<dyn Block>]) -> Value {
    let body = body(content);
    serde_json::from_str(&body).unwrap_or(Value::String(body))
}

/// One JSON block of `value`, as a tool returns it.
pub fn json(value: impl serde::Serialize) -> harness_core::Result<harness_core::Content> {
    Ok(harness_core::json_content(value).expect("serializable"))
}

/// The model tool use a nested call serves, or null for a call that answers the model itself.
pub fn parent(invoke: &harness_core::ToolInvoke) -> Value {
    if invoke.depth() == 0 { Value::Null } else { json!(invoke.cx.tool_use_id()) }
}
