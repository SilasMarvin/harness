use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use serde::Serializer;
use serde::de::DeserializeOwned;
use serde::de::Error as _;
use serde::ser::SerializeMap as _;
use serde_json::Map;
use serde_json::Value;
use serde_json::json;

use crate::error::Error;
use crate::error::Result;
use crate::error::ToolErrorKind;

/// The content of a message or tool result: an ordered list of blocks.
pub type Content = Vec<Block>;

/// Content holding one [`Text`] block.
pub fn text_content(text: impl Into<String>) -> Content {
    vec![Block::text(text)]
}

/// Content holding one [`Json`] block of `value`. Fails if `value` does not serialize to JSON, as
/// a map keyed by tuples does not.
pub fn json_content(value: impl Serialize) -> serde_json::Result<Content> {
    Ok(vec![Block::Json(Json { value: serde_json::to_value(value)? })])
}

/// `content` as text, a line for each block that has a text form: a text block's text, a JSON
/// block's compact JSON, and the text of a tool result's content. Images, documents, reasoning,
/// tool uses and [`Custom`] blocks have none and are left out.
pub fn render_text(content: &[Block]) -> String {
    let lines: Vec<String> = content
        .iter()
        .filter_map(|block| match block {
            Block::Text(text) => Some(text.text.clone()),
            Block::Json(json) => Some(json.value.to_string()),
            Block::ToolResult(result) => Some(render_text(&result.content)),
            Block::Image(_)
            | Block::Document(_)
            | Block::ToolUse(_)
            | Block::Thinking(_)
            | Block::RedactedThinking(_)
            | Block::Custom(_) => None,
        })
        .collect();
    lines.join("\n")
}

/// `messages` without the reasoning a provider bound to what came before it: every
/// [`RedactedThinking`] block, and every [`Thinking`] block that [is bound](Thinking::is_bound).
/// Messages that hold none are shared, and one that held nothing else is left empty.
///
/// Whatever changes a message in a history, or takes one out, has to take this reasoning out of
/// every message after it. A signature covers the instructions, the tools and all messages that the
/// model saw before it reasoned, and a provider that checks it refuses a request in which any of
/// that differs. It also covers the reasoning before it, so of a history's reasoning only the
/// oldest, the newest or all of it may be left out, and what is left out once stays out. The model
/// goes on without having read it again. Any other reasoning is bound to nothing, and some
/// providers refuse a history that has lost it.
pub fn without_bound_thinking(messages: &[Arc<Message>]) -> Vec<Arc<Message>> {
    let bound = |block: &Block| match block {
        Block::Thinking(thinking) => thinking.is_bound(),
        Block::RedactedThinking(_) => true,
        _ => false,
    };
    let unbind = |message: &Arc<Message>| {
        if !message.content.iter().any(bound) {
            return message.clone();
        }
        let content = message.content.iter().filter(|block| !bound(block)).cloned();
        Arc::new(message.with_content(content.collect()))
    };
    messages.iter().map(unbind).collect()
}

macro_rules! blocks {
    ($($variant:ident = $tag:literal, $as:ident;)*) => {
        /// One piece of message content, serialized as a JSON object of its fields and its
        /// [`tag`](Self::tag) under `type`.
        ///
        /// The set is closed, so code that matches every variant stops compiling when one is
        /// added. An application's own blocks travel as [`Custom`](Block::Custom). A provider that
        /// cannot represent a block fails the request rather than dropping it, except that it
        /// leaves out reasoning [another API wrote](Thinking::api).
        #[derive(Debug, Clone, PartialEq, Eq, Serialize)]
        #[serde(tag = "type")]
        pub enum Block {
            $(
                #[doc = concat!("A [`", stringify!($variant), "`] block.")]
                #[serde(rename = $tag)]
                $variant($variant),
            )*
            /// A block with any other tag: an application's own, or one this build does not know.
            #[serde(untagged)]
            Custom(Custom),
        }

        impl Block {
            /// The tags of the built-in blocks, which no [`Custom`] block has.
            const BUILT_IN: &[&str] = &[$($tag),*];

            /// The block's serialized `type` tag, such as `"text"`.
            pub fn tag(&self) -> &str {
                match self {
                    $(Block::$variant(_) => $tag,)*
                    Block::Custom(custom) => &custom.tag,
                }
            }

            $(
                #[doc = concat!("The [`", stringify!($variant), "`] this is, if it is one.")]
                pub fn $as(&self) -> Option<&$variant> {
                    if let Block::$variant(block) = self { Some(block) } else { None }
                }
            )*

            /// The [`Custom`] block this is, if it is one.
            pub fn as_custom(&self) -> Option<&Custom> {
                if let Block::Custom(block) = self { Some(block) } else { None }
            }

            /// The block tagged `tag` with fields `data`, [`Block::Custom`] for any tag that is
            /// not built in.
            fn from_tagged(tag: String, data: Map<String, Value>) -> Result<Self, String> {
                let built_in = match tag.as_str() {
                    $($tag => $variant::deserialize(Value::Object(data)).map(Block::$variant),)*
                    _ => return Ok(Block::Custom(Custom { tag, data })),
                };
                built_in.map_err(|e| format!("block `{tag}`: {e}"))
            }
        }

        $(
            impl From<$variant> for Block {
                fn from(block: $variant) -> Self {
                    Block::$variant(block)
                }
            }
        )*
    };
}

blocks! {
    Text = "text", as_text;
    Image = "image", as_image;
    Document = "attached_document", as_document;
    Json = "json", as_json;
    ToolUse = "tool_use", as_tool_use;
    ToolResult = "tool_result", as_tool_result;
    Thinking = "thinking", as_thinking;
    RedactedThinking = "redacted_thinking", as_redacted_thinking;
}

impl Block {
    /// A [`Text`] block.
    pub fn text(text: impl Into<String>) -> Self {
        Block::Text(Text { text: text.into() })
    }

    /// The block as the JSON it serializes to.
    pub(crate) fn to_json(&self) -> Value {
        serde_json::to_value(self).expect("a block holds only strings and JSON")
    }

    /// `block` as a [`Custom`] block, which [`Custom::parse`] turns back into it. Fails as
    /// [`Custom::new`] does.
    pub fn custom<B: CustomBlock>(block: &B) -> serde_json::Result<Self> {
        Custom::new(B::TAG, block).map(Block::Custom)
    }
}

impl From<Custom> for Block {
    fn from(block: Custom) -> Self {
        Block::Custom(block)
    }
}

/// A tag that is not built in reads as [`Block::Custom`]; any other malformed block is an error.
impl<'de> Deserialize<'de> for Block {
    fn deserialize<D: Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        let (tag, data) = tagged(de)?;
        Block::from_tagged(tag, data).map_err(D::Error::custom)
    }
}

/// Take field `name` out of `data`. The others keep their order, if serde_json keeps one.
pub(crate) fn take_field(data: &mut Map<String, Value>, name: &str) -> Option<Value> {
    let value = data.get_mut(name)?.take();
    data.retain(|key, _| key != name);
    Some(value)
}

/// The `type` tag of a block and its other fields.
fn tagged<'de, D: Deserializer<'de>>(de: D) -> Result<(String, Map<String, Value>), D::Error> {
    let mut data = match Value::deserialize(de)? {
        Value::Object(data) => data,
        other => {
            return Err(D::Error::custom(format!("a block must be a JSON object, got: {other}")));
        }
    };
    match take_field(&mut data, "type") {
        Some(Value::String(tag)) => Ok((tag, data)),
        Some(other) => Err(D::Error::custom(format!("block tag must be a string, got: {other}"))),
        None => Err(D::Error::custom("block has no `type` tag")),
    }
}

/// Plain text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Text {
    /// The text.
    pub text: String,
}

/// An image.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Image {
    /// Where the image is.
    #[serde(flatten)]
    pub source: Source,
}

/// A document the model reads, such as a PDF.
///
/// Its tag is `attached_document`: a block tagged `document` is a [`Custom`] one, in the form of an
/// API that has such a block, for what that API's documents can do beyond this.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Document {
    /// The name the model knows it by, such as its file name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Where the document is.
    #[serde(flatten)]
    pub source: Source,
}

/// Where the bytes of an [`Image`] or a [`Document`] are. The history and the journal keep the
/// source as it is given, and a provider fails a request that holds one it cannot send.
///
/// A provider that [binds reasoning](without_bound_thinking) to what came before it, or caches it,
/// compares the bytes, so they must stay the same for as long as the history holds the block.
///
/// The query of a URL may hold a credential, so `Debug` leaves it out. A URL that must not reach
/// the journal belongs in place of a [`Reference`](Self::Reference), in each request.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged, try_from = "SourceFields")]
pub enum Source {
    /// In the block itself.
    Inline {
        /// MIME type, such as `image/png` or `application/pdf`.
        media_type: String,
        /// The bytes, base64-encoded.
        data: String,
    },
    /// At a URL, from which the API fetches them for each request.
    Url {
        /// The URL.
        url: String,
        /// MIME type, for an API that is told what the URL holds. Without one, the API goes by
        /// what the server says.
        #[serde(skip_serializing_if = "Option::is_none")]
        media_type: Option<String>,
    },
    /// In a file uploaded to a model API. Only a provider for that API takes it.
    File {
        /// The API, as its provider names it, such as `anthropic`.
        api: String,
        /// The id the API gave the file.
        file_id: String,
    },
    /// Wherever the application knows them to be. No provider takes it: middleware puts another
    /// source in its place in each request, as `harness_middleware::ResolveMedia` does.
    Reference {
        /// The application's name for them, which means nothing to anything else.
        reference: String,
    },
}

/// The fields of every [`Source`], of which a block holds those of one.
#[derive(Deserialize)]
struct SourceFields {
    media_type: Option<String>,
    data: Option<String>,
    url: Option<String>,
    api: Option<String>,
    file_id: Option<String>,
    reference: Option<String>,
}

impl TryFrom<SourceFields> for Source {
    type Error = &'static str;

    fn try_from(fields: SourceFields) -> Result<Self, Self::Error> {
        let SourceFields { media_type, data, url, api, file_id, reference } = fields;
        match (data, url, file_id, reference) {
            (Some(data), None, None, None) => Ok(Self::Inline {
                media_type: media_type.ok_or("missing field `media_type`")?,
                data,
            }),
            (None, Some(url), None, None) => Ok(Self::Url { url, media_type }),
            (None, None, Some(file_id), None) => {
                Ok(Self::File { api: api.ok_or("missing field `api`")?, file_id })
            }
            (None, None, None, Some(reference)) => Ok(Self::Reference { reference }),
            (None, None, None, None) => {
                Err("missing field `data`, `url`, `file_id` or `reference`")
            }
            _ => Err("more than one of the fields `data`, `url`, `file_id` and `reference`"),
        }
    }
}

impl std::fmt::Debug for Source {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Inline { media_type, data } => f
                .debug_struct("Inline")
                .field("media_type", media_type)
                .field("data", data)
                .finish(),
            Self::Url { url, media_type } => {
                let shown = match url.split_once('?') {
                    Some((address, _)) => format!("{address}?<redacted>"),
                    None => url.clone(),
                };
                f.debug_struct("Url").field("url", &shown).field("media_type", media_type).finish()
            }
            Self::File { api, file_id } => {
                f.debug_struct("File").field("api", api).field("file_id", file_id).finish()
            }
            Self::Reference { reference } => {
                f.debug_struct("Reference").field("reference", reference).finish()
            }
        }
    }
}

impl Source {
    /// `bytes` of type `media_type`, in the block itself.
    pub fn inline(media_type: impl Into<String>, bytes: &[u8]) -> Self {
        Self::Inline { media_type: media_type.into(), data: STANDARD.encode(bytes) }
    }

    /// What is at `url`.
    pub fn url(url: impl Into<String>) -> Self {
        Self::Url { url: url.into(), media_type: None }
    }

    /// What is at `url`, of type `media_type`, for a server that does not say so itself.
    pub fn typed_url(media_type: impl Into<String>, url: impl Into<String>) -> Self {
        Self::Url { url: url.into(), media_type: Some(media_type.into()) }
    }

    /// The file `file_id` uploaded to `api`.
    pub fn file(api: impl Into<String>, file_id: impl Into<String>) -> Self {
        Self::File { api: api.into(), file_id: file_id.into() }
    }

    /// What the application calls `reference`.
    pub fn reference(reference: impl Into<String>) -> Self {
        Self::Reference { reference: reference.into() }
    }

    /// The JSON Schema of a block tagged `tag` with this in it and the fields `more`.
    pub(crate) fn schema(tag: &str, more: Value) -> Value {
        let string = || json!({"type": "string"});
        let forms = [
            json!({
                "media_type": string(),
                "data": {"type": "string", "contentEncoding": "base64"},
            }),
            json!({"url": string()}),
            json!({"api": string(), "file_id": string()}),
            json!({"reference": string()}),
        ];
        let form = |mut fields: Value| {
            let mut required = vec!["type".to_string()];
            let mut properties = Map::from_iter([("type".to_string(), json!({"const": tag}))]);
            if let (Value::Object(fields), Value::Object(mut more)) = (&mut fields, more.clone()) {
                required.extend(fields.keys().cloned());
                properties.append(fields);
                properties.append(&mut more);
            }
            json!({"type": "object", "properties": properties, "required": required})
        };
        json!({"anyOf": forms.map(form)})
    }
}

impl Document {
    /// The document at `source`, without a title.
    pub fn new(source: Source) -> Self {
        Self { title: None, source }
    }

    /// The same document called `title`.
    pub fn with_title(self, title: impl Into<String>) -> Self {
        Self { title: Some(title.into()), ..self }
    }
}

impl Image {
    /// The image at `source`.
    pub fn new(source: Source) -> Self {
        Self { source }
    }

    /// An image of `bytes`, base64-encoded, with the media type their signature shows. Fails with
    /// [`Error::UnsupportedImage`] unless they start like a PNG, JPEG, GIF or WebP image.
    pub fn from_bytes(bytes: &[u8]) -> Result<Image> {
        let media_type = media_type(bytes).ok_or(Error::UnsupportedImage)?;
        Ok(Image::new(Source::inline(media_type, bytes)))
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

/// A JSON value, such as a tool's structured result. Programs calling the tool read the value;
/// providers show the model its JSON text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Json {
    /// The value.
    pub value: serde_json::Value,
}

/// The model's request to call a tool. Every tool use must be answered by a [`ToolResult`] with
/// the same `id` in one of the tool messages that follow it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolUse {
    /// Provider-assigned id pairing this use with its result.
    pub id: String,
    /// The tool to call.
    pub name: String,
    /// The tool's arguments.
    pub input: serde_json::Value,
}

/// The result of a tool call, answering the [`ToolUse`] with the same `id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolResult {
    /// Id of the answered tool use.
    pub id: String,
    /// What the tool returned, or the error text when `is_error`.
    pub content: Content,
    /// Whether the call failed.
    pub is_error: bool,
    /// Why it failed, for a program to read. The model sees only the content. `None` for a call
    /// that succeeded, one whose tool gave no kind, and a result journaled before there were
    /// kinds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_kind: Option<ToolErrorKind>,
}

/// Model reasoning. `signature` is the provider's opaque integrity token, which must be sent back
/// unchanged for the block to be accepted on a later turn, as must all that came before the block
/// if it [is bound](Self::is_bound); see [`without_bound_thinking`].
///
/// Reasoning means nothing to another API than the one that wrote it, so a provider leaves out of
/// its requests the blocks whose `api` names another. The history keeps them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Thinking {
    /// The reasoning text.
    pub text: String,
    /// The provider's integrity token, if it sent one.
    pub signature: Option<String>,
    /// The API that wrote it, as its provider names it, such as `anthropic`. `None` if the
    /// provider did not say, as in journals written before this was recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api: Option<String>,
    /// Whether the signature leaves out what came before the block, which may then change.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unbound: bool,
}

impl Thinking {
    /// Whether the block is signed together with what came before it.
    pub fn is_bound(&self) -> bool {
        self.signature.is_some() && !self.unbound
    }
}

/// Model reasoning the provider returned encrypted. `data` is opaque and must be sent back
/// unchanged, as must all that came before the block; see [`without_bound_thinking`]. As with
/// [`Thinking`], another API's provider leaves it out.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RedactedThinking {
    /// The encrypted reasoning.
    pub data: String,
    /// The API that wrote it, as in [`Thinking::api`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api: Option<String>,
}

/// A block type an application defines. It travels in content as a [`Custom`] block holding its
/// JSON: [`Block::custom`] makes one, and [`Custom::parse`] reads it back.
///
/// ```
/// # use harness_core::{Block, CustomBlock, Message, Role};
/// # use serde::{Deserialize, Serialize};
/// #[derive(Debug, PartialEq, Serialize, Deserialize)]
/// struct Citation {
///     url: String,
/// }
///
/// impl CustomBlock for Citation {
///     const TAG: &'static str = "my_crate.citation";
/// }
///
/// # fn main() -> serde_json::Result<()> {
/// let citation = Citation { url: "https://example.com".into() };
/// let message = Message::new(Role::User, vec![Block::text("See"), Block::custom(&citation)?]);
///
/// for block in &message.content {
///     if let Some(read) = block.as_custom().and_then(|custom| custom.parse::<Citation>()) {
///         assert_eq!(read?, citation);
///     }
/// }
/// # Ok(())
/// # }
/// ```
pub trait CustomBlock: Serialize + DeserializeOwned {
    /// The block's `type` tag, which tells it from every other block. Two types with one tag parse
    /// as each other, and a provider may take a tag without a `.` for one of its API's own and
    /// send the block, so namespace it, as in `"my_crate.citation"`.
    const TAG: &'static str;
}

/// A block that is not built in, as its tag and its other fields: an application's
/// [`CustomBlock`], or a block of a type this build does not know. It serializes to the JSON
/// object it was read from, with its tag first and its other fields in their order, so a journal
/// that holds it loses nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Custom {
    tag: String,
    data: Map<String, Value>,
}

impl Custom {
    /// The block tagged `tag` with the fields `data` serializes to. Fails if `tag` is a built-in
    /// block's, or if `data` does not serialize to a JSON object or has a `type` field, which
    /// would stand in the tag's place.
    pub fn new(tag: impl Into<String>, data: impl Serialize) -> serde_json::Result<Self> {
        let tag = tag.into();
        let error = |problem: String| {
            <serde_json::Error as serde::ser::Error>::custom(format!(
                "custom block `{tag}`: {problem}"
            ))
        };
        if Block::BUILT_IN.contains(&tag.as_str()) {
            return Err(error("a built-in block has this tag".into()));
        }
        match serde_json::to_value(data)? {
            Value::Object(data) if data.contains_key("type") => {
                Err(error("its data has a `type` field, which holds a block's tag".into()))
            }
            Value::Object(data) => Ok(Self { tag, data }),
            other => Err(error(format!("its data must be a JSON object, got: {other}"))),
        }
    }

    /// The block's `type` tag.
    pub fn tag(&self) -> &str {
        &self.tag
    }

    /// The block's fields, excluding its tag.
    pub fn data(&self) -> &Map<String, Value> {
        &self.data
    }

    pub(crate) fn into_data(self) -> Map<String, Value> {
        self.data
    }

    /// The block as `B`; `None` when it has another tag.
    pub fn parse<B: CustomBlock>(&self) -> Option<serde_json::Result<B>> {
        // A `Map` deserializes only as a map, which a newtype or an `Option` around one is not.
        (self.tag == B::TAG).then(|| B::deserialize(Value::Object(self.data.clone())))
    }
}

impl Serialize for Custom {
    fn serialize<S: Serializer>(&self, ser: S) -> Result<S::Ok, S::Error> {
        let mut map = ser.serialize_map(Some(self.data.len() + 1))?;
        map.serialize_entry("type", &self.tag)?;
        for (key, value) in &self.data {
            map.serialize_entry(key, value)?;
        }
        map.end()
    }
}

/// Reads the JSON object a block serializes to, its `type` tag included. Fails on a built-in
/// block's.
impl<'de> Deserialize<'de> for Custom {
    fn deserialize<D: Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        let (tag, data) = tagged(de)?;
        Custom::new(tag, data).map_err(D::Error::custom)
    }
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    /// Who the message is from.
    pub role: Role,
    /// The message's blocks, in order.
    pub content: Content,
    /// The program's own name for the message, to find it again in a history or a journal: a
    /// program that keeps its input elsewhere gives each message the id it has there, and looks
    /// for that before it appends the message again after a crash. Core does not read it, so
    /// two messages may have the same one, and no provider sends it to a model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
}

impl Message {
    /// A message from `role` holding `content`.
    pub fn new(role: Role, content: Content) -> Self {
        Self { role, content, id: None }
    }

    /// The same message with the [`id`](Self::id) `id`.
    pub fn with_id(self, id: impl Into<String>) -> Self {
        Self { id: Some(id.into()), ..self }
    }

    /// This message, its [`id`](Self::id) too, holding `content` instead. Middleware that changes
    /// what a message holds makes the new one so.
    pub fn with_content(&self, content: Content) -> Self {
        Self { role: self.role, content, id: self.id.clone() }
    }

    /// A user message holding one text block.
    pub fn user(text: impl Into<String>) -> Self {
        Self::new(Role::User, text_content(text))
    }

    /// An assistant message holding one text block.
    pub fn assistant(text: impl Into<String>) -> Self {
        Self::new(Role::Assistant, text_content(text))
    }

    /// A system message holding one text block.
    pub fn system(text: impl Into<String>) -> Self {
        Self::new(Role::System, text_content(text))
    }

    /// A tool message carrying `results`.
    pub fn tool_results(results: Vec<ToolResult>) -> Self {
        Self::new(Role::Tool, results.into_iter().map(Block::ToolResult).collect())
    }

    /// The message as text: [`render_text`] of its content, so a tool message's is the text of its
    /// results.
    pub fn text(&self) -> String {
        render_text(&self.content)
    }

    /// The message's [`ToolUse`] blocks, in order.
    pub fn tool_uses(&self) -> Vec<&ToolUse> {
        self.content.iter().filter_map(Block::as_tool_use).collect()
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn only_bound_thinking_is_taken_out() {
        let thinking = |signature: Option<&str>| {
            let (text, signature) = ("hm".into(), signature.map(str::to_string));
            Block::Thinking(Thinking { text, signature, ..Default::default() })
        };
        let unbound = || {
            let (text, signature) = ("hm".into(), Some("sig".into()));
            Block::Thinking(Thinking { text, signature, api: None, unbound: true })
        };
        let redacted = || Block::RedactedThinking(RedactedThinking { data: "x".into(), api: None });
        let reply = |content| Arc::new(Message::new(Role::Assistant, content));
        let messages = [
            Arc::new(Message::user("q")),
            reply(vec![thinking(Some("sig")), Block::text("a"), redacted(), Block::text("b")]),
            reply(vec![thinking(None), unbound(), Block::text("c")]),
            reply(vec![thinking(Some("sig"))]),
        ];
        let left = without_bound_thinking(&messages);
        assert_eq!(left[1], reply(vec![Block::text("a"), Block::text("b")]));
        assert_eq!(left[3], reply(vec![]));
        for i in [0, 2] {
            assert!(Arc::ptr_eq(&left[i], &messages[i]));
        }
    }

    #[test]
    fn a_urls_query_is_not_shown() {
        let block: Block = Image::new(Source::url("https://e.com/a.png?sig=secret")).into();
        let shown = format!("{block:?}");
        assert!(shown.contains("https://e.com/a.png") && !shown.contains("secret"), "{shown}");
    }

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct Score {
        points: u32,
    }

    impl CustomBlock for Score {
        const TAG: &'static str = "score";
    }

    #[test]
    fn content_renders_as_the_text_of_the_blocks_that_have_one() {
        let content: Content = vec![
            Block::text("hi"),
            Json { value: json!({"a": [1, "b"]}) }.into(),
            Image::new(Source::inline("image/png", b"")).into(),
            Document::new(Source::url("https://example.com/a.pdf")).with_title("a").into(),
            ToolUse { id: "t".into(), name: "add".into(), input: json!({}) }.into(),
            Thinking { text: "hmm".into(), ..Default::default() }.into(),
            RedactedThinking { data: "x".into(), api: None }.into(),
            Block::custom(&Score { points: 3 }).unwrap(),
        ];
        assert_eq!(render_text(&content), "hi\n{\"a\":[1,\"b\"]}");
        assert_eq!(render_text(&[]), "");
    }

    #[test]
    fn a_tool_message_renders_as_the_text_of_its_results() {
        let result = |id: &str, text: &str| ToolResult {
            id: id.into(),
            content: text_content(text),
            is_error: false,
            error_kind: None,
        };
        let message = Message::tool_results(vec![result("a", "first"), result("b", "second")]);
        assert_eq!(message.text(), "first\nsecond");
    }

    #[test]
    fn a_custom_block_parses_as_its_own_type_only() {
        #[derive(Debug, Serialize, Deserialize)]
        struct Other {}
        impl CustomBlock for Other {
            const TAG: &'static str = "other";
        }
        let block = Block::custom(&Score { points: 3 }).unwrap();
        assert_eq!(block.tag(), "score");
        assert_eq!(serde_json::to_string(&block).unwrap(), r#"{"type":"score","points":3}"#);
        let Block::Custom(custom) = &block else { panic!("{block:?}") };
        assert_eq!(custom.parse::<Score>().unwrap().unwrap(), Score { points: 3 });
        assert!(custom.parse::<Other>().is_none());
        let malformed = Custom::new("score", json!({"points": "three"})).unwrap();
        assert!(malformed.parse::<Score>().unwrap().is_err());
    }

    #[test]
    fn a_custom_block_parses_whatever_wraps_its_fields() {
        #[derive(Debug, PartialEq, Serialize, Deserialize)]
        struct Newtype(Score);
        impl CustomBlock for Newtype {
            const TAG: &'static str = "newtype";
        }
        #[derive(Debug, PartialEq, Serialize, Deserialize)]
        #[serde(transparent)]
        struct Optional {
            score: Option<Score>,
        }
        impl CustomBlock for Optional {
            const TAG: &'static str = "optional";
        }
        #[derive(Debug, PartialEq, Serialize, Deserialize)]
        enum Variant {
            Scored(Score),
        }
        impl CustomBlock for Variant {
            const TAG: &'static str = "variant";
        }
        fn reads_back<B: CustomBlock + PartialEq + std::fmt::Debug>(block: B) {
            let custom = Block::custom(&block).unwrap();
            let read = custom.as_custom().unwrap().parse::<B>().unwrap();
            assert_eq!(read.map_err(|e| e.to_string()), Ok(block));
        }
        reads_back(Newtype(Score { points: 3 }));
        reads_back(Optional { score: Some(Score { points: 3 }) });
        reads_back(Variant::Scored(Score { points: 3 }));
    }

    #[test]
    fn a_custom_block_that_would_not_read_back_as_itself_is_refused() {
        for (tag, data, problem) in [
            ("text", json!({"text": "hi"}), "a built-in block has this tag"),
            ("mine", json!({"type": "text"}), "has a `type` field"),
            ("mine", json!(3), "must be a JSON object, got: 3"),
        ] {
            let err = Custom::new(tag, data).unwrap_err().to_string();
            assert!(
                err.starts_with(&format!("custom block `{tag}`")) && err.contains(problem),
                "{err}"
            );
        }
        let text = json!({"type": "text", "text": "hi"});
        assert!(Custom::deserialize(&text).is_err(), "a built-in block is not a custom one");
    }

    #[test]
    fn an_image_and_a_document_are_their_source_and_a_tag() {
        let forms = [
            (Source::inline("a/b", b"xyz"), r#""media_type":"a/b","data":"eHl6""#),
            (Source::url("https://a.b/c"), r#""url":"https://a.b/c""#),
            (Source::file("anthropic", "file_1"), r#""api":"anthropic","file_id":"file_1""#),
            (Source::reference("s3://a/b"), r#""reference":"s3://a/b""#),
        ];
        for (source, json) in forms {
            let document = Document::new(source.clone());
            for (block, json) in [
                (Image::new(source).into(), format!(r#"{{"type":"image",{json}}}"#)),
                (document.clone().into(), format!(r#"{{"type":"attached_document",{json}}}"#)),
                (
                    document.with_title("t").into(),
                    format!(r#"{{"type":"attached_document","title":"t",{json}}}"#),
                ),
            ] {
                let block: Block = block;
                assert_eq!(serde_json::to_string(&block).unwrap(), json);
                assert_eq!(serde_json::from_str::<Block>(&json).unwrap(), block);
            }
        }
        for json in [r#"{"type":"image"}"#, r#"{"type":"attached_document","title":"t"}"#] {
            assert!(serde_json::from_str::<Block>(json).is_err(), "{json}");
        }
        let custom = r#"{"type":"document","source":{"type":"file","file_id":"f"}}"#;
        assert!(serde_json::from_str::<Block>(custom).unwrap().as_custom().is_some());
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
            assert_eq!(image.source, Source::inline(media_type, bytes));
        }
        for bytes in [&b""[..], b"<svg/>", b"RIFF\0\0\0\0WAVE"] {
            assert!(matches!(Image::from_bytes(bytes), Err(Error::UnsupportedImage)));
        }
    }
}
