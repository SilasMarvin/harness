//! Named skills for harness-core agents: descriptions in the system message, bodies loaded on
//! demand.
//!
//! A [`Skills`] catalog holds [`Skill`]s, each a name, a description and a body. The agent's
//! system message lists each skill's name and description, and the model loads a skill's body
//! when it needs it by calling `read_skill({"name": "review"})`. The application supplies the
//! catalog; nothing is discovered from the filesystem.
//!
//! A catalog is used in two places: [`Skills::instructions`] returns base instructions followed by
//! the description index, and the catalog itself is the `read_skill` tool. Give an agent both,
//! with `provider` any [`Provider`](harness_core::Provider):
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
//! use harness_policies::CONTINUE_PROMPT;
//! use harness_policies::Chat;
//! use harness_policies::OnMaxTokens;
//! use harness_policies::OnRefused;
//! use harness_policies::Turns;
//! use harness_skills::Skill;
//! use harness_skills::Skills;
//!
//! # async fn example(provider: Arc<dyn Provider>) -> Result<(), Box<dyn std::error::Error>> {
//! let skills = Skills::new([Skill {
//!     name: "review".into(),
//!     description: "Review Rust changes for correctness.".into(),
//!     body: "Trace changed behavior through its callers. Report concrete failures.".into(),
//! }])?;
//! let turns = Turns {
//!     on_max_tokens: OnMaxTokens::Continue {
//!         in_a_row: NonZeroU32::new(3).unwrap(),
//!         prompt: CONTINUE_PROMPT.into(),
//!     },
//!     max_turns: None,
//!     on_refused: OnRefused::Fail,
//!     max_tool_concurrency: NonZeroUsize::new(16).unwrap(),
//! };
//! let agent = Agent::new(provider, Arc::new(Chat::new(turns)))
//!     .instructions(skills.instructions("You are a Rust reviewer."))
//!     .tool(Arc::new(skills));
//! let harness = Harness::builder(Arc::new(NoopJournal)).build();
//! let handle = harness.spawn(agent).prompt("Review this change.").execute().await?;
//! let reply = handle.join().await?;
//! # Ok(())
//! # }
//! ```
//!
//! `Skills` is cheap to clone, and a clone reads the same catalog. Agents in one runtime can have
//! different catalogs, including different bodies under the same name. Here a main agent hands
//! reviews to a worker with skills of its own; the main agent knows the worker only by the
//! `TaskTool`'s name and description:
//!
//! ```
//! use std::num::NonZeroUsize;
//! use std::sync::Arc;
//!
//! use harness_core::Agent;
//! use harness_core::Provider;
//! use harness_policies::Chat;
//! use harness_policies::OnMaxTokens;
//! use harness_policies::OnRefused;
//! use harness_policies::Turns;
//! use harness_skills::Skill;
//! use harness_skills::Skills;
//! use harness_tools::TaskTool;
//!
//! # fn agents(provider: Arc<dyn Provider>) -> Result<(), harness_skills::BuildError> {
//! let skill = |name: &str, body: &str| Skill {
//!     name: name.into(),
//!     description: format!("How to {name}."),
//!     body: body.into(),
//! };
//! let main_skills = Skills::new([skill("plan", "List the steps before acting.")])?;
//! let worker_skills = Skills::new([skill("review", "Trace each change through its callers.")])?;
//! let chat = || {
//!     Arc::new(Chat::new(Turns {
//!         on_max_tokens: OnMaxTokens::Fail,
//!         max_turns: None,
//!         on_refused: OnRefused::Fail,
//!         max_tool_concurrency: NonZeroUsize::new(4).unwrap(),
//!     }))
//! };
//!
//! let worker = Agent::new(provider.clone(), chat())
//!     .instructions(worker_skills.instructions("You review changes."))
//!     .tool(Arc::new(worker_skills));
//! let review = TaskTool::new("review", "Review a change; pass the full diff.", worker);
//! let main = Agent::new(provider, chat())
//!     .instructions(main_skills.instructions("You plan and delegate."))
//!     .tool(Arc::new(main_skills))
//!     .tool(Arc::new(review));
//! # let _ = main;
//! # Ok(())
//! # }
//! ```
//!
//! [`Skills::new`] fails on an empty catalog and on blank or duplicate names, and an agent holding
//! two tools named `read_skill` fails to spawn with
//! [`Error::InvalidTools`](harness_core::Error::InvalidTools). `read_skill` takes exactly one
//! string `name`; an unknown name or invalid arguments fail the call, and a known name returns the
//! body unchanged. The index lists skills in name order and holds no bodies, so reordering the
//! catalog or changing only a body leaves the system message and the tool schema byte for byte
//! the same.
//!
//! On resume, add the catalog's tool again and pass `skills.instructions(base)` to
//! [`Agent::instructions`](harness_core::Agent::instructions): a resumed agent whose history
//! starts with a different system message gets this one, durably, so it sees the current
//! descriptions. Instructions held in any other message are the application's to migrate, with a
//! context update layer that replaces that message and takes the
//! [reasoning bound](harness_core::without_bound_thinking) to it out of the ones after.

#![warn(missing_docs)]

use std::collections::BTreeMap;
use std::sync::Arc;

use harness_core::Cx;
use harness_core::Tool;
use harness_core::ToolError;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;

/// A body advertised by a description and loaded by a stable name.
#[derive(Clone, Debug)]
pub struct Skill {
    /// Exact lookup name, unique within a catalog.
    pub name: String,
    /// What the skill does and when to use it, included in the system message.
    pub description: String,
    /// The skill's text, returned only when the model calls `read_skill` for this name.
    pub body: String,
}

/// An immutable, cheaply cloneable catalog of skills, and the `read_skill` tool that loads them.
///
/// Give an agent both halves: [`instructions`](Self::instructions) puts the descriptions in its
/// system message, and the catalog itself, added with
/// [`Agent::tool`](harness_core::Agent::tool), returns a skill's body when the model calls
/// `read_skill` with its exact, case-sensitive name. An unknown name or invalid arguments fail the
/// call. An agent that already has a tool named `read_skill` fails to spawn.
#[derive(Clone, Debug)]
pub struct Skills {
    catalog: Arc<Catalog>,
}

#[derive(Debug)]
struct Catalog {
    by_name: BTreeMap<String, Skill>,
    descriptions: String,
}

/// Why a catalog could not be built.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum BuildError {
    /// The catalog holds no skills.
    #[error("a skill catalog must hold at least one skill")]
    Empty,
    /// A lookup name is empty or contains only whitespace.
    #[error("skill name must not be empty")]
    EmptyName,
    /// Two skills have the same exact lookup name.
    #[error("duplicate skill name: {0}")]
    DuplicateName(String),
}

#[derive(Serialize)]
struct Description<'a> {
    name: &'a str,
    description: &'a str,
}

impl Skills {
    /// Build a catalog, rejecting an empty one and blank or duplicate names. Descriptions are
    /// rendered once in lexical name order, independent of input order. Bodies are excluded from
    /// the index.
    pub fn new(skills: impl IntoIterator<Item = Skill>) -> Result<Self, BuildError> {
        let mut by_name = BTreeMap::new();
        for skill in skills {
            if skill.name.trim().is_empty() {
                return Err(BuildError::EmptyName);
            }
            if by_name.contains_key(&skill.name) {
                return Err(BuildError::DuplicateName(skill.name));
            }
            by_name.insert(skill.name.clone(), skill);
        }
        if by_name.is_empty() {
            return Err(BuildError::Empty);
        }
        let entries: Vec<_> = by_name
            .values()
            .map(|skill| Description { name: &skill.name, description: &skill.description })
            .collect();
        let descriptions = format!(
            "Available skills (name and description). When a skill is relevant, call read_skill with its exact name to load its full instructions before using it.\n{}",
            serde_json::to_string_pretty(&entries).expect("skill descriptions serialize")
        );
        Ok(Self { catalog: Arc::new(Catalog { by_name, descriptions }) })
    }

    /// Compose `base` instructions and this catalog's descriptions, excluding skill bodies.
    ///
    /// Pass the text to [`Agent::instructions`](harness_core::Agent::instructions); a resumed
    /// agent whose history starts with a different system message gets this one, durably.
    pub fn instructions(&self, base: impl Into<String>) -> String {
        let mut instructions = base.into();
        if !instructions.is_empty() {
            instructions.push_str("\n\n");
        }
        instructions.push_str(&self.catalog.descriptions);
        instructions
    }
}

/// What `read_skill` takes.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReadSkillInput {
    /// The skill's exact name, as the system prompt lists it.
    pub name: String,
}

impl Tool for Skills {
    type Input = ReadSkillInput;
    type Output = String;

    fn name(&self) -> &str {
        "read_skill"
    }

    fn description(&self) -> &str {
        "Load the full instructions for an available skill by its exact name."
    }

    async fn call(&self, input: ReadSkillInput, _cx: Cx) -> Result<String, ToolError> {
        match self.catalog.by_name.get(&input.name) {
            Some(skill) => Ok(skill.body.clone()),
            None => Err(ToolError::message(format!("unknown skill: {}", input.name))),
        }
    }
}
