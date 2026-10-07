//! Outbound request conversion from harness content to provider wire types.

use harness_core::Block;
use harness_core::Image;
use harness_core::Message;
use harness_core::ProviderError;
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

use crate::OpenAI;
use crate::wire;
use crate::wire::AssistantContent;
use crate::wire::ContentPart;
use crate::wire::ImageUrlRef;
use crate::wire::Mode;
use crate::wire::Named;
use crate::wire::NamedFunction;
use crate::wire::NamedKind;
use crate::wire::StreamOptions;
use crate::wire::ToolCall;
use crate::wire::ToolCallFunction;
use crate::wire::ToolCallKind;
use crate::wire::ToolChoice as WireToolChoice;
use crate::wire::ToolContent;
use crate::wire::ToolFunction;
use crate::wire::ToolKind;

impl OpenAI {
    pub(crate) fn build_wire(&self, req: &Request) -> Result<wire::Request, ProviderError> {
        let mut messages: Vec<wire::Message> = Vec::with_capacity(req.messages.len());
        for m in &req.messages {
            messages.extend(message_to_wire(m)?);
        }
        let tools: Vec<wire::Tool> = req
            .tools
            .iter()
            .map(|t| wire::Tool {
                kind: ToolKind::Function,
                function: ToolFunction {
                    name: t.name.clone(),
                    description: t.description.clone(),
                    parameters: t.schema.clone(),
                },
            })
            .collect();
        let model = req.params.model.clone().unwrap_or_else(|| self.default_model.clone());
        let tool_choice = req.params.tool_choice.as_ref().map(wire_tool_choice);
        Ok(wire::Request {
            model,
            messages,
            tools,
            stream: true,
            stream_options: StreamOptions { include_usage: true },
            temperature: req.params.temperature,
            max_completion_tokens: req.params.max_tokens,
            tool_choice,
            stop: req.params.stop.clone(),
            extra: extra_fields(&req.params.extra)?,
        })
    }
}

fn extra_fields(extra: &Map<String, Value>) -> Result<Map<String, Value>, ProviderError> {
    if let Some(key) = extra.keys().find(|k| wire::Request::FIELDS.contains(&k.as_str())) {
        return Err(ProviderError::unsupported(format!(
            "ModelParams::extra key `{key}` names a field the OpenAI provider sets itself"
        )));
    }
    Ok(extra.clone())
}

/// Convert one harness `Message` into OpenAI messages.
///
/// A tool message flattens to one OpenAI tool message per `ToolResult` block (OpenAI requires one
/// tool message per `tool_call_id`). Every other role maps to a single OpenAI message.
fn message_to_wire(m: &Message) -> Result<Vec<wire::Message>, ProviderError> {
    match m.role {
        Role::Tool => m.content.iter().map(|b| tool_result_to_wire(b.as_ref())).collect(),
        Role::System => Ok(vec![wire::Message::System { content: text_parts(m, "system")? }]),
        Role::User => Ok(vec![wire::Message::User { content: content_parts(m, "user")? }]),
        Role::Assistant => {
            let mut parts: Vec<ContentPart> = Vec::new();
            let mut reasoning_content: Option<String> = None;
            let mut tool_calls: Vec<ToolCall> = Vec::new();
            for b in &m.content {
                if let Some(part) = content_part(b.as_ref()) {
                    parts.push(part);
                } else if let Some(th) = b.as_any().downcast_ref::<Thinking>() {
                    // The wire has nowhere to carry a signature.
                    if th.signature.is_some() {
                        return Err(ProviderError::unsupported(
                            "OpenAI Chat Completions cannot represent a signed `thinking` block",
                        ));
                    }
                    reasoning_content.get_or_insert_default().push_str(&th.text);
                } else if let Some(tu) = b.as_any().downcast_ref::<ToolUse>() {
                    tool_calls.push(ToolCall {
                        id: tu.id.clone(),
                        kind: ToolCallKind::Function,
                        function: ToolCallFunction {
                            name: tu.name.clone(),
                            arguments: tool_arguments(&tu.input),
                        },
                    });
                } else {
                    return Err(unsupported(b.as_ref(), "assistant"));
                }
            }
            let content = if parts.is_empty() {
                AssistantContent::Null
            } else {
                AssistantContent::Parts(parts)
            };
            Ok(vec![wire::Message::Assistant { content, reasoning_content, tool_calls }])
        }
    }
}

/// A string input holds raw arguments that were not a JSON object, sent back verbatim.
fn tool_arguments(input: &Value) -> String {
    match input {
        Value::String(raw) => raw.clone(),
        other => other.to_string(),
    }
}

fn tool_result_to_wire(b: &dyn Block) -> Result<wire::Message, ProviderError> {
    let tr = b.as_any().downcast_ref::<ToolResult>().ok_or_else(|| unsupported(b, "tool"))?;
    let projected = harness_core::model_content(&tr.content)
        .map_err(|e| ProviderError::unsupported(e.to_string()))?;
    let mut parts = Vec::with_capacity(projected.len());
    for b in &projected {
        parts.push(content_part(b.as_ref()).ok_or_else(|| unsupported(b.as_ref(), "tool result"))?);
    }
    // Chat Completions has no error flag on tool messages.
    if tr.is_error {
        parts.insert(0, ContentPart::Text { text: ERROR_PREFIX.to_string() });
    }
    let text_only = parts.iter().all(|p| matches!(p, ContentPart::Text { .. }));
    let content = if text_only {
        ToolContent::Text(
            parts
                .into_iter()
                .filter_map(|p| match p {
                    ContentPart::Text { text } => Some(text),
                    ContentPart::ImageUrl { .. } => None,
                })
                .collect(),
        )
    } else {
        ToolContent::Parts(parts)
    };
    Ok(wire::Message::Tool { tool_call_id: tr.id.clone(), content })
}

const ERROR_PREFIX: &str = "Error: ";

fn content_parts(m: &Message, place: &str) -> Result<Vec<ContentPart>, ProviderError> {
    m.content
        .iter()
        .map(|b| content_part(b.as_ref()).ok_or_else(|| unsupported(b.as_ref(), place)))
        .collect()
}

fn text_parts(m: &Message, place: &str) -> Result<Vec<ContentPart>, ProviderError> {
    m.content
        .iter()
        .map(|b| match b.as_any().downcast_ref::<Text>() {
            Some(t) => Ok(ContentPart::Text { text: t.text.clone() }),
            None => Err(unsupported(b.as_ref(), place)),
        })
        .collect()
}

fn content_part(b: &dyn Block) -> Option<ContentPart> {
    let any = b.as_any();
    any.downcast_ref::<Text>().map(|t| ContentPart::Text { text: t.text.clone() }).or_else(|| {
        any.downcast_ref::<Image>().map(|img| ContentPart::ImageUrl {
            image_url: ImageUrlRef { url: format!("data:{};base64,{}", img.media_type, img.data) },
        })
    })
}

fn unsupported(b: &dyn Block, place: &str) -> ProviderError {
    ProviderError::unsupported(format!(
        "OpenAI Chat Completions cannot represent a `{}` block in a {place} message",
        block_type(b)
    ))
}

fn wire_tool_choice(c: &ToolChoice) -> WireToolChoice {
    match c {
        ToolChoice::Auto => WireToolChoice::Mode(Mode::Auto),
        ToolChoice::Required => WireToolChoice::Mode(Mode::Required),
        ToolChoice::None => WireToolChoice::Mode(Mode::None),
        ToolChoice::Named(name) => WireToolChoice::Named(Named {
            kind: NamedKind::Function,
            function: NamedFunction { name: name.clone() },
        }),
    }
}
