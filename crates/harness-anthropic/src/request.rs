//! Outbound request conversion from harness content to provider wire types.

use std::sync::Arc;

use harness_core::Block;
use harness_core::Image;
use harness_core::Message;
use harness_core::ProviderError;
use harness_core::RedactedThinking;
use harness_core::Request;
use harness_core::Role;
use harness_core::Text;
use harness_core::Thinking;
use harness_core::ToolChoice;
use harness_core::ToolResult;
use harness_core::ToolUse;
use harness_core::block_type;
use serde_json::Map;
use serde_json::Value;
use serde_json::json;

use crate::Anthropic;
use crate::wire;
use crate::wire::ContentBlock;
use crate::wire::ImageSource;
use crate::wire::ToolChoice as WireToolChoice;

impl Anthropic {
    pub(crate) fn build_wire(&self, req: &Request) -> Result<wire::Request, ProviderError> {
        let (system, messages) = split_messages(&req.messages)?;
        let tools = req
            .tools
            .iter()
            .map(|t| wire::Tool {
                name: t.name.clone(),
                description: t.description.clone(),
                input_schema: t.schema.clone(),
            })
            .collect();
        let model = req.params.model.clone().unwrap_or_else(|| self.default_model.clone());
        let max_tokens = req.params.max_tokens.unwrap_or(self.default_max_tokens);
        let tool_choice = req.params.tool_choice.as_ref().map(wire_tool_choice);

        Ok(wire::Request {
            model,
            max_tokens,
            system,
            messages,
            tools,
            temperature: req.params.temperature,
            stream: true,
            tool_choice,
            stop_sequences: req.params.stop.clone(),
            extra: extra_fields(&req.params.extra)?,
        })
    }
}

fn extra_fields(extra: &Map<String, Value>) -> Result<Map<String, Value>, ProviderError> {
    if let Some(key) = extra.keys().find(|k| wire::Request::FIELDS.contains(&k.as_str())) {
        return Err(ProviderError::unsupported(format!(
            "ModelParams::extra key `{key}` names a field the Anthropic provider sets itself"
        )));
    }
    Ok(extra.clone())
}

/// Hoists `Role::System` messages into the top-level `system` string (joined with blank lines) and
/// converts every other message into a wire `Message`. Tool results travel in user messages, since
/// the API has no tool role. Consecutive same-role messages are sent as they are; the API merges
/// them into one turn. Assistant messages with no blocks are omitted, since the API rejects empty
/// content.
fn split_messages(
    messages: &[Arc<Message>],
) -> Result<(Option<String>, Vec<wire::Message>), ProviderError> {
    let mut system_chunks: Vec<String> = Vec::new();
    let mut wire_messages: Vec<wire::Message> = Vec::with_capacity(messages.len());
    for m in messages {
        let role = match m.role {
            Role::System => {
                for b in &m.content {
                    let Some(t) = b.as_any().downcast_ref::<Text>() else {
                        return Err(unsupported(b.as_ref(), "system message"));
                    };
                    system_chunks.push(t.text.clone());
                }
                continue;
            }
            Role::User | Role::Tool => wire::Role::User,
            Role::Assistant if m.content.is_empty() => continue,
            Role::Assistant => wire::Role::Assistant,
        };
        let content =
            m.content.iter().map(|b| block_to_wire(b.as_ref())).collect::<Result<_, _>>()?;
        wire_messages.push(wire::Message { role, content });
    }
    let system = if system_chunks.is_empty() { None } else { Some(system_chunks.join("\n\n")) };
    Ok((system, wire_messages))
}

fn block_to_wire(b: &dyn Block) -> Result<ContentBlock, ProviderError> {
    if let Some(block) = media_to_wire(b) {
        return Ok(block);
    }
    let any = b.as_any();
    if let Some(tr) = any.downcast_ref::<ToolResult>() {
        let projected = harness_core::model_content(&tr.content)
            .map_err(|e| ProviderError::unsupported(e.to_string()))?;
        let content = projected
            .iter()
            .map(|b| {
                media_to_wire(b.as_ref()).ok_or_else(|| unsupported(b.as_ref(), "tool result"))
            })
            .collect::<Result<_, _>>()?;
        Ok(ContentBlock::ToolResult { tool_use_id: tr.id.clone(), is_error: tr.is_error, content })
    } else if let Some(tu) = any.downcast_ref::<ToolUse>() {
        Ok(ContentBlock::ToolUse {
            id: tu.id.clone(),
            name: tu.name.clone(),
            input: tool_input_to_wire(&tu.input),
        })
    } else if let Some(th) = any.downcast_ref::<Thinking>() {
        Ok(ContentBlock::Thinking { thinking: th.text.clone(), signature: th.signature.clone() })
    } else if let Some(rt) = any.downcast_ref::<RedactedThinking>() {
        Ok(ContentBlock::RedactedThinking { data: rt.data.clone() })
    } else {
        Err(unsupported(b, "message"))
    }
}

/// The API requires `input` to be an object, so a non-object input (raw, unparseable arguments)
/// is sent wrapped as `{"raw_arguments": "<raw>"}`.
fn tool_input_to_wire(input: &Value) -> Value {
    match input {
        Value::Object(_) => input.clone(),
        Value::String(raw) => json!({ "raw_arguments": raw }),
        other => json!({ "raw_arguments": other.to_string() }),
    }
}

/// Text and image: the only blocks a `tool_result` may contain.
fn media_to_wire(b: &dyn Block) -> Option<ContentBlock> {
    let any = b.as_any();
    if let Some(t) = any.downcast_ref::<Text>() {
        Some(ContentBlock::Text { text: t.text.clone() })
    } else {
        any.downcast_ref::<Image>().map(|img| ContentBlock::Image {
            source: ImageSource::Base64 {
                media_type: img.media_type.clone(),
                data: img.data.clone(),
            },
        })
    }
}

fn unsupported(b: &dyn Block, place: &str) -> ProviderError {
    ProviderError::unsupported(format!(
        "Anthropic cannot represent a `{}` block in a {place}",
        block_type(b)
    ))
}

fn wire_tool_choice(c: &ToolChoice) -> WireToolChoice {
    match c {
        ToolChoice::Auto => WireToolChoice::Auto,
        ToolChoice::Required => WireToolChoice::Any,
        ToolChoice::None => WireToolChoice::None,
        ToolChoice::Named(name) => WireToolChoice::Tool { name: name.clone() },
    }
}
