use std::any::Any;

use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use serde::de::Error as _;
use serde_json::Map;
use serde_json::Value;

use crate::event::intern;

/// The content of a message or tool result: an ordered list of blocks.
pub type Content = Vec<Box<dyn Block>>;

/// Deep-clone `content` through each block's [`Block::clone_box`].
pub fn clone_content(content: &[Box<dyn Block>]) -> Vec<Box<dyn Block>> {
    content.iter().map(|b| b.clone_box()).collect()
}

/// Content holding one [`Text`] block.
pub fn text_content(text: impl Into<String>) -> Content {
    vec![Box::new(Text { text: text.into() })]
}

/// Canonical JSON content from a serializable Rust value.
pub fn json_content(value: impl Serialize) -> crate::Result<Content> {
    let value = serde_json::to_value(value).map_err(|e| crate::Error::Tool(e.to_string()))?;
    Ok(vec![Box::new(Json { value })])
}

/// A single block projects directly; zero or multiple blocks project to an ordered array.
pub fn programmatic_value(content: &[Box<dyn Block>]) -> crate::Result<Value> {
    match content {
        [block] => block.to_json(),
        blocks => blocks
            .iter()
            .map(|block| block.to_json())
            .collect::<crate::Result<Vec<_>>>()
            .map(Value::Array),
    }
}

/// Derive provider display blocks without changing canonical content.
pub fn model_content(content: &[Box<dyn Block>]) -> crate::Result<Content> {
    let mut out = Vec::new();
    for block in content {
        out.extend(block.to_model_content()?);
    }
    Ok(out)
}

/// The concatenated text of `content`'s [`Text`] blocks.
pub fn text_of(content: &[Box<dyn Block>]) -> String {
    let mut out = String::new();
    for block in content {
        if let Some(t) = block.as_any().downcast_ref::<Text>() {
            out.push_str(&t.text);
        }
    }
    out
}

/// Deserializes [`Content`], reading a block whose `type` is not registered as an
/// [`UnknownBlock`]. Message and tool-result content use it; use it with
/// `#[serde(deserialize_with = "harness_core::deserialize_content")]` on the `Content` of a custom
/// block or event, so blocks nested in it are read the same way.
pub fn deserialize_content<'de, D: Deserializer<'de>>(de: D) -> Result<Content, D::Error> {
    let values = Vec::<Value>::deserialize(de)?;
    values
        .into_iter()
        .enumerate()
        .map(|(i, value)| {
            let tag = value.get("type").and_then(Value::as_str).unwrap_or_default().to_string();
            match Box::<dyn Block>::deserialize(&value) {
                Ok(block) => Ok(block),
                Err(e) if is_unregistered_tag(&e, &tag) => {
                    UnknownBlock::from_json(value).map(|b| Box::new(b) as Box<dyn Block>)
                }
                Err(e) => Err(e.to_string()),
            }
            .map_err(|e| D::Error::custom(format!("block {i} (`{tag}`): {e}")))
        })
        .collect()
}

/// Whether deserializing a typetag trait object failed because `tag` is not registered. typetag
/// exposes no registry lookup; it reports an unregistered tag through serde's `unknown_variant`
/// error, whose message is matched here.
pub(crate) fn is_unregistered_tag(err: &serde_json::Error, tag: &str) -> bool {
    err.to_string().starts_with(&format!("unknown variant `{tag}`"))
}

/// One piece of message content. Serialized with its typetag name in a `type` field.
///
/// Implement it with `#[typetag::serde]` to define a custom block type. A provider that cannot
/// represent a block type fails the request rather than dropping the block.
#[typetag::serde(tag = "type")]
pub trait Block: std::fmt::Debug + Send + Sync + 'static {
    /// The block as `Any`, for downcasting to its concrete type.
    fn as_any(&self) -> &dyn Any;
    /// A boxed deep copy of the block.
    fn clone_box(&self) -> Box<dyn Block>;
    /// Explicit domain value for programmatic callers, distinct from journal serialization.
    fn to_json(&self) -> crate::Result<Value> {
        Err(crate::Error::Tool(format!(
            "block `{}` has no programmatic projection",
            self.typetag_name()
        )))
    }
    /// Native display by default; providers still reject blocks they cannot represent.
    fn to_model_content(&self) -> crate::Result<Content> {
        Ok(vec![self.clone_box()])
    }
}

/// One authoritative JSON value. Both display and programmatic results derive from it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Json {
    /// Domain data, serialized once by the tool adapter.
    pub value: Value,
}

#[typetag::serde(name = "json")]
impl Block for Json {
    fn as_any(&self) -> &dyn Any {
        self
    }
    fn clone_box(&self) -> Box<dyn Block> {
        Box::new(self.clone())
    }
    fn to_json(&self) -> crate::Result<Value> {
        Ok(self.value.clone())
    }
    fn to_model_content(&self) -> crate::Result<Content> {
        Ok(text_content(self.value.to_string()))
    }
}

/// Plain text.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Text {
    /// The text.
    pub text: String,
}

#[typetag::serde(name = "text")]
impl Block for Text {
    fn as_any(&self) -> &dyn Any {
        self
    }
    fn clone_box(&self) -> Box<dyn Block> {
        Box::new(self.clone())
    }
    fn to_json(&self) -> crate::Result<Value> {
        Ok(Value::String(self.text.clone()))
    }
}

/// An inline image.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Image {
    /// MIME type, such as `image/png`.
    pub media_type: String,
    /// Base64-encoded image bytes.
    pub data: String,
}

#[typetag::serde(name = "image")]
impl Block for Image {
    fn as_any(&self) -> &dyn Any {
        self
    }
    fn clone_box(&self) -> Box<dyn Block> {
        Box::new(self.clone())
    }
    fn to_json(&self) -> crate::Result<Value> {
        Ok(serde_json::json!({"type":"image", "media_type":self.media_type, "data":self.data}))
    }
}

/// The model's request to call a tool. Every tool use must be answered by a [`ToolResult`] with
/// the same `id` in the following tool message.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolUse {
    /// Provider-assigned id pairing this use with its result.
    pub id: String,
    /// The tool to call.
    pub name: String,
    /// The tool's arguments.
    pub input: serde_json::Value,
}

#[typetag::serde(name = "tool_use")]
impl Block for ToolUse {
    fn as_any(&self) -> &dyn Any {
        self
    }
    fn clone_box(&self) -> Box<dyn Block> {
        Box::new(self.clone())
    }
}

/// The result of a tool call, answering the [`ToolUse`] with the same `id`.
#[derive(Debug, Serialize, Deserialize)]
pub struct ToolResult {
    /// Id of the answered tool use.
    pub id: String,
    /// What the tool returned, or the error text when `is_error`.
    #[serde(deserialize_with = "deserialize_content")]
    pub content: Content,
    /// Whether the call failed.
    pub is_error: bool,
}

impl Clone for ToolResult {
    fn clone(&self) -> Self {
        Self { id: self.id.clone(), content: clone_content(&self.content), is_error: self.is_error }
    }
}

#[typetag::serde(name = "tool_result")]
impl Block for ToolResult {
    fn as_any(&self) -> &dyn Any {
        self
    }
    fn clone_box(&self) -> Box<dyn Block> {
        Box::new(self.clone())
    }
}

/// Model reasoning. `signature` is the provider's opaque integrity token, which must be sent back
/// unchanged for the block to be accepted on a later turn.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Thinking {
    /// The reasoning text.
    pub text: String,
    /// The provider's integrity token, if it sent one.
    pub signature: Option<String>,
}

#[typetag::serde(name = "thinking")]
impl Block for Thinking {
    fn as_any(&self) -> &dyn Any {
        self
    }
    fn clone_box(&self) -> Box<dyn Block> {
        Box::new(self.clone())
    }
}

/// Model reasoning the provider returned encrypted. `data` is opaque and must be sent back
/// unchanged.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RedactedThinking {
    /// The encrypted reasoning.
    pub data: String,
}

#[typetag::serde(name = "redacted_thinking")]
impl Block for RedactedThinking {
    fn as_any(&self) -> &dyn Any {
        self
    }
    fn clone_box(&self) -> Box<dyn Block> {
        Box::new(self.clone())
    }
}

/// A block whose `type` is not registered in this process, kept verbatim. It serializes back to
/// the JSON it was read from, so a journal holding it stays readable and re-saving it loses
/// nothing. Providers cannot represent it and fail the request, as for any unsupported block.
///
/// Each distinct tag is kept in memory for the life of the process, so reading untrusted input
/// with many distinct tags grows memory.
#[derive(Debug, Clone)]
pub struct UnknownBlock {
    tag: &'static str,
    data: Map<String, Value>,
}

impl UnknownBlock {
    /// `data` is the block's JSON object, holding its `type` tag.
    fn from_json(data: Value) -> Result<Self, String> {
        let Value::Object(mut data) = data else {
            return Err(format!("a block must be a JSON object, got: {data}"));
        };
        let tag = match data.remove("type") {
            Some(Value::String(tag)) => intern(&tag),
            other => return Err(format!("block type must be a string, got: {other:?}")),
        };
        Ok(Self { tag, data })
    }

    /// The block's original `type` tag.
    pub fn tag(&self) -> &str {
        self.tag
    }

    /// The block's fields, excluding its tag.
    pub fn data(&self) -> &Map<String, Value> {
        &self.data
    }
}

// Writes the block's fields; the `Block` serializer adds the `type` tag.
impl Serialize for UnknownBlock {
    fn serialize<S: serde::Serializer>(&self, ser: S) -> Result<S::Ok, S::Error> {
        self.data.serialize(ser)
    }
}

// Implemented by hand rather than with `#[typetag::serde]`: the tag written on serialization is
// the original one, and `UnknownBlock` is never looked up by tag when deserializing.
impl Block for UnknownBlock {
    fn as_any(&self) -> &dyn Any {
        self
    }
    fn clone_box(&self) -> Box<dyn Block> {
        Box::new(self.clone())
    }
    fn typetag_name(&self) -> &'static str {
        self.tag
    }
    fn typetag_deserialize(&self) {}
}

/// The serialized `type` tag of `block`, for naming it in errors.
pub fn block_type(block: &dyn Block) -> &'static str {
    block.typetag_name()
}

/// Who a message is from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// Instructions to the model.
    System,
    /// Input to the model: the user, or another agent.
    User,
    /// The model.
    Assistant,
    /// Carries the `ToolResult`s answering the preceding assistant message's tool uses.
    Tool,
}

/// One entry in an agent's history.
#[derive(Debug, Serialize, Deserialize)]
pub struct Message {
    /// Who the message is from.
    pub role: Role,
    /// The message's blocks, in order.
    #[serde(deserialize_with = "deserialize_content")]
    pub content: Content,
}

impl Clone for Message {
    fn clone(&self) -> Self {
        Self { role: self.role, content: clone_content(&self.content) }
    }
}

impl Message {
    /// A message from `role` holding `content`.
    pub fn new(role: Role, content: Content) -> Self {
        Self { role, content }
    }

    /// A user message holding one text block.
    pub fn user(text: impl Into<String>) -> Self {
        Self { role: Role::User, content: vec![Box::new(Text { text: text.into() })] }
    }

    /// An assistant message holding one text block.
    pub fn assistant(text: impl Into<String>) -> Self {
        Self { role: Role::Assistant, content: vec![Box::new(Text { text: text.into() })] }
    }

    /// A system message holding one text block.
    pub fn system(text: impl Into<String>) -> Self {
        Self { role: Role::System, content: vec![Box::new(Text { text: text.into() })] }
    }

    /// A tool message carrying `results`, which should be [`ToolResult`] blocks.
    pub fn tool_results(results: Content) -> Self {
        Self { role: Role::Tool, content: results }
    }

    /// The concatenated text of the message's [`Text`] blocks.
    pub fn text(&self) -> String {
        text_of(&self.content)
    }

    /// The message's [`ToolUse`] blocks, in order.
    pub fn tool_uses(&self) -> Vec<&ToolUse> {
        self.content.iter().filter_map(|b| b.as_any().downcast_ref::<ToolUse>()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A block whose serialization always fails.
    #[derive(Debug, Clone, Deserialize)]
    struct Opaque;

    impl Serialize for Opaque {
        fn serialize<S: serde::Serializer>(&self, _: S) -> Result<S::Ok, S::Error> {
            Err(serde::ser::Error::custom("opaque"))
        }
    }

    #[typetag::serde(name = "opaque_test_block")]
    impl Block for Opaque {
        fn as_any(&self) -> &dyn Any {
            self
        }
        fn clone_box(&self) -> Box<dyn Block> {
            Box::new(self.clone())
        }
    }

    #[test]
    fn an_unregistered_block_round_trips_verbatim_even_inside_a_tool_result() {
        let json = serde_json::json!({"role": "tool", "content": [{
            "type": "tool_result", "id": "t1", "is_error": false,
            "content": [{"type": "gone_block", "x": {"nested": [1, 2]}}, {"type": "text", "text": "hi"}],
        }]});
        let message: Message = serde_json::from_value(json.clone()).unwrap();
        let result = message.content[0].as_any().downcast_ref::<ToolResult>().unwrap();
        let unknown = result.content[0].as_any().downcast_ref::<UnknownBlock>().unwrap();
        assert_eq!(unknown.tag(), "gone_block");
        assert_eq!(block_type(unknown), "gone_block");
        assert_eq!(text_of(&result.content), "hi");
        assert_eq!(serde_json::to_value(&message).unwrap(), json);
    }

    #[test]
    fn a_malformed_registered_block_is_an_error_naming_its_position() {
        let json = serde_json::json!({"role": "user", "content": [
            {"type": "text", "text": "ok"}, {"type": "text"},
        ]});
        let err = serde_json::from_value::<Message>(json).unwrap_err();
        assert!(err.to_string().starts_with("block 1 (`text`)"), "got: {err}");
    }

    #[test]
    fn block_type_is_the_typetag_name_without_serializing() {
        assert_eq!(block_type(&Text { text: "x".into() }), "text");
        assert_eq!(block_type(&Opaque), "opaque_test_block");
    }
}
