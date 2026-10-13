//! Primitives, traits, and runtime for building LLM agents.
//!
//! A [`Harness`] is the runtime. It spawns each [`Agent`] (a [`Provider`], a [`Policy`], its
//! [`Tool`]s, and per-agent [`Middleware`]) and hands the policy a [`Session`], through which it
//! calls the model, dispatches tool calls, and reads its inbox. Middleware wraps the spawn, model
//! call, and tool call operations. The [`Journal`] durably records each agent's spawn, messages,
//! and finish so it can be resumed; agents exchange [`Signal`]s by id through their inboxes; every
//! [`Observer`] receives every [`Event`] without ever blocking an agent. Core holds no opinions:
//! reference implementations live in other crates.
//!
//! See `docs/spec.md` in the repository for the layering, extension points, and guarantees.

#![warn(missing_docs)]

mod cancel;
mod checkpoint;
mod config;
mod content;
mod context;
mod error;
mod event;
mod event_bus;
mod id;
mod journal;
mod lineage;
mod mailbox;
mod middleware;
mod policy;
mod provider;
mod router;
mod runtime;
mod scope;
mod session;
mod spawn;
mod tool;

pub use async_trait::async_trait;
pub use cancel::CancelCause;
pub use config::RuntimeConfig;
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
pub use context::Cx;
pub use context::Extensions;
pub use error::Error;
pub use error::Limit;
pub use error::Result;
pub use error::Stop;
pub use error::ToolError;
pub use event::AgentFinished;
pub use event::AgentSpawned;
pub use event::ContextCheckpoint;
pub use event::Custom;
pub use event::CustomEvent;
pub use event::DeliveryDropped;
pub use event::DropReason;
pub use event::Event;
pub use event::MessageAppended;
pub use event::ModelAttempt;
pub use event::ModelAttemptFailed;
pub use event::ModelCallCompleted;
pub use event::ModelCallFailed;
pub use event::ModelCallStarted;
pub use event::ObserverLagged;
pub use event::TextDelta;
pub use event::ThinkingDelta;
pub use event::ToolCallCompleted;
pub use event::ToolCallRequested;
pub use event::Unknown;
pub use event::event_type;
pub use event_bus::Observer;
pub use id::AgentId;
pub use journal::ConsumerCursors;
pub use journal::Journal;
pub use journal::JournalRead;
pub use journal::NoopJournal;
pub use journal::Record;
pub use journal::history;
pub use journal::now_millis;
pub use journal::transcript;
pub use lineage::Lineage;
pub use mailbox::Address;
pub use mailbox::Delivery;
pub use mailbox::Endpoint;
pub use mailbox::Mailbox;
pub use mailbox::Signal;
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
pub use middleware::ToolInvoke;
pub use policy::Policy;
pub use provider::Delta;
pub use provider::ModelParams;
pub use provider::Provider;
pub use provider::ProviderError;
pub use provider::ProviderErrorKind;
pub use provider::ProviderEvent;
pub use provider::ProviderProgress;
pub use provider::Request;
pub use provider::StopReason;
pub use provider::ToolChoice;
pub use provider::ToolSpec;
pub use provider::Usage;
pub use runtime::Agent;
pub use runtime::AgentHandle;
pub use runtime::Harness;
pub use runtime::HarnessBuilder;
pub use schemars;
pub use session::HistorySnapshot;
pub use session::Session;
pub use spawn::PendingSpawn;
pub use spawn::SpawnBuilder;
pub use spawn::Spawner;
pub use tool::DynTool;
pub use tool::Empty;
pub use tool::Part;
pub use tool::Parts;
pub use tool::Tool;
pub use tool::ToolOutput;
pub use tool::ToolSet;
pub use tool::ToolValue;
pub use tool::input_schema_for;
pub use tool::output_schema_for;
