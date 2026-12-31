//! The HTTP half of a harness-core provider: sends a request and reads the reply the server
//! streams back.
//!
//! It suits any API that answers with [server-sent events][sse]. A provider writes two things
//! itself: how a [`ModelRequest`](harness_core::ModelRequest) becomes an HTTP request, and a
//! [`Reply`], which assembles the API's events into the reply. [`stream_reply`] does the rest:
//!
//! - It sends the request once, and closes the connection when the stream is dropped.
//! - It reads the same events however the bytes arrive, and bounds what a server can make it hold.
//! - It fails a response that ends before the reply does.
//! - It classifies error responses and reads how long the server asks to wait before a retry.
//!
//! [`client`] is the HTTP client to send with: it follows no redirects, so neither the prompt nor a
//! credential reaches a host the server names. [`Reader`] drives a [`Reply`] without a network, to
//! test it on any bytes. [`parse_tool_input`] and [`tool_input_object`] carry a tool call's
//! arguments from the reply and back into a request, valid or not. [`unsupported_source`] is the
//! error for an image or a document the API cannot be sent, and [`without_foreign_reasoning`] takes
//! out of a history the reasoning that only another API can read.
//!
//! ```no_run
//! use futures::stream::BoxStream;
//! use harness_core::Block;
//! use harness_core::Content;
//! use harness_core::Delta;
//! use harness_core::ModelRequest;
//! use harness_core::Provider;
//! use harness_core::ProviderError;
//! use harness_core::ProviderEvent;
//! use harness_core::StopReason;
//! use harness_core::Usage;
//! use harness_provider_http::Reply;
//! use harness_provider_http::stream_reply;
//!
//! struct Example {
//!     client: reqwest::Client,
//! }
//!
//! /// A reply whose events each hold a piece of text, until one holds `[DONE]`.
//! #[derive(Default)]
//! struct Text(String);
//!
//! impl Reply for Text {
//!     fn read(
//!         &mut self,
//!         data: &str,
//!         deltas: &mut Vec<Delta>,
//!     ) -> Result<Option<ProviderEvent>, ProviderError> {
//!         if data == "[DONE]" {
//!             let content: Content = vec![Block::text(std::mem::take(&mut self.0))];
//!             let (stop, usage) = (StopReason::EndTurn, Usage::default());
//!             return Ok(Some(ProviderEvent::Done { content, stop, usage }));
//!         }
//!         self.0.push_str(data);
//!         deltas.push(Delta::Text(data.into()));
//!         Ok(None)
//!     }
//! }
//!
//! impl Provider for Example {
//!     fn model(&self) -> &str {
//!         "example"
//!     }
//!
//!     fn complete(&self, request: ModelRequest) -> BoxStream<'static, ProviderEvent> {
//!         let prompt = request.messages.iter().map(|m| m.text()).collect::<Vec<_>>().join("\n");
//!         let request = self.client.post("https://api.example.com/complete").body(prompt);
//!         stream_reply(request, Text::default(), |error, _body| error)
//!     }
//! }
//!
//! # fn main() -> reqwest::Result<()> {
//! let provider = Example { client: harness_provider_http::client()? };
//! # Ok(())
//! # }
//! ```
//!
//! [sse]: https://html.spec.whatwg.org/multipage/server-sent-events.html

mod http;
mod media;
mod reader;
mod reasoning;
mod tool_input;

pub use http::client;
pub use http::stream_reply;
pub use media::unsupported_source;
pub use reader::Reader;
pub use reader::Reply;
pub use reasoning::without_foreign_reasoning;
pub use tool_input::parse_tool_input;
pub use tool_input::tool_input_object;
