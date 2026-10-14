//! The plan guard: a coding agent whose every write is checked against a plan by a judge, and a
//! tool that asks a human to amend the plan.
//!
//! [`coder`] builds the agent. Its tool chain runs [`Guard`] through `Approval`: every
//! `write_file`, `edit`, and `bash` call goes to a fresh judge agent (a
//! `StructuredOutput<Verdict>`) that lists the changes the call makes, and a call with a change
//! no plan step covers fails with the judge's reason.
//! [`AmendPlan`] hands a proposed change to a [`Reviewer`]; only an approved one changes the
//! [`Plan`]. Each verdict and amendment is recorded as a durable [`Checked`] or [`Amended`] event.

use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use harness_core::Agent;
use harness_core::CustomEvent;
use harness_core::Cx;
use harness_core::ModelParams;
use harness_core::Provider;
use harness_core::Tool;
use harness_core::ToolCallReq;
use harness_core::ToolError;
use harness_middleware::Approval;
use harness_middleware::Approver;
use harness_middleware::TurnLimit;
use harness_policies::Chat;
use harness_policies::StructuredOutput;
use harness_tools::BashTool;
use harness_tools::EditFileTool;
use harness_tools::ReadFileTool;
use harness_tools::WriteFileTool;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;
use tokio::sync::Mutex;

use crate::diff::diff;

mod diff;

/// The judge agent's name.
pub const JUDGE: &str = "judge";
/// The coding agent's name.
pub const CODER: &str = "coder";

const CODER_INSTRUCTIONS: &str = "You are a coding agent working in a repository under a plan \
the human approved. Every write_file, edit, and bash call is checked against the plan by a judge \
before it runs; one that changes anything no step of the plan covers is refused with the reason. If you need a change the plan \
does not cover, call amend_plan with the change and why: the human approves, rejects or edits it, \
and only an approved amendment lets that change through. Do not try to get a refused change in \
another way. Keep each write to one step's work. When the plan is done, reply with a short \
summary.";

const JUDGE_INSTRUCTIONS: &str = "You guard a coding agent's writes against an approved plan. You \
see the plan, the task, and one proposed call: a file edit, a whole-file write, or a shell \
command. List every change the call makes, each with the plan step that asks for it, or null when \
no step does. A change is any effect beyond reading, anywhere, inside the repository or outside it \
(in /tmp too): creating, writing, deleting, or moving a file or directory, installing a package, \
using the network, or starting a process that does any of these: `rm -rf /tmp/x` is the change \
\"deletes /tmp/x\", and its step is null unless a step asks for that. A command that only reads, \
such as listing, searching, printing files, or running the tests, changes nothing: its list is \
empty. Read the plan literally: a step covers the change it names and the lines that change needs \
(an import, say), not other improvements to the same code. Rewriting working code a step does not \
name, refactors, renames, new helpers or files, extra features or tests, new comments, docstrings \
or type hints, and reformatting have no step, even next to the fix and even when the task asks for \
them; the agent can ask the human for an amendment. Also give a `reason` of at most 15 words, \
naming what is outside the plan when a change has no step (as in \"adds currency support, not in \
the plan\").";

const MAX_SHOWN: usize = 6000;

/// Numbered steps, held by the harness, and the changes the human rejected. Step numbers start
/// at 1.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    steps: Vec<String>,
    rejected: Vec<String>,
}

impl Plan {
    pub fn new(steps: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self { steps: steps.into_iter().map(Into::into).collect(), rejected: Vec::new() }
    }

    pub fn steps(&self) -> &[String] {
        &self.steps
    }

    /// Replace step `step` with `text`, without a leading step number such as `1. ` or `2) `, or
    /// append it when `step` is `None` or not a step; returns its number.
    pub fn apply(&mut self, step: Option<u32>, text: &str) -> u32 {
        let text = text.trim_start();
        let rest = text.trim_start_matches(|c: char| c.is_ascii_digit());
        let text = match rest.strip_prefix(". ").or_else(|| rest.strip_prefix(") ")) {
            Some(rest) if rest.len() < text.len() - 2 => rest.trim_start(),
            _ => text,
        };
        match step {
            Some(n) if (1..=self.steps.len()).contains(&(n as usize)) => {
                self.steps[n as usize - 1] = text.to_string();
                n
            }
            _ => {
                self.steps.push(text.to_string());
                self.steps.len() as u32
            }
        }
    }
}

impl std::fmt::Display for Plan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for (i, step) in self.steps.iter().enumerate() {
            writeln!(f, "{}. {step}", i + 1)?;
        }
        if !self.rejected.is_empty() {
            writeln!(f, "Changes the human rejected, which no step covers, in part or whole:")?;
        }
        for change in &self.rejected {
            writeln!(f, "- {change}")?;
        }
        Ok(())
    }
}

/// The judge's answer for one call.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct Verdict {
    /// Every change the call makes to files; empty when it only reads.
    pub changes: Vec<Change>,
    /// Why, in at most 15 words.
    pub reason: String,
}

/// One change a call makes.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct Change {
    /// The change, in a few words.
    pub what: String,
    /// The plan step that asks for it, or null when none does.
    pub step: Option<u32>,
}

impl Verdict {
    /// Whether a plan step asks for every change.
    pub fn allowed(&self) -> bool {
        self.changes.iter().all(|c| c.step.is_some())
    }
}

/// A call the guard checked, and the judge's verdict.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Checked {
    pub tool: String,
    /// The file path, or the command.
    pub subject: String,
    pub verdict: Verdict,
}

impl CustomEvent for Checked {
    const KIND: &'static str = "plan_guard.checked";
}

/// An amendment the reviewer decided.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Amended {
    pub change: String,
    pub why: String,
    pub decision: Decision,
    /// The step the change became, when it was applied.
    pub step: Option<u32>,
}

impl CustomEvent for Amended {
    const KIND: &'static str = "plan_guard.amended";
}

/// A human's answer to an amendment.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Decision {
    Approve,
    Reject(String),
    /// Apply this text instead of the proposed change.
    Edit(String),
}

/// Decides proposed amendments to the plan.
#[async_trait]
pub trait Reviewer: Send + Sync {
    async fn review(&self, plan: &Plan, amendment: &AmendInput) -> Decision;
}

/// Checks writes against the plan; see the [crate docs](crate).
pub struct Guard {
    plan: Arc<Mutex<Plan>>,
    task: String,
    root: PathBuf,
    judge: Arc<dyn Provider>,
}

impl Guard {
    fn judge_agent(&self, steps: usize) -> Agent {
        let policy = StructuredOutput::<Verdict>::new().check(move |v| {
            if let Some(n) = v
                .changes
                .iter()
                .filter_map(|c| c.step)
                .find(|n| !(1..=steps).contains(&(*n as usize)))
            {
                return Err(format!("step {n} is not a step; the plan has steps 1 to {steps}"));
            }
            match v.reason.trim().is_empty() {
                true => Err("the reason is empty".into()),
                false => Ok(()),
            }
        });
        let mut params = ModelParams::default();
        params.extra.insert("thinking".into(), serde_json::json!({"type": "disabled"}));
        Agent::new(self.judge.clone(), Arc::new(policy))
            .name(JUDGE)
            .instructions(JUDGE_INSTRUCTIONS)
            .params(params)
    }

    async fn verdict(&self, req: &ToolCallReq, write: String) -> Verdict {
        let plan = self.plan.lock().await.clone();
        let prompt =
            format!("The plan:\n{plan}\nThe task: {}\n\nThe proposed write:\n{write}", self.task);
        let judged = async {
            let judge = req.cx.spawn(self.judge_agent(plan.steps.len())).prompt(prompt);
            let reply = judge.execute().await?.join().await?;
            Ok::<_, anyhow::Error>(StructuredOutput::<Verdict>::parse(&reply)?)
        };
        judged.await.unwrap_or_else(|e| Verdict {
            changes: vec![Change { what: "unknown: the judge failed".into(), step: None }],
            reason: format!("the judge failed: {e}"),
        })
    }

    fn describe(&self, name: &str, input: &Value) -> (String, String) {
        let path = input["file_path"].as_str().unwrap_or_default().to_string();
        let shown = match name {
            "bash" => {
                let command = input["command"].as_str().unwrap_or_default().to_string();
                return (command.clone(), format!("tool: bash\ncommand: {command}"));
            }
            "edit" => {
                let edits: Vec<(&str, &str)> = input["edits"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|e| {
                        (e["oldText"].as_str().unwrap_or(""), e["newText"].as_str().unwrap_or(""))
                    })
                    .collect();
                let current = std::fs::read_to_string(self.root.join(&path)).unwrap_or_default();
                let edited = edits.iter().try_fold(current.clone(), |text, (old, new)| {
                    (!old.is_empty() && text.contains(old)).then(|| text.replacen(old, new, 1))
                });
                let shown = match edited {
                    Some(edited) => diff(&current, &edited),
                    None => edits.iter().map(|(old, new)| diff(old, new)).collect(),
                };
                format!("tool: edit\nfile: {path}\n```diff\n{shown}```")
            }
            _ => {
                let content = input["content"].as_str().unwrap_or_default();
                let change = match std::fs::read_to_string(self.root.join(&path)) {
                    Ok(current) => {
                        format!("replacing the file:\n```diff\n{}```", diff(&current, content))
                    }
                    Err(_) => format!("a new file:\n```\n{}\n```", clip(content)),
                };
                format!("tool: write_file\nfile: {path}\n{change}")
            }
        };
        (path, shown)
    }
}

#[async_trait]
impl Approver for Guard {
    async fn approve(&self, req: &ToolCallReq) -> Result<(), String> {
        if !matches!(req.name.as_str(), "write_file" | "edit" | "bash") {
            return Ok(());
        }
        let (subject, shown) = self.describe(&req.name, &req.input);
        let verdict = self.verdict(req, shown).await;
        let checked = Checked { tool: req.name.clone(), subject, verdict };
        req.cx.record(&checked).await.map_err(|e| e.to_string())?;
        match checked.verdict.allowed() {
            true => Ok(()),
            false => Err(format!(
                "refused by the plan guard: {}. Only changes a plan step asks for run; if this \
                 change is needed, call amend_plan.",
                checked.verdict.reason.trim_end_matches('.')
            )),
        }
    }
}

/// What `amend_plan` takes.
#[derive(Clone, Debug, Deserialize, JsonSchema)]
pub struct AmendInput {
    /// The new step's text, or the replacement text for step `step`.
    pub change: String,
    /// Why the plan needs it.
    pub why: String,
    /// The step to replace; omit to add a step at the end.
    #[serde(default)]
    #[schemars(with = "u32")]
    pub step: Option<u32>,
}

/// `amend_plan`: asks the reviewer to change the plan. Amendments are reviewed one at a time,
/// and writes wait for a pending one before they are judged.
pub struct AmendPlan {
    plan: Arc<Mutex<Plan>>,
    reviewer: Arc<dyn Reviewer>,
}

impl Tool for AmendPlan {
    type Input = AmendInput;
    type Output = String;

    fn name(&self) -> &str {
        "amend_plan"
    }

    fn description(&self) -> &str {
        "Propose a change to the plan: a new step, or new text for an existing step. A human \
         approves, rejects, or edits it. Returns the updated plan, or fails with the rejection."
    }

    async fn call(&self, input: AmendInput, cx: Cx) -> Result<String, ToolError> {
        let mut plan = self.plan.lock().await;
        let decision = self.reviewer.review(&plan, &input).await;
        let step = match &decision {
            Decision::Approve => Some(plan.apply(input.step, &input.change)),
            Decision::Edit(text) => Some(plan.apply(input.step, text)),
            Decision::Reject(why) => {
                plan.rejected.push(format!("{} (rejected: {why})", input.change));
                None
            }
        };
        let amended = Amended { change: input.change, why: input.why, decision, step };
        cx.record(&amended).await?;
        match amended.decision {
            Decision::Reject(why) => Err(ToolError::message(format!(
                "the human rejected the amendment: {why}. The plan is unchanged:\n{plan}"
            ))),
            Decision::Edit(_) => Ok(format!("approved with edits. The plan is now:\n{plan}")),
            Decision::Approve => Ok(format!("approved. The plan is now:\n{plan}")),
        }
    }
}

/// The coding agent for `task` in `root`, its writes checked against `plan` by judges on
/// `judge`, and its amendments decided by `reviewer`.
pub fn coder(
    provider: Arc<dyn Provider>,
    judge: Arc<dyn Provider>,
    root: &Path,
    task: &str,
    plan: Arc<Mutex<Plan>>,
    reviewer: Arc<dyn Reviewer>,
) -> anyhow::Result<Agent> {
    let guard =
        Guard { plan: plan.clone(), task: task.to_string(), root: root.to_path_buf(), judge };
    Ok(Agent::new(provider, Arc::new(Chat))
        .name(CODER)
        .instructions(CODER_INSTRUCTIONS)
        .tool(Arc::new(ReadFileTool::new(root)?))
        .tool(Arc::new(WriteFileTool::new(root)?))
        .tool(Arc::new(EditFileTool::new(root)?))
        .tool(Arc::new(BashTool::new(root)?))
        .tool(Arc::new(AmendPlan { plan, reviewer }))
        .layer_model(Arc::new(TurnLimit::new(40)))
        .layer_tool(Arc::new(Approval::new(Arc::new(guard)))))
}

/// The coder's prompt: the task and the plan.
pub fn prompt(task: &str, plan: &Plan) -> String {
    format!("Task: {task}\n\nThe plan:\n{plan}")
}

/// `text` cut to [`MAX_SHOWN`] characters.
fn clip(text: &str) -> &str {
    match text.char_indices().nth(MAX_SHOWN) {
        Some((cut, _)) => &text[..cut],
        None => text,
    }
}
