use std::any::Any;
use std::collections::HashSet;
use std::sync::LazyLock;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use parking_lot::Mutex;
use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use serde::de::Error as _;
use serde_json::Map;
use serde_json::Value;

use crate::error::Error;
use crate::error::Result;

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

/// Content holding one [`Json`] block of `value`. Fails if `value` does not serialize to JSON, as
/// a map keyed by tuples does not.
pub fn json_content(value: impl Serialize) -> serde_json::Result<Content> {
    Ok(vec![Box::new(Json { value: serde_json::to_value(value)? })])
}

/// `content` as text: each block's [`Block::render_text`], joined with `"\n"`. A text block is its
/// text, a JSON block its compact JSON, and a tool result the text of its content; blocks without a
/// text form, such as images, reasoning and tool uses, are left out.
pub fn render_text(content: &[Box<dyn Block>]) -> String {
    let lines: Vec<String> = content.iter().filter_map(|block| block.render_text()).collect();
    lines.join("\n")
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
    /// The block as text for [`render_text`], or `None`, the default, for a block without a text
    /// form.
    fn render_text(&self) -> Option<String> {
        None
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
    fn render_text(&self) -> Option<String> {
        Some(self.text.clone())
    }
}

/// An inline image.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Image {
    /// MIME type, such as `image/png`.
    pub media_type: String,
    /// Base64-encoded image bytes.
    pub data: String,
}

impl Image {
    /// An image of `bytes`, base64-encoded, with the media type their signature shows. Fails with
    /// [`Error::UnsupportedImage`] unless they start like a PNG, JPEG, GIF or WebP image.
    pub fn from_bytes(bytes: &[u8]) -> Result<Image> {
        let media_type = media_type(bytes).ok_or(Error::UnsupportedImage)?;
        Ok(Image { media_type: media_type.into(), data: STANDARD.encode(bytes) })
    }
}

/// The media type whose signature `bytes` start with, of those model APIs accept.
fn media_type(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        Some("image/webp")
    } else {
        None
    }
}

#[typetag::serde(name = "image")]
impl Block for Image {
    fn as_any(&self) -> &dyn Any {
        self
    }
    fn clone_box(&self) -> Box<dyn Block> {
        Box::new(self.clone())
    }
}

/// A JSON value, such as a tool's structured result. Programs calling the tool read the value;
/// providers show the model its JSON text.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Json {
    /// The value.
    pub value: serde_json::Value,
}

#[typetag::serde(name = "json")]
impl Block for Json {
    fn as_any(&self) -> &dyn Any {
        self
    }
    fn clone_box(&self) -> Box<dyn Block> {
        Box::new(self.clone())
    }
    fn render_text(&self) -> Option<String> {
        Some(self.value.to_string())
    }
}

/// The model's request to call a tool. Every tool use must be answered by a [`ToolResult`] with
/// the same `id` in one of the tool messages that follow it.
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
    fn render_text(&self) -> Option<String> {
        Some(render_text(&self.content))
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
/// nothing. A provider that cannot represent it fails the request, as for any unsupported block.
///
/// Each distinct tag is kept in memory for the life of the process, so reading untrusted input
/// with many distinct tags grows memory.
#[derive(Debug, Clone)]
pub struct UnknownBlock {
    tag: &'static str,
    data: Map<String, Value>,
}

impl UnknownBlock {
    /// The block `data` holds: a JSON object with a string `type` tag. Fails on anything else.
    pub fn from_json(data: Value) -> Result<Self, String> {
        let Value::Object(mut data) = data else {
            return Err(format!("a block must be a JSON object, got: {data}"));
        };
        let tag = match data.shift_remove("type") {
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

/// A `'static` copy of `tag`, allocated once per distinct tag.
fn intern(tag: &str) -> &'static str {
    static TAGS: LazyLock<Mutex<HashSet<&'static str>>> = LazyLock::new(Default::default);
    let mut tags = TAGS.lock();
    match tags.get(tag) {
        Some(interned) => interned,
        None => {
            let interned: &'static str = Box::leak(tag.to_owned().into_boxed_str());
            tags.insert(interned);
            interned
        }
    }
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

    /// A tool message carrying `results`.
    pub fn tool_results(results: Vec<ToolResult>) -> Self {
        let content = results.into_iter().map(|result| Box::new(result) as Box<dyn Block>);
        Self { role: Role::Tool, content: content.collect() }
    }

    /// The message as text: [`render_text`] of its content, so a tool message's is the text of its
    /// results.
    pub fn text(&self) -> String {
        render_text(&self.content)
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

    /// A block that renders itself as text.
    #[derive(Debug, Clone, Serialize, Deserialize)]
    struct Score(u32);

    #[typetag::serde(name = "score_test_block")]
    impl Block for Score {
        fn as_any(&self) -> &dyn Any {
            self
        }
        fn clone_box(&self) -> Box<dyn Block> {
            Box::new(self.clone())
        }
        fn render_text(&self) -> Option<String> {
            Some(format!("score: {}", self.0))
        }
    }

    #[test]
    fn content_renders_as_the_text_of_the_blocks_that_have_one() {
        let content: Content = vec![
            Box::new(Text { text: "hi".into() }),
            Box::new(Json { value: serde_json::json!({"a": [1, "b"]}) }),
            Box::new(Image { media_type: "image/png".into(), data: String::new() }),
            Box::new(Score(3)),
            Box::new(Opaque),
        ];
        assert_eq!(render_text(&content), "hi\n{\"a\":[1,\"b\"]}\nscore: 3");
        assert_eq!(render_text(&[]), "");
    }

    #[test]
    fn a_tool_message_renders_as_the_text_of_its_results() {
        let result = |id: &str, text: &str| ToolResult {
            id: id.into(),
            content: text_content(text),
            is_error: false,
        };
        let message = Message::tool_results(vec![result("a", "first"), result("b", "second")]);
        assert_eq!(message.text(), "first\nsecond");
    }

    #[test]
    fn unregistered_tag_detection() {
        let err = Box::<dyn Block>::deserialize(&serde_json::json!({"type": "no_such_block"}))
            .err()
            .unwrap();
        assert!(is_unregistered_tag(&err, "no_such_block"), "serde/typetag message changed: {err}");

        let malformed = serde_json::json!({"type": "text", "text": 1});
        let err = Box::<dyn Block>::deserialize(&malformed).err().unwrap();
        assert!(!is_unregistered_tag(&err, "text"), "{err}");

        // A malformed block nested in a known one is not an unregistered tag.
        let nested = serde_json::json!({"type": "tool_result", "id": "t", "is_error": false,
            "content": [{"type": "text"}]});
        let err = Box::<dyn Block>::deserialize(&nested).err().unwrap();
        assert!(!is_unregistered_tag(&err, "tool_result"), "{err}");
    }

    #[test]
    fn an_unregistered_block_round_trips_verbatim_even_inside_a_tool_result() {
        let json = serde_json::json!({"role": "tool", "content": [{
            "type": "tool_result", "id": "t1",
            "content": [
                {"type": "gone_block", "x": {"nested": [1, 2]}, "y": "z"},
                {"type": "text", "text": "hi"},
            ],
            "is_error": false,
        }]})
        .to_string();
        let message: Message = serde_json::from_str(&json).unwrap();
        let result = message.content[0].as_any().downcast_ref::<ToolResult>().unwrap();
        let unknown = result.content[0].as_any().downcast_ref::<UnknownBlock>().unwrap();
        assert_eq!(unknown.tag(), "gone_block");
        assert_eq!(block_type(unknown), "gone_block");
        assert_eq!(render_text(&result.content), "hi");
        assert_eq!(serde_json::to_string(&message).unwrap(), json);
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

    #[test]
    fn an_image_from_bytes_has_the_media_type_its_signature_shows() {
        let webp = b"RIFF\0\0\0\0WEBPrest";
        let cases: [(&[u8], &str); 5] = [
            (b"\x89PNG\r\n\x1a\nrest", "image/png"),
            (b"\xff\xd8\xffrest", "image/jpeg"),
            (b"GIF87arest", "image/gif"),
            (b"GIF89arest", "image/gif"),
            (webp, "image/webp"),
        ];
        for (bytes, media_type) in cases {
            let image = Image::from_bytes(bytes).unwrap();
            assert_eq!(image.media_type, media_type);
            assert_eq!(STANDARD.decode(&image.data).unwrap(), bytes);
        }
        for bytes in [&b""[..], b"<svg/>", b"RIFF\0\0\0\0WAVE"] {
            assert!(matches!(Image::from_bytes(bytes), Err(Error::UnsupportedImage)));
        }
    }
}
