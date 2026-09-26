use std::any::Any;

use serde::Deserialize;
use serde::Serialize;

/// The content of a message or tool result: an ordered list of blocks.
pub type Content = Vec<Box<dyn Block>>;

/// Deep-clone `content` through each block's [`Block::clone_box`].
pub fn clone_content(content: &[Box<dyn Block>]) -> Vec<Box<dyn Block>> {
    content.iter().map(|b| b.clone_box()).collect()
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
    pub content: Content,
}

impl Clone for Message {
    fn clone(&self) -> Self {
        Self { role: self.role, content: clone_content(&self.content) }
    }
}

impl Message {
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
        let mut out = String::new();
        for block in &self.content {
            if let Some(t) = block.as_any().downcast_ref::<Text>() {
                out.push_str(&t.text);
            }
        }
        out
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
    fn block_type_is_the_typetag_name_without_serializing() {
        assert_eq!(block_type(&Text { text: "x".into() }), "text");
        assert_eq!(block_type(&Opaque), "opaque_test_block");
    }
}
