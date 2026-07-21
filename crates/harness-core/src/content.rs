use std::any::Any;
use std::borrow::Cow;

use serde::Deserialize;
use serde::Serialize;

pub type Content = Vec<Box<dyn Block>>;

/// Deep-clone a `Content` by routing each `Block` through its
/// `clone_box`. Avoids the orphan-impl problem of making
/// `Box<dyn Block>` itself `Clone`.
pub fn clone_content(content: &[Box<dyn Block>]) -> Vec<Box<dyn Block>> {
    content.iter().map(|b| b.clone_box()).collect()
}

#[typetag::serde(tag = "type")]
pub trait Block: std::fmt::Debug + Send + Sync + 'static {
    fn as_any(&self) -> &dyn Any;
    fn clone_box(&self) -> Box<dyn Block>;
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Text {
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

/// Reasoning content produced by models that expose thinking (e.g. OpenAI's
/// Responses API `reasoning` items, or providers that emit inline `<think>`
/// markers in their text stream). Distinct from `Text` so downstream
/// surfaces can render it differently and reasoning is not silently flattened
/// into assistant prose.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Reasoning {
    pub text: String,
}

#[typetag::serde(name = "reasoning")]
impl Block for Reasoning {
    fn as_any(&self) -> &dyn Any {
        self
    }
    fn clone_box(&self) -> Box<dyn Block> {
        Box::new(self.clone())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Image {
    pub media_type: String,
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolUse {
    pub id: String,
    pub name: String,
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

#[derive(Debug, Serialize, Deserialize)]
pub struct ToolResult {
    pub id: String,
    pub content: Content,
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

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Role(Cow<'static, str>);

impl Role {
    pub const SYSTEM: Role = Role(Cow::Borrowed("system"));
    pub const DEVELOPER: Role = Role(Cow::Borrowed("developer"));
    pub const USER: Role = Role(Cow::Borrowed("user"));
    pub const ASSISTANT: Role = Role(Cow::Borrowed("assistant"));
    pub const TOOL: Role = Role(Cow::Borrowed("tool"));

    pub fn custom(s: impl Into<Cow<'static, str>>) -> Role {
        Role(s.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    pub content: Content,
}

impl Clone for Message {
    fn clone(&self) -> Self {
        Self { role: self.role.clone(), content: clone_content(&self.content) }
    }
}

impl Message {
    pub fn user(text: impl Into<String>) -> Self {
        Self { role: Role::USER, content: vec![Box::new(Text { text: text.into() })] }
    }

    pub fn assistant(text: impl Into<String>) -> Self {
        Self { role: Role::ASSISTANT, content: vec![Box::new(Text { text: text.into() })] }
    }

    pub fn system(text: impl Into<String>) -> Self {
        Self { role: Role::SYSTEM, content: vec![Box::new(Text { text: text.into() })] }
    }

    pub fn tool_results(results: Content) -> Self {
        Self { role: Role::TOOL, content: results }
    }

    pub fn text(&self) -> String {
        let mut out = String::new();
        for block in &self.content {
            if let Some(t) = block.as_any().downcast_ref::<Text>() {
                out.push_str(&t.text);
            }
        }
        out
    }

    pub fn tool_uses(&self) -> Vec<&ToolUse> {
        self.content.iter().filter_map(|b| b.as_any().downcast_ref::<ToolUse>()).collect()
    }
}

pub fn content_text(content: &[Box<dyn Block>]) -> String {
    let mut out = String::new();
    for block in content {
        if let Some(t) = block.as_any().downcast_ref::<Text>() {
            out.push_str(&t.text);
        } else if let Some(r) = block.as_any().downcast_ref::<Reasoning>() {
            out.push_str(&r.text);
        }
    }
    out
}

pub fn content_tool_uses(content: &[Box<dyn Block>]) -> Vec<&ToolUse> {
    content.iter().filter_map(|b| b.as_any().downcast_ref::<ToolUse>()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reasoning_block_serializes_with_reasoning_tag() {
        let block: Box<dyn Block> = Box::new(Reasoning { text: "let me think".into() });
        let trait_obj: &dyn Block = block.as_ref();
        let v = serde_json::to_value(trait_obj).unwrap();
        assert_eq!(v["type"], "reasoning", "got: {v}");
        assert_eq!(v["text"], "let me think");
    }

    #[test]
    fn reasoning_block_round_trips_through_typetag() {
        let original: Box<dyn Block> = Box::new(Reasoning { text: "let me think".into() });
        let trait_obj: &dyn Block = original.as_ref();
        let s = serde_json::to_string(trait_obj).unwrap();
        let back: Box<dyn Block> = serde_json::from_str(&s).unwrap();
        let reasoning = back.as_any().downcast_ref::<Reasoning>().expect("Reasoning block");
        assert_eq!(reasoning.text, "let me think");
    }

    #[test]
    fn reasoning_block_clones_via_clone_box() {
        let original = Reasoning { text: "trace".into() };
        let cloned = original.clone_box();
        let reasoning = cloned.as_any().downcast_ref::<Reasoning>().expect("Reasoning block");
        assert_eq!(reasoning.text, "trace");
    }

    #[test]
    fn content_text_concatenates_text_and_reasoning() {
        let content: Content = vec![
            Box::new(Text { text: "hello ".into() }),
            Box::new(Reasoning { text: "thinking ".into() }),
            Box::new(Text { text: "world".into() }),
        ];
        assert_eq!(content_text(&content), "hello thinking world");
    }
}
