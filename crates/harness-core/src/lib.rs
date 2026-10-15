//! Primitives, traits, and runtime for building LLM agents.
//!
//! A [`Harness`] is the runtime. It spawns each [`Agent`] (a [`Provider`], a [`Policy`], its
//! [`Tool`]s, and per-agent [`Middleware`]) and hands the policy a [`Session`], through which it
//! calls the model, dispatches tool calls, and reads its inbox. [`Middleware`] wraps four
//! operations: spawning an agent, updating its context before a model call, calling the model, and
//! calling a tool. The [`Journal`] durably records each agent's spawn, messages, completed model
//! calls, interrupts, and finish so it can be resumed; agents exchange [`Delivery`]s by id through
//! their inboxes. A subscription ([`Harness::subscribe`]) receives every [`Event`] emitted after
//! it subscribed, unless it falls behind, when it misses events and is told how many; it never
//! blocks an agent. Core holds no opinions: reference implementations live in other crates.
//!
//! See `docs/spec.md` in the repository for the layering, extension points, and guarantees, and
//! `docs/architecture.md` for how the pieces fit.
//!
//! # Example
//!
//! An agent with one tool, run to its answer. The policy is the simplest control loop: call the
//! model, run the tools it asks for, and stop when it asks for none; `harness_policies::Chat` is
//! the reference version. The provider is `harness_testing`'s scripted one, so this runs offline;
//! `harness_anthropic` and `harness_openai` provide real ones.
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
//! use harness_testing::{ScriptedProvider, Step};
//! use schemars::JsonSchema;
//! use serde::Deserialize;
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
//! let provider = Arc::new(ScriptedProvider::new([
//!     Step::tool_call("call-1", "add", serde_json::json!({"a": 2, "b": 3})),
//!     Step::text("2 + 3 = 5"),
//! ]));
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

mod agent;
mod cancel;
mod checkpoint;
mod content;
mod cx;
mod error;
mod event;
mod harness;
mod id;
mod interrupt;
mod journal;
mod lineage;
mod mailbox;
mod middleware;
mod policy;
mod provider;
mod router;
mod scope;
mod session;
mod spawn;
mod subscription;
mod terminal;
mod tool;
mod writer;

pub use agent::Agent;
pub use agent::AgentHandle;
pub use content::Block;
pub use content::Content;
pub use content::Image;
pub use content::Json;
pub use content::Message;
pub use content::RedactedThinking;
pub use content::Role;
pub use content::Text;
pub use content::Thinking;
pub use content::ToolResult;
pub use content::ToolUse;
pub use content::UnknownBlock;
pub use content::block_type;
pub use content::clone_content;
pub use content::deserialize_content;
pub use content::json_content;
pub use content::render_text;
pub use content::text_content;
pub use cx::Cx;
pub use error::CancelCause;
pub use error::Error;
pub use error::Limit;
pub use error::Result;
pub use error::ToolError;
pub use event::AgentFinished;
pub use event::AgentSpawned;
pub use event::ContextCheckpoint;
pub use event::Custom;
pub use event::CustomEvent;
pub use event::DeliveryDropped;
pub use event::DropReason;
pub use event::Event;
pub use event::Interrupted;
pub use event::Lagged;
pub use event::MessageAppended;
pub use event::ModelAttemptFailed;
pub use event::ModelAttemptStarted;
pub use event::ModelCallCompleted;
pub use event::ModelCallFailed;
pub use event::ModelCallStarted;
pub use event::TextDelta;
pub use event::ThinkingDelta;
pub use event::ToolCallCompleted;
pub use event::ToolCallOrigin;
pub use event::ToolCallStarted;
pub use event::ToolInputDelta;
pub use event::UnknownEvent;
pub use harness::Harness;
pub use harness::HarnessBuilder;
pub use harness::LiveAgent;
pub use id::AgentId;
pub use journal::ConsumerCursors;
pub use journal::Journal;
pub use journal::JournalRead;
pub use journal::NoopJournal;
pub use journal::Record;
pub use journal::history;
pub use journal::is_open;
pub use journal::now_millis;
pub use journal::usage;
pub use lineage::Lineage;
pub use mailbox::Delivery;
pub use mailbox::Endpoint;
pub use mailbox::Mailbox;
pub use middleware::ContextUpdate;
pub use middleware::ContextUpdateReq;
pub use middleware::LastReply;
pub use middleware::Middleware;
pub use middleware::ModelCall;
pub use middleware::ModelCallReq;
pub use middleware::Next;
pub use middleware::Operation;
pub use middleware::Outcome;
pub use middleware::Spawn;
pub use middleware::SpawnReq;
pub use middleware::Terminal;
pub use middleware::ToolCall;
pub use middleware::ToolCallReq;
pub use policy::Policy;
pub use provider::AgentUsage;
pub use provider::Delta;
pub use provider::ModelParams;
pub use provider::Provider;
pub use provider::ProviderError;
pub use provider::ProviderErrorKind;
pub use provider::ProviderEvent;
pub use provider::Request;
pub use provider::StopReason;
pub use provider::ToolChoice;
pub use provider::ToolSpec;
pub use provider::Usage;
pub use session::HistorySnapshot;
pub use session::Session;
pub use spawn::Lifetime;
pub use spawn::ResumeBuilder;
pub use spawn::SpawnBuilder;
pub use subscription::Events;
pub use tool::DynTool;
pub use tool::Empty;
pub use tool::Part;
pub use tool::Tool;
pub use tool::ToolOutput;
pub use tool::ToolSet;
pub use tool::ToolValue;
pub use tool::Unanswered;
pub use tool::input_schema_for;
