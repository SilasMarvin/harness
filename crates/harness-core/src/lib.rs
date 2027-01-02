//! A runtime for LLM agents, extended through traits for providers, policies, tools, middleware
//! and journals.
//!
//! A [`Harness`] is the runtime. It spawns each [`Agent`] (a [`Provider`], a [`Policy`], its
//! [`Tool`]s, and per-agent [`Middleware`](middleware::Middleware)) and hands the policy a
//! [`Session`], through which it calls the model, dispatches tool calls, and reads its inbox.
//! Middleware wraps four operations: spawning an agent, updating its history before a model call,
//! calling the model, and calling a tool. The [`Journal`] durably records each agent's durable
//! events (see [`Event::is_durable`]) so the agent can be resumed; agents send each other
//! [`Delivery`]s by id, through their inboxes, which are not journaled. A subscription
//! ([`Harness::subscribe`]) receives every [`Event`] emitted after it subscribed, unless it falls
//! behind, when it misses events and is told how many; it never blocks an agent. Core holds no
//! opinions: reference implementations live in other crates.
//!
//! `docs/spec.md` in the repository states the layering, extension points, and guarantees, and
//! `docs/architecture.md` defines the vocabulary and shows how the pieces fit.
//!
//! # Locks of your own
//!
//! Core holds none of its locks while it runs code of yours, so that code may call back into core:
//! the wakers of tasks that wait on it, the drops of values it was given, the `Serialize` of a
//! [`CustomEvent`](event::CustomEvent). Much of it runs on the thread that calls core, before the
//! call returns, so it deadlocks if it takes a lock that the caller holds.
//!
//! A call into core waits for code of yours on another thread in one case. One that cancels tokens,
//! as a cancel, an interrupt, a shutdown and the drop of one of core's futures may, or that gives
//! one out, waits for the wakers that another thread runs as it cancels the same ones. See
//! [`Cx::cancel_token`].
//!
//! # The order of JSON keys
//!
//! The default feature `preserve_order` turns on serde_json's, for every `serde_json::Map` in the
//! program: a tool's schema lists its fields as its Rust struct does, which is the order a model
//! tends to write them in, and a model sees its own calls as it wrote them. A program whose own
//! maps must stay sorted depends on this crate with `default-features = false`, and the schemas
//! and calls are sorted too. Journals written with and without it load alike.
//!
//! # Where to start
//!
//! - Running agents: [`Harness`], [`Agent`], [`SpawnBuilder`], [`AgentHandle`], [`Lifetime`].
//! - Writing a policy: [`Policy`], [`Session`], [`Outcome`], [`Cx`].
//! - Tools: [`Tool`], [`DynTool`], [`ToolValue`], [`ToolError`], [`ToolErrorKind`].
//! - Middleware: the [`middleware`] module, with [`Middleware`](middleware::Middleware),
//!   [`Next`](middleware::Next), and the four operations and their requests.
//! - Messaging: [`Endpoint`], [`InboxReservation`], [`Delivery`].
//! - Journals and events: [`Journal`], [`JournalRead`], [`Record`], [`Event`], [`Events`], and the
//!   [`event`] module's payloads.
//! - Content: [`Message`], [`Block`], [`Content`], and [`CustomBlock`] for a block type of your
//!   own.
//!
//! [`Tool::call`] is a native `async fn`; implement [`Policy`],
//! [`Middleware`](middleware::Middleware) and [`Journal`] with `#[async_trait]`.
//!
//! # Example
//!
//! An agent with one tool, run to its answer. The policy is the simplest control loop: call the
//! model, run the tools it asks for, and stop when it asks for none; `harness_policies::Chat` is
//! the reference version. `scripted` stands in for a provider, replaying the replies it is given so
//! this runs offline; `harness_anthropic`, `harness_openai` and `harness_gemini` provide real ones.
//!
//! ```
//! use std::borrow::Cow;
//! use std::num::NonZeroUsize;
//! use std::sync::Arc;
//!
//! use async_trait::async_trait;
//! use harness_core::{
//!     Agent, Cx, Harness, Message, NoopJournal, Policy, Result, Session, Tool, ToolError,
//! };
//! use schemars::JsonSchema;
//! use serde::Deserialize;
//! # use futures::stream::BoxStream;
//! # use harness_core::{Block, ModelRequest, Provider, ProviderEvent, StopReason, Text, ToolUse};
//! # struct Scripted(std::sync::Mutex<std::collections::VecDeque<ProviderEvent>>);
//! # impl Provider for Scripted {
//! #     fn model(&self) -> &str {
//! #         "scripted"
//! #     }
//! #     fn complete(&self, _: ModelRequest) -> BoxStream<'static, ProviderEvent> {
//! #         let reply = self.0.lock().unwrap().pop_front().expect("a scripted reply");
//! #         Box::pin(futures::stream::iter([reply]))
//! #     }
//! # }
//! # fn scripted(replies: impl IntoIterator<Item = ProviderEvent>) -> Arc<Scripted> {
//! #     Arc::new(Scripted(std::sync::Mutex::new(replies.into_iter().collect())))
//! # }
//! # fn reply(block: impl Into<Block>, stop: StopReason) -> ProviderEvent {
//! #     ProviderEvent::Done { content: vec![block.into()], stop, usage: Default::default() }
//! # }
//! # fn text(text: &str) -> ProviderEvent {
//! #     reply(Text { text: text.into() }, StopReason::EndTurn)
//! # }
//! # fn tool_use(id: &str, name: &str, input: serde_json::Value) -> ProviderEvent {
//! #     reply(ToolUse { id: id.into(), name: name.into(), input }, StopReason::ToolUse)
//! # }
//!
//! #[derive(Deserialize, JsonSchema)]
//! struct Add {
//!     a: i64,
//!     b: i64,
//! }
//!
//! struct Adder;
//!
//! impl Tool for Adder {
//!     type Input = Add;
//!     type Output = i64;
//!     fn name(&self) -> &str {
//!         "add"
//!     }
//!     fn description(&self) -> &str {
//!         "Add two integers."
//!     }
//!     async fn call(&self, input: Add, _cx: Cx) -> Result<i64, ToolError> {
//!         Ok(input.a + input.b)
//!     }
//! }
//!
//! struct UntilDone {
//!     max_tool_concurrency: NonZeroUsize,
//! }
//!
//! #[async_trait]
//! impl Policy for UntilDone {
//!     fn name(&self) -> Cow<'static, str> {
//!         "UntilDone".into()
//!     }
//!
//!     async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
//!         loop {
//!             let request = session.build_request().await?;
//!             let outcome = session.step(request, self.max_tool_concurrency).await?;
//!             if outcome.tool_uses().is_empty() {
//!                 return Ok(outcome.message);
//!             }
//!         }
//!     }
//! }
//!
//! # #[tokio::main(flavor = "current_thread")]
//! # async fn main() -> Result<()> {
//! let provider = scripted([
//!     tool_use("call-1", "add", serde_json::json!({"a": 2, "b": 3})),
//!     text("2 + 3 = 5"),
//! ]);
//! let policy = UntilDone { max_tool_concurrency: NonZeroUsize::new(4).unwrap() };
//! let agent = Agent::new(provider, Arc::new(policy)).tool(Arc::new(Adder));
//!
//! let harness = Harness::builder(Arc::new(NoopJournal)).build();
//! let handle = harness.spawn(agent).prompt("What is 2 + 3?").execute().await?;
//! assert_eq!(handle.join().await?.text(), "2 + 3 = 5");
//! harness.shutdown().await;
//! # Ok(())
//! # }
//! ```

#![warn(missing_docs)]

mod after;
mod agent;
mod ask;
mod attempt;
mod call_agent;
mod content;
mod cx;
pub mod depth;
mod driver;
mod error;
pub mod event;
mod event_json;
mod executor;
mod foreign;
mod harness;
mod id;
mod interrupt;
mod journal;
mod last_run;
mod lineage;
mod mailbox;
pub mod middleware;
mod open_name;
mod policy;
mod provider;
mod router;
mod session;
mod shape;
mod spawn;
mod subscription;
mod terminal;
mod tool;
mod watched;

pub use agent::Agent;
pub use agent::AgentHandle;
pub use call_agent::CallAgentBuilder;
pub use call_agent::Ended;
pub use content::Block;
pub use content::Content;
pub use content::Custom;
pub use content::CustomBlock;
pub use content::Document;
pub use content::Image;
pub use content::Json;
pub use content::Message;
pub use content::RedactedThinking;
pub use content::Role;
pub use content::Source;
pub use content::Text;
pub use content::Thinking;
pub use content::ToolResult;
pub use content::ToolUse;
pub use content::json_content;
pub use content::render_text;
pub use content::text_content;
pub use content::without_bound_thinking;
pub use cx::Cx;
pub use error::CancelCause;
pub use error::Error;
pub use error::ErrorKind;
pub use error::Limit;
pub use error::Result;
pub use error::ToolError;
pub use error::ToolErrorKind;
pub use event::RunEnd;
pub use event::RunFailure;
pub use executor::Executor;
pub use executor::TokioExecutor;
pub use harness::Harness;
pub use harness::HarnessBuilder;
pub use harness::LiveAgent;
pub use id::AgentId;
pub use interrupt::Interrupt;
pub use interrupt::Interrupting;
pub use journal::ConsumerCursors;
pub use journal::Journal;
pub use journal::JournalRead;
pub use journal::NoopJournal;
pub use journal::Record;
pub use journal::history;
pub use journal::now_millis;
pub use journal::usage;
pub use last_run::LastRun;
pub use lineage::Lineage;
pub use mailbox::Delivery;
pub use mailbox::DeliveryId;
pub use mailbox::Endpoint;
pub use mailbox::InboxReservation;
pub use policy::Policy;
pub use provider::AgentUsage;
pub use provider::Delta;
pub use provider::Effort;
pub use provider::ModelParams;
pub use provider::ModelRequest;
pub use provider::Provider;
pub use provider::ProviderError;
pub use provider::ProviderErrorKind;
pub use provider::ProviderEvent;
pub use provider::StopReason;
pub use provider::ToolChoice;
pub use provider::ToolSpec;
pub use provider::Usage;
pub use session::HistorySnapshot;
pub use session::LastReply;
pub use session::Outcome;
pub use session::Session;
pub use spawn::Lifetime;
pub use spawn::ResumeBuilder;
pub use spawn::SpawnBuilder;
pub use subscription::Event;
pub use subscription::Events;
pub use tool::DynTool;
pub use tool::Empty;
pub use tool::Part;
pub use tool::Tool;
pub use tool::ToolOutput;
pub use tool::ToolSet;
pub use tool::ToolValue;
pub use tool::UnansweredCall;
pub use tool::input_schema_for;
