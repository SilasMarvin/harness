//! Anthropic Messages API provider, and any Anthropic-compatible API (e.g. MiniMax).
//!
//! ```ignore
//! use provider_anthropic::Anthropic;
//! let provider = Anthropic::builder()
//!     .api_key(std::env::var("ANTHROPIC_API_KEY")?)
//!     .base_url("https://api.minimax.io/anthropic")
//!     .default_model("MiniMax-M3")
//!     .build();
//! ```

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
use harness_core::provider::Request;
use harness_core::provider::ToolChoice;
use reqwest::Client;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Map;
use serde_json::Value;

use crate::streaming::assemble;
use crate::wire::ContentBlock;
use crate::wire::ImageSource;
use crate::wire::ToolChoice as WireToolChoice;

#[derive(Clone, Debug)]
pub struct Anthropic {
    client: Client,
    base_url: String,
    api_key: String,
    auth_header: AuthHeader,
    default_model: String,
    default_max_tokens: u32,
}

#[derive(Clone, Debug)]
pub enum AuthHeader {
    XApiKey,
    Bearer,
}

impl Anthropic {
    pub fn builder() -> AnthropicBuilder {
        AnthropicBuilder::default()
    }

    pub(crate) fn build_wire(&self, req: &Request) -> wire::Request {
        let (system, messages) = split_messages(&req.messages);
        let tools = req
            .tools
            .iter()
            .map(|t| wire::Tool {
                name: t.name.clone(),
                description: String::new(),
                input_schema: t.schema.clone(),
            })
            .collect();
        let model = req.params.model.clone().unwrap_or_else(|| self.default_model.clone());
        let max_tokens = req.params.max_tokens.unwrap_or(self.default_max_tokens);
        let tool_choice = req.params.tool_choice.as_ref().map(wire_tool_choice);

        wire::Request {
            model,
            max_tokens,
            system,
            messages,
            tools,
            temperature: req.params.temperature,
            stream: true,
            tool_choice,
        }
    }
}

#[derive(Default)]
pub struct AnthropicBuilder {
    api_key: Option<String>,
    base_url: Option<String>,
    default_model: Option<String>,
    default_max_tokens: Option<u32>,
    auth_header: Option<AuthHeader>,
    http_client: Option<Client>,
}

impl AnthropicBuilder {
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
    pub fn default_max_tokens(mut self, t: u32) -> Self {
        self.default_max_tokens = Some(t);
        self
    }
    pub fn auth_header(mut self, h: AuthHeader) -> Self {
        self.auth_header = Some(h);
        self
    }
    pub fn http_client(mut self, c: Client) -> Self {
        self.http_client = Some(c);
        self
    }
    pub fn build(self) -> Arc<Anthropic> {
        Arc::new(Anthropic {
            client: self
                .http_client
                .unwrap_or_else(|| Client::builder().build().expect("reqwest client must build")),
            base_url: self.base_url.unwrap_or_else(|| "https://api.anthropic.com".to_string()),
            api_key: self.api_key.expect("api_key required"),
            auth_header: self.auth_header.unwrap_or(AuthHeader::XApiKey),
            default_model: self.default_model.unwrap_or_else(|| "claude-sonnet-4-5".to_string()),
            default_max_tokens: self.default_max_tokens.unwrap_or(4096),
        })
    }
}

/// Provider-specific content block for Anthropic extended thinking. The signature
/// (opaque to the harness) rides in `extra["signature"]` so the block's fields
/// stay aligned with all other harness blocks that carry opaque metadata.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Thinking {
    pub text: String,
    pub extra: Map<String, Value>,
}

#[typetag::serde(name = "thinking")]
impl Block for Thinking {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
    fn clone_box(&self) -> Box<dyn Block> {
        Box::new(self.clone())
    }
}

fn signature_of(extra: &Map<String, Value>) -> Option<String> {
    extra.get("signature").and_then(|v| v.as_str()).map(str::to_string)
}

/// Hoists `Role::SYSTEM` messages into the top-level `system` string (joined
/// with blank lines) and converts each non-system message into a wire `Message`.
fn split_messages(messages: &[Arc<Message>]) -> (Option<String>, Vec<wire::Message>) {
    let mut system_chunks: Vec<String> = Vec::new();
    let mut wire_messages: Vec<wire::Message> = Vec::with_capacity(messages.len());
    for m in messages {
        if m.role == Role::SYSTEM {
            for text in system_text_blocks(&m.content) {
                system_chunks.push(text);
            }
        } else {
            wire_messages.push(wire::Message {
                role: m.role.as_str().to_string(),
                content: blocks_to_wire(&m.content),
            });
        }
    }
    let system = if system_chunks.is_empty() { None } else { Some(system_chunks.join("\n\n")) };
    (system, wire_messages)
}

fn system_text_blocks(content: &[Box<dyn Block>]) -> impl Iterator<Item = String> + '_ {
    content.iter().filter_map(|b| {
        if let Some(t) = b.as_any().downcast_ref::<Text>() {
            Some(t.text.clone())
        } else {
            tracing::warn!(
                kind = "image",
                "Anthropic system messages are text-only; non-text block dropped"
            );
            None
        }
    })
}

fn blocks_to_wire(content: &[Box<dyn Block>]) -> Vec<ContentBlock> {
    content.iter().map(|b| block_to_wire(b.as_ref())).collect()
}

fn block_to_wire(b: &dyn Block) -> ContentBlock {
    let any = b.as_any();
    if let Some(t) = any.downcast_ref::<Text>() {
        ContentBlock::Text { text: t.text.clone() }
    } else if let Some(img) = any.downcast_ref::<Image>() {
        ContentBlock::Image {
            source: ImageSource::Base64 {
                media_type: img.media_type.clone(),
                data: img.data.clone(),
            },
        }
    } else if let Some(tu) = any.downcast_ref::<ToolUse>() {
        ContentBlock::ToolUse { id: tu.id.clone(), name: tu.name.clone(), input: tu.input.clone() }
    } else if let Some(tr) = any.downcast_ref::<ToolResult>() {
        ContentBlock::ToolResult {
            tool_use_id: tr.id.clone(),
            is_error: tr.is_error,
            content: blocks_to_wire(&tr.content),
        }
    } else if let Some(th) = any.downcast_ref::<Thinking>() {
        ContentBlock::Thinking { thinking: th.text.clone(), signature: signature_of(&th.extra) }
    } else {
        // Unknown block kinds round-trip verbatim — fall back to serializing
        // the source block, which uses the block's own `#[serde(tag = "type")]`.
        let blob = serde_json::to_value(b).unwrap_or(Value::Null);
        serde_json::from_value(blob).unwrap_or(ContentBlock::Text { text: String::new() })
    }
}

fn wire_tool_choice(c: &ToolChoice) -> WireToolChoice {
    match c {
        ToolChoice::Auto => WireToolChoice::Auto,
        ToolChoice::Required => WireToolChoice::Any,
        ToolChoice::None => WireToolChoice::None,
        ToolChoice::Named(name) => WireToolChoice::Tool { name: name.clone() },
    }
}

#[async_trait]
impl Provider for Anthropic {
    fn complete(&self, request: Request) -> BoxStream<'static, ProviderEvent> {
        let wire = self.build_wire(&request);
        let url = format!("{}/v1/messages", self.base_url.trim_end_matches('/'));
        let mut req_builder = self.client.post(&url).json(&wire);
        match self.auth_header {
            AuthHeader::XApiKey => {
                req_builder = req_builder.header("x-api-key", &self.api_key);
                req_builder = req_builder.header("anthropic-version", "2023-06-01");
            }
            AuthHeader::Bearer => {
                req_builder = req_builder.bearer_auth(&self.api_key);
            }
        }
        let url_for_error = url.clone();
        let body_for_error = serde_json::to_string(&wire)
            .map(|s| if s.len() > 2000 { format!("{}…", &s[..2000]) } else { s })
            .unwrap_or_else(|e| format!("<failed to serialize wire: {e}>"));
        let send_fut = req_builder.send();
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
                let body = response
                    .text()
                    .await
                    .unwrap_or_else(|e| format!("<failed to read body: {e}>"));
                let body_trimmed = body.trim();
                let body_one_line = if body_trimmed.len() > 800 {
                    format!("{}…", &body_trimmed[..800])
                } else {
                    body_trimmed.to_string()
                };
                yield ProviderEvent::Error(format!(
                    "http {status} from {url_for_error}\n\nrequest body:\n{body_for_error}\n\nresponse body:\n{body_one_line}"
                ));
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
