//! Reference middleware for harness-core: Budget, TurnLimit, TurnWarning, Retry, Summarize,
//! LowerBlocks, ResolveMedia and SchemaValidation.
//!
//! Nothing here is installed by default: layer what you want onto an agent or the runtime with
//! `layer_spawn`, `layer_model`, `layer_tool`, or `layer_context`.
//!
//! Every middleware is constructed by value; wrap it in an `Arc` to layer it, and share that `Arc`
//! wherever one instance should serve several chains or agents.
//!
//! A runtime-wide layer applies to every agent in the runtime, sub-agents included; an agent's
//! layer applies to that agent only. With `provider` any
//! [`Provider`](harness_core::Provider):
//!
//! ```
//! use std::num::NonZeroU32;
//! use std::num::NonZeroUsize;
//! use std::sync::Arc;
//!
//! use harness_core::Agent;
//! use harness_core::Harness;
//! use harness_core::NoopJournal;
//! use harness_core::Provider;
//! use harness_middleware::Budget;
//! use harness_middleware::TurnLimit;
//! use harness_policies::Chat;
//! use harness_policies::OnMaxTokens;
//! use harness_policies::OnRefused;
//! use harness_policies::Turns;
//!
//! # async fn example(provider: Arc<dyn Provider>) -> harness_core::Result<()> {
//! // Agents at most 3 deep, and 500,000 tokens in total, none spent yet.
//! let budget = Arc::new(Budget::new().max_depth(3).max_total_tokens(500_000, 0));
//! let harness = Harness::builder(Arc::new(NoopJournal))
//!     .layer_spawn(budget.clone())
//!     .layer_model(budget)
//!     .build();
//!
//! let chat = Chat::new(Turns {
//!     on_max_tokens: OnMaxTokens::Fail,
//!     max_turns: NonZeroU32::new(32),
//!     on_refused: OnRefused::Fail,
//!     max_tool_concurrency: NonZeroUsize::new(16).unwrap(),
//! });
//! let agent = Agent::new(provider, Arc::new(chat)).layer_model(Arc::new(TurnLimit::new(16)));
//!
//! let reply = harness.spawn(agent).prompt("Go.").execute().await?.join().await?;
//! harness.shutdown().await;
//! # Ok(())
//! # }
//! ```

mod budget;
mod lower_blocks;
mod resolve_media;
mod retry;
mod schema;
mod summarize;
mod turn_limit;

pub use budget::Budget;
pub use lower_blocks::LowerBlocks;
pub use resolve_media::ResolveMedia;
pub use retry::Retry;
pub use schema::SchemaValidation;
pub use summarize::SUMMARY_INSTRUCTIONS;
pub use summarize::Summarize;
pub use summarize::SummarizeOptions;
pub use summarize::estimate_tokens;
pub use turn_limit::TurnLimit;
pub use turn_limit::TurnWarning;
