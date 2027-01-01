//! How deep JSON nests. Cloning, comparing, serializing or dropping a value recurses as deep as it
//! nests, and running out of stack aborts the process, so a value built in memory is checked with
//! [`fits`] or [`tool_value_fits`] before anything else is done with it, and one that does not fit
//! is taken apart with [`dismantle`] or [`dismantle_tool_value`] rather than dropped.

use std::any::Any;
use std::sync::Arc;

use serde::Serialize;
use serde_json::Value;

use crate::content::Block;
use crate::content::Content;
use crate::content::Message;
use crate::error::Error;
use crate::error::Result;
use crate::event_json::on_deep_stack;
use crate::event_json::serializes_within;
use crate::provider::ModelParams;
use crate::provider::ModelRequest;
use crate::tool::Part;
use crate::tool::ToolValue;

/// The deepest JSON taken from a tool, a model or a caller, which is the deepest `serde_json`
/// parses.
pub const MAX_DEPTH: usize = 127;

/// Whether `value` nests at most `levels` arrays and objects deep. Recurses no deeper than that.
pub fn fits(value: &Value, levels: usize) -> bool {
    match value {
        Value::Array(items) => levels > 0 && items.iter().all(|item| fits(item, levels - 1)),
        Value::Object(fields) => levels > 0 && fields.values().all(|field| fits(field, levels - 1)),
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => true,
    }
}

/// [`fits`] for the JSON a program receives `value` as ([`ToolValue::to_json`]).
pub fn tool_value_fits(value: &ToolValue, levels: usize) -> bool {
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
            Block::Text(_)
            | Block::Image(_)
            | Block::Document(_)
            | Block::Thinking(_)
            | Block::RedactedThinking(_) => true,
        }
}

/// Drop `value` without recursing, however deep it nests.
pub fn dismantle(value: Value) {
    let mut left = vec![value];
    while let Some(value) = left.pop() {
        match value {
            Value::Array(items) => left.extend(items),
            Value::Object(fields) => left.extend(fields.into_iter().map(|(_, field)| field)),
            Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {}
        }
    }
}

/// [`dismantle`] for all the JSON `value` holds.
pub fn dismantle_tool_value(value: ToolValue) {
    match value {
        ToolValue::Json(value) => dismantle(value),
        ToolValue::Block(block) => dismantle_content(vec![block]),
        ToolValue::Parts(parts) => {
            for part in parts {
                match part {
                    Part::Json(value) => dismantle(value),
                    Part::Block(block) => dismantle_content(vec![block]),
                }
            }
        }
    }
}

fn dismantle_content(content: Content) {
    let mut left = content;
    while let Some(block) = left.pop() {
        match block {
            Block::Json(json) => dismantle(json.value),
            Block::ToolUse(call) => dismantle(call.input),
            Block::Custom(custom) => dismantle(Value::Object(custom.into_data())),
            Block::ToolResult(result) => left.extend(result.content),
            Block::Text(_)
            | Block::Image(_)
            | Block::Document(_)
            | Block::Thinking(_)
            | Block::RedactedThinking(_) => {}
        }
    }
}

/// `value` as JSON. Fails if it does not serialize, or nests deeper than [`MAX_DEPTH`].
pub(crate) fn to_value(value: &(impl Serialize + ?Sized)) -> serde_json::Result<Value> {
    if !serializes_within(value, MAX_DEPTH)? {
        let why = format!("it nests more than {MAX_DEPTH} levels deep");
        return Err(<serde_json::Error as serde::ser::Error>::custom(why));
    }
    serde_json::to_value(value)
}

/// Drop `value`, whose JSON may nest too deep to drop here.
pub(crate) fn drop_deep<T: Send + 'static>(value: T) {
    let mut value = Some(value);
    if let Some(value) = (&mut value as &mut dyn Any).downcast_mut::<Option<Value>>() {
        if let Some(value) = value.take() {
            dismantle(value);
        }
    } else {
        // The type is a tool's own, so it cannot be taken apart. A thread with a large stack
        // drops what a stack can.
        let dropped = on_deep_stack(move || drop(value));
        drop(dropped);
    }
}

/// Whether the JSON each block of `content` holds nests at most [`MAX_DEPTH`] levels deep, and at
/// most `levels` with the tool results around it, which are two levels each.
fn content_fits(content: &[Block], levels: usize) -> bool {
    let most = levels.min(MAX_DEPTH);
    content.iter().all(|block| match block {
        Block::Json(json) => fits(&json.value, most),
        Block::ToolUse(call) => fits(&call.input, most),
        Block::Custom(custom) => {
            most > 0 && custom.data().values().all(|field| fits(field, most - 1))
        }
        Block::ToolResult(result) => levels > 1 && content_fits(&result.content, levels - 2),
        Block::Text(_)
        | Block::Image(_)
        | Block::Document(_)
        | Block::Thinking(_)
        | Block::RedactedThinking(_) => true,
    })
}

/// How deep the content of a message may nest: as deep as a tool's result can, and the result
/// block that then holds it.
const MAX_CONTENT_DEPTH: usize = MAX_DEPTH + 2;

/// `content`, unless it nests too deep to be kept, which fails naming it `what`.
pub(crate) fn checked_content(content: Content, what: &str) -> Result<Content> {
    if content_fits(&content, MAX_CONTENT_DEPTH) {
        return Ok(content);
    }
    dismantle_content(content);
    Err(too_deep(what))
}

/// [`checked_content`] for the content of `message`.
pub(crate) fn checked_message(message: Arc<Message>, what: &str) -> Result<Arc<Message>> {
    if content_fits(&message.content, MAX_CONTENT_DEPTH) {
        return Ok(message);
    }
    // A caller that kept a clone is left to drop it.
    if let Some(message) = Arc::into_inner(message) {
        dismantle_content(message.content);
    }
    Err(too_deep(what))
}

/// [`checked_message`] for each of `messages`.
pub(crate) fn checked_messages(
    messages: Vec<Arc<Message>>,
    what: &str,
) -> Result<Vec<Arc<Message>>> {
    let mut checked = Vec::with_capacity(messages.len());
    let mut refused = None;
    for message in messages {
        match checked_message(message, what) {
            Ok(message) => checked.push(message),
            Err(error) => refused = Some(error),
        }
    }
    match refused {
        Some(error) => Err(error),
        None => Ok(checked),
    }
}

/// `request`, unless JSON it brings nests too deep.
pub(crate) fn checked_request(mut request: ModelRequest) -> Result<ModelRequest> {
    let messages = checked_messages(std::mem::take(&mut request.messages), "the request");
    let schemas = request.tools.iter_mut().map(|tool| &mut tool.input_schema);
    let tools = keep_fitting(schemas, MAX_DEPTH, "the request");
    let params = checked_params(request.params, "the request")?;
    tools?;
    Ok(ModelRequest { messages: messages?, params, ..request })
}

/// `params`, unless JSON it holds nests too deep.
pub(crate) fn checked_params(mut params: ModelParams, what: &str) -> Result<ModelParams> {
    keep_fitting(params.extra.values_mut(), MAX_DEPTH - 1, what)?;
    Ok(params)
}

/// Dismantle each of `values` that nests more than `levels` deep, leaving `null`. Fails if one did.
pub(crate) fn keep_fitting<'a>(
    values: impl IntoIterator<Item = &'a mut Value>,
    levels: usize,
    what: &str,
) -> Result<()> {
    let mut kept = Ok(());
    for value in values {
        if !fits(value, levels) {
            dismantle(value.take());
            kept = Err(too_deep(what));
        }
    }
    kept
}

/// The error for `what`, which nests too deep.
pub(crate) fn too_deep(what: &str) -> Error {
    Error::Failed(format!("{what} nests more than {MAX_DEPTH} levels deep"))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::content::Json;
    use crate::content::ToolResult;

    fn nested(levels: usize) -> Value {
        (0..levels).fold(
            json!(1),
            |inner, i| if i % 2 == 0 { json!([inner]) } else { json!({"a": inner}) },
        )
    }

    /// As [`nested`], whose `json!` clones what it is given.
    fn deep(levels: usize) -> Value {
        (0..levels).fold(json!(1), |inner, _| Value::Array(vec![inner]))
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
    fn a_tool_value_is_as_deep_as_the_json_a_program_receives() {
        let json = || Block::Json(Json { value: nested(3) });
        let result = |content| {
            Block::ToolResult(ToolResult {
                id: "a".into(),
                content,
                is_error: false,
                error_kind: None,
            })
        };
        let values = [
            ToolValue::Json(nested(4)),
            ToolValue::Block(json()),
            ToolValue::Block(result(vec![Block::text("x"), json()])),
            ToolValue::Block(result(vec![result(vec![json()])])),
            ToolValue::Parts(vec![Part::Json(nested(2)), Part::Block(json())]),
        ];
        for value in values {
            let depth = (0..).find(|&levels| fits(&value.to_json(), levels)).unwrap();
            assert!(tool_value_fits(&value, depth), "{value:?}");
            assert!(!tool_value_fits(&value, depth - 1), "{value:?}");
        }
    }

    #[test]
    fn a_message_holds_whatever_a_provider_parses_or_a_tool_returns() {
        let result = |content| {
            Block::ToolResult(ToolResult {
                id: "a".into(),
                content,
                is_error: false,
                error_kind: None,
            })
        };
        let json = |levels| Block::Json(Json { value: deep(levels) });
        let results = |levels| (0..levels).fold(vec![Block::text("x")], |c, _| vec![result(c)]);
        let kept = |content| checked_content(content, "it").is_ok();
        assert!(kept(vec![json(MAX_DEPTH)]) && !kept(vec![json(MAX_DEPTH + 1)]));
        for value in [
            ToolValue::Json(deep(MAX_DEPTH)),
            ToolValue::Block(json(MAX_DEPTH - 1)),
            ToolValue::Block(results(MAX_DEPTH / 2).remove(0)),
        ] {
            assert!(tool_value_fits(&value, MAX_DEPTH));
            assert!(kept(vec![result(value.into_content())]));
        }
        assert!(!kept(results(MAX_DEPTH)));
    }

    #[test]
    fn a_value_far_too_deep_to_drop_is_dismantled() {
        dismantle(deep(1_000_000));
        dismantle(Value::Object([("a".to_string(), deep(1_000_000))].into_iter().collect()));
        let block = Block::Json(Json { value: deep(1_000_000) });
        dismantle_tool_value(ToolValue::Parts(vec![
            Part::Block(block),
            Part::Json(deep(1_000_000)),
        ]));
        let results = (0..100_000).fold(Vec::new(), |content, _| {
            vec![Block::ToolResult(ToolResult {
                id: "a".into(),
                content,
                is_error: false,
                error_kind: None,
            })]
        });
        assert!(checked_content(results, "it").is_err());
    }
}
