//! Named skills with descriptions in the system prompt and full instructions loaded on demand.
//!
//! ```no_run
//! use std::sync::Arc;
//!
//! use harness_core::Agent;
//! use harness_core::Harness;
//! use harness_policies::Chat;
//! use harness_skills::Skill;
//! use harness_skills::Skills;
//! use harness_testing::ScriptedProvider;
//!
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! let skills = Skills::new([Skill {
//!     name: "review".into(),
//!     description: "Review Rust changes for correctness.".into(),
//!     prompt: "Trace changed behavior through its callers. Report concrete failures.".into(),
//! }])?;
//! let provider = ScriptedProvider::new([]);
//! let agent = skills.attach(Agent::new(provider, Arc::new(Chat)), "You are a Rust reviewer.")?;
//! let harness = Harness::builder().build();
//! let mut handle = harness.spawn(agent).prompt("Review this change.").execute().await?;
//! let reply = handle.join().await?;
//! # Ok(())
//! # }
//! ```
//!
//! Each catalog is supplied by the application and bound to its agent's `read_skill` tool.
//! Different agents can use different catalogs in the same runtime. No filesystem discovery or
//! runtime extension is needed.

#![warn(missing_docs)]

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use harness_core::Agent;
use harness_core::Content;
use harness_core::Cx;
use harness_core::Tool;
use harness_core::text_content;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;
use serde_json::json;

const READ_SKILL: &str = "read_skill";

/// Instructions advertised by a description and loaded by a stable name.
#[derive(Clone, Debug)]
pub struct Skill {
    /// Exact lookup name, unique within a catalog.
    pub name: String,
    /// What the skill does and when to use it, included in the system prompt.
    pub description: String,
    /// Full instructions, returned only when the model calls `read_skill` for this name.
    pub prompt: String,
}

/// An immutable, cheaply cloneable catalog of skills.
#[derive(Clone, Debug)]
pub struct Skills {
    catalog: Arc<Catalog>,
}

#[derive(Debug)]
struct Catalog {
    by_name: BTreeMap<String, Skill>,
    descriptions: String,
}

/// A catalog or agent configuration that cannot be attached.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum Error {
    /// A lookup name is empty or contains only whitespace.
    #[error("skill name must not be empty")]
    EmptyName,
    /// Two skills have the same exact lookup name.
    #[error("duplicate skill name: {0}")]
    DuplicateName(String),
    /// The agent already has a tool named `read_skill`.
    #[error("agent already has a read_skill tool")]
    ReadSkillAlreadyRegistered,
}

#[derive(Serialize)]
struct Description<'a> {
    name: &'a str,
    description: &'a str,
}

impl Skills {
    /// Build a catalog, rejecting blank or duplicate names. Descriptions are rendered once in
    /// lexical name order, independent of input order. Prompt bodies are excluded from the index.
    pub fn new(skills: impl IntoIterator<Item = Skill>) -> Result<Self, Error> {
        let mut by_name = BTreeMap::new();
        for skill in skills {
            if skill.name.trim().is_empty() {
                return Err(Error::EmptyName);
            }
            if by_name.contains_key(&skill.name) {
                return Err(Error::DuplicateName(skill.name));
            }
            by_name.insert(skill.name.clone(), skill);
        }
        let descriptions = if by_name.is_empty() {
            String::new()
        } else {
            let entries: Vec<_> = by_name
                .values()
                .map(|skill| Description { name: &skill.name, description: &skill.description })
                .collect();
            format!(
                "Available skills (name and description). When a skill is relevant, call read_skill with its exact name to load its full instructions before using it.\n{}",
                serde_json::to_string_pretty(&entries).expect("skill descriptions serialize")
            )
        };
        Ok(Self { catalog: Arc::new(Catalog { by_name, descriptions }) })
    }

    /// Compose base instructions and this catalog's descriptions, excluding full prompt bodies.
    /// An empty catalog returns the supplied instructions unchanged.
    ///
    /// This does not update an agent. Applications migrating a resumed agent can use this text
    /// in a durable context update while retaining its conversation history.
    pub fn instructions(&self, instructions: impl Into<String>) -> String {
        let mut instructions = instructions.into();
        if !self.catalog.by_name.is_empty() {
            if !instructions.is_empty() {
                instructions.push_str("\n\n");
            }
            instructions.push_str(&self.catalog.descriptions);
        }
        instructions
    }

    /// Set `agent`'s system instructions to `instructions` followed by this catalog's descriptions,
    /// and register its `read_skill` tool. The supplied instructions replace any previously set on
    /// the agent. An empty catalog sets only those instructions and registers no tool.
    ///
    /// Rejects an agent already holding `read_skill`, including one previously attached to a
    /// catalog. Existing tools and middleware are retained. Names are case-sensitive.
    ///
    /// Instructions are journaled at spawn and retained by the reference summarizer. Resume keeps
    /// the journaled instructions rather than applying these again; attach the same catalog when
    /// resuming. A custom context policy decides whether to retain descriptions and loaded prompts.
    pub fn attach(&self, agent: Agent, instructions: impl Into<String>) -> Result<Agent, Error> {
        self.register_reader(agent.instructions(self.instructions(instructions)))
    }

    /// Register the catalog-bound `read_skill` tool without changing instructions or middleware.
    /// An empty catalog registers no tool. An existing `read_skill` tool is an error.
    ///
    /// Policies that compose their own system prompt can use this with [`Self::instructions`]
    /// on each request, including after resume, rather than storing a construction-time prompt.
    pub fn register_reader(&self, agent: Agent) -> Result<Agent, Error> {
        if agent.tools().iter().any(|tool| tool.name() == READ_SKILL) {
            return Err(Error::ReadSkillAlreadyRegistered);
        }
        if self.catalog.by_name.is_empty() {
            return Ok(agent);
        }
        Ok(agent.tool(Arc::new(ReadSkill(self.clone()))))
    }
}

struct ReadSkill(Skills);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadSkillInput {
    name: String,
}

#[async_trait]
impl Tool for ReadSkill {
    fn name(&self) -> &str {
        READ_SKILL
    }

    fn description(&self) -> &str {
        "Load the full instructions for an available skill by its exact name."
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {"name": {"type": "string"}},
            "required": ["name"],
            "additionalProperties": false
        })
    }

    async fn call(&self, input: Value, _cx: Cx) -> harness_core::Result<Content> {
        let input: ReadSkillInput = serde_json::from_value(input).map_err(|error| {
            harness_core::Error::Tool(format!("invalid read_skill arguments: {error}"))
        })?;
        let skill =
            self.0.catalog.by_name.get(&input.name).ok_or_else(|| {
                harness_core::Error::Tool(format!("unknown skill: {}", input.name))
            })?;
        Ok(text_content(skill.prompt.clone()))
    }
}
