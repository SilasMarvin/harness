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
//! let agent = Agent::new(provider, Arc::new(Chat))
//!     .instructions(skills.instructions("You are a Rust reviewer."))
//!     .tool(Arc::new(skills));
//! let harness = Harness::builder().build();
//! let mut handle = harness.spawn(agent).prompt("Review this change.").execute().await?;
//! let reply = handle.join().await?;
//! # Ok(())
//! # }
//! ```
//!
//! Each catalog is supplied by the application and is itself its agent's `read_skill` tool.
//! Different agents can use different catalogs in the same runtime. No filesystem discovery or
//! runtime extension is needed.

#![warn(missing_docs)]

use std::collections::BTreeMap;
use std::sync::Arc;

use harness_core::Cx;
use harness_core::Tool;
use harness_core::ToolError;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;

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

/// An immutable, cheaply cloneable catalog of skills, and the `read_skill` tool that loads them.
///
/// Give an agent both halves: [`instructions`](Self::instructions) puts the descriptions in its
/// system prompt, and the catalog itself, added with
/// [`Agent::tool`](harness_core::Agent::tool), returns a skill's full prompt when the model calls
/// `read_skill` with its exact, case-sensitive name. An unknown name or invalid arguments fail the
/// call. An agent that already has a tool named `read_skill` fails to spawn.
///
/// Adding the tool for an empty catalog is harmless, since every read fails as unknown, but
/// leaving it out keeps the request's tools unchanged; the caller decides.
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
    /// Build a catalog, rejecting blank or duplicate names. Descriptions are rendered once in
    /// lexical name order, independent of input order. Prompt bodies are excluded from the index.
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

    /// Compose `base` instructions and this catalog's descriptions, excluding full prompt bodies.
    /// An empty catalog returns `base` unchanged.
    ///
    /// This does not update an agent: pass the text to
    /// [`Agent::instructions`](harness_core::Agent::instructions), which journals it at spawn, or
    /// have a policy put it in each request so a resumed agent sees the current catalog.
    /// Applications migrating a resumed agent's journaled instructions can use this text in a
    /// durable context update while retaining its conversation history.
    pub fn instructions(&self, base: impl Into<String>) -> String {
        let mut instructions = base.into();
        if !self.catalog.by_name.is_empty() {
            if !instructions.is_empty() {
                instructions.push_str("\n\n");
            }
            instructions.push_str(&self.catalog.descriptions);
        }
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
            Some(skill) => Ok(skill.prompt.clone()),
            None => Err(ToolError::message(format!("unknown skill: {}", input.name))),
        }
    }
}
