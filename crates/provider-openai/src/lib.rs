//! OpenAI Chat Completions provider.
//!
//! Streams `chat.completions` SSE responses into `ProviderEvent` deltas and
//! assembles the final `Done { content, stop, usage }` with verbatim blocks
//! for round-tripping.

mod streaming;
mod wire;

use std::sync::Arc;

use async_trait::async_trait;
use futures::stream::BoxStream;
use futures::stream::StreamExt;
use harness_core::content::Block;
use harness_core::content::Image;
use harness_core::content::Message;
use harness_core::content::Role;
use harness_core::content::Text;
use harness_core::content::ToolResult;
use harness_core::content::ToolUse;
use harness_core::provider::Provider;
use harness_core::provider::ProviderEvent;
use harness_core::provider::ReasoningEffort;
use harness_core::provider::Request;
use harness_core::provider::ToolChoice;
use reqwest::Client;

use crate::streaming::assemble;
use crate::wire::AssistantContent;
use crate::wire::ContentPart;
use crate::wire::ImageUrlRef;
use crate::wire::Mode;
use crate::wire::Named;
use crate::wire::NamedFunction;
use crate::wire::NamedKind;
use crate::wire::ReasoningEffort as WireReasoningEffort;
use crate::wire::ToolCall;
use crate::wire::ToolCallFunction;
use crate::wire::ToolCallKind;
use crate::wire::ToolChoice as WireToolChoice;
use crate::wire::ToolContent;
use crate::wire::ToolFunction;
use crate::wire::ToolKind;

#[derive(Clone, Debug)]
pub struct OpenAI {
    client: Client,
    base_url: String,
    api_key: String,
    default_model: String,
}

impl OpenAI {
    pub fn builder() -> OpenAIBuilder {
        OpenAIBuilder::default()
    }

    pub(crate) fn build_wire(&self, req: &Request) -> wire::Request {
        let mut messages: Vec<wire::Message> = Vec::with_capacity(req.messages.len());
        for m in &req.messages {
            messages.extend(message_to_wire(m));
        }
        let tools: Vec<wire::Tool> = req
            .tools
            .iter()
            .map(|t| wire::Tool {
                kind: ToolKind::Function,
                function: ToolFunction {
                    name: t.name.clone(),
                    description: String::new(),
                    parameters: t.schema.clone(),
                },
            })
            .collect();
        let model = req.params.model.clone().unwrap_or_else(|| self.default_model.clone());
        let tool_choice = req.params.tool_choice.as_ref().map(wire_tool_choice);
        let reasoning_effort = req.params.reasoning_effort.map(wire_reasoning_effort);
        wire::Request {
            model,
            messages,
            tools,
            stream: true,
            temperature: req.params.temperature,
            max_tokens: req.params.max_tokens,
            tool_choice,
            reasoning_effort,
        }
    }
}

fn wire_reasoning_effort(e: ReasoningEffort) -> WireReasoningEffort {
    match e {
        ReasoningEffort::Low => WireReasoningEffort::Low,
        ReasoningEffort::Medium => WireReasoningEffort::Medium,
        ReasoningEffort::High => WireReasoningEffort::High,
    }
}

#[derive(Default)]
pub struct OpenAIBuilder {
    api_key: Option<String>,
    base_url: Option<String>,
    default_model: Option<String>,
    http_client: Option<Client>,
}

impl OpenAIBuilder {
    pub fn api_key(mut self, k: impl Into<String>) -> Self {
        self.api_key = Some(k.into());
        self
    }
    pub fn base_url(mut self, u: impl Into<String>) -> Self {
        self.base_url = Some(u.into());
        self
    }
    pub fn default_model(mut self, m: impl Into<String>) -> Self {
        self.default_model = Some(m.into());
        self
    }
    pub fn http_client(mut self, c: Client) -> Self {
        self.http_client = Some(c);
        self
    }
    pub fn build(self) -> Arc<OpenAI> {
        Arc::new(OpenAI {
            client: self
                .http_client
                .unwrap_or_else(|| Client::builder().build().expect("reqwest client must build")),
            base_url: self.base_url.unwrap_or_else(|| "https://api.openai.com/v1".to_string()),
            api_key: self.api_key.expect("api_key required"),
            default_model: self.default_model.unwrap_or_else(|| "gpt-4o".to_string()),
        })
    }
}

/// Convert one harness `Message` into 1+ OpenAI messages.
///
/// The TOOL role flattens to one OpenAI tool message per `ToolResult` block
/// (OpenAI requires one tool message per `tool_call_id`). All other roles map
/// to a single OpenAI message.
fn message_to_wire(m: &Message) -> Vec<wire::Message> {
    if m.role == Role::TOOL {
        return m
            .content
            .iter()
            .filter_map(|b| b.as_any().downcast_ref::<ToolResult>())
            .map(|tr| {
                let has_image =
                    tr.content.iter().any(|b| b.as_any().downcast_ref::<Image>().is_some());
                let content = if !has_image {
                    ToolContent::Text(
                        tr.content
                            .iter()
                            .filter_map(|b| b.as_any().downcast_ref::<Text>())
                            .map(|t| t.text.clone())
                            .collect::<Vec<_>>()
                            .join(""),
                    )
                } else {
                    let parts = tr
                        .content
                        .iter()
                        .filter_map(|b| block_to_content_part(b.as_ref()))
                        .collect();
                    ToolContent::Parts(parts)
                };
                wire::Message::Tool { tool_call_id: tr.id.clone(), content }
            })
            .collect();
    }

    let mut parts: Vec<ContentPart> = Vec::new();
    let mut tool_calls: Vec<ToolCall> = Vec::new();
    for b in &m.content {
        if let Some(part) = block_to_content_part(b.as_ref()) {
            parts.push(part);
        } else if let Some(tu) = b.as_any().downcast_ref::<ToolUse>() {
            tool_calls.push(ToolCall {
                id: tu.id.clone(),
                kind: ToolCallKind::Function,
                function: ToolCallFunction {
                    name: tu.name.clone(),
                    arguments: serde_json::to_string(&tu.input).unwrap_or_default(),
                },
            });
        } else {
            tracing::warn!(kind = "block", "OpenAI request dropped unknown block kind");
        }
    }
    match m.role.as_str() {
        "assistant" => {
            let content = if parts.is_empty() {
                AssistantContent::Null
            } else {
                AssistantContent::Parts(parts)
            };
            vec![wire::Message::Assistant { content, tool_calls }]
        }
        "system" => vec![wire::Message::System { content: parts }],
        "developer" => vec![wire::Message::Developer { content: parts }],
        _ => vec![wire::Message::User { content: parts }],
    }
}

fn block_to_content_part(b: &dyn Block) -> Option<ContentPart> {
    let any = b.as_any();
    any.downcast_ref::<Text>().map(|t| ContentPart::Text { text: t.text.clone() }).or_else(|| {
        any.downcast_ref::<Image>().map(|img| ContentPart::ImageUrl {
            image_url: ImageUrlRef { url: format!("data:{};base64,{}", img.media_type, img.data) },
        })
    })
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

#[async_trait]
impl Provider for OpenAI {
    fn complete(&self, request: Request) -> BoxStream<'static, ProviderEvent> {
        let wire = self.build_wire(&request);
        let url = format!("{}/chat/completions", self.base_url.trim_end_matches('/'));
        let send_fut = self.client.post(&url).bearer_auth(&self.api_key).json(&wire).send();
        Box::pin(async_stream::stream! {
            let response = match send_fut.await {
                Ok(r) => r,
                Err(e) => {
                    yield ProviderEvent::Error(e.to_string());
                    return;
                }
            };
            if !response.status().is_success() {
                let status = response.status();
                yield ProviderEvent::Error(format!("http {status} from chat completions"));
                return;
            }
            let parser = eventsource_stream::EventStream::new(response.bytes_stream());
            let mut events = Box::pin(assemble(parser));
            while let Some(ev) = events.next().await {
                yield ev;
            }
        })
    }
}

#[cfg(test)]
mod tests;
