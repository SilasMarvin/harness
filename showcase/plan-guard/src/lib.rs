//! The plan guard: a coding agent whose every write is checked against a plan by a judge, and a
//! tool that asks a human to amend the plan.
//!
//! [`coder`] builds the agent. [`Guard`] is tool middleware: every `write_file`, `edit`, and
//! `bash` call goes to a fresh judge agent (a `StructuredOutput<Verdict>`) that lists the changes
//! the call makes, and a call with a change no plan step covers fails with the judge's reason
//! before it runs. The judge sees all of the call: one too large to show whole fails too.
//! [`AmendPlan`] hands a proposed change to a [`Reviewer`]; only an approved one changes the
//! [`Plan`]. Each verdict and amendment is recorded as a durable [`Checked`] or [`Amended`] event.

use std::io::ErrorKind;
use std::num::NonZeroU32;
use std::num::NonZeroUsize;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use harness_core::Agent;
use harness_core::Cx;
use harness_core::Lifetime;
use harness_core::ModelParams;
use harness_core::Provider;
use harness_core::Tool;
use harness_core::ToolError;
use harness_core::ToolValue;
use harness_core::event::CustomEvent;
use harness_core::middleware::Middleware;
use harness_core::middleware::Next;
use harness_core::middleware::ToolCall;
use harness_core::middleware::ToolCallReq;
use harness_policies::CONTINUE_PROMPT;
use harness_policies::Chat;
use harness_policies::OnMaxTokens;
use harness_policies::StructuredOutput;
use harness_policies::Turns;
use harness_tools::BashOptions;
use harness_tools::BashTool;
use harness_tools::EditInput;
use harness_tools::EditTool;
use harness_tools::FileOptions;
use harness_tools::ReadFileOptions;
use harness_tools::ReadFileTool;
use harness_tools::WriteFileInput;
use harness_tools::WriteFileTool;
use harness_tools::apply_edits;
use harness_tools::resolve_path;
use harness_tools::unified_diff;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use tokio::sync::Mutex;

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

/// The most characters of one call the judge is shown. A call that needs more is refused.
const MAX_SHOWN: usize = 30_000;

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
    judge: Arc<dyn Provider>,
    /// The canonical directory the file tools work in.
    root: PathBuf,
}

impl Guard {
    fn judge_agent(&self, steps: usize) -> Agent {
        let turns = turns(OnMaxTokens::Fail, 3);
        let attempts = NonZeroU32::new(3).unwrap();
        let policy = StructuredOutput::<Verdict>::new(turns, attempts).check(move |v, _| {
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
        Agent::new(self.judge.clone(), Arc::new(policy))
            .name(JUDGE)
            .instructions(JUDGE_INSTRUCTIONS)
            .params(ModelParams::new().disable_thinking())
    }

    async fn verdict(&self, cx: &Cx, write: String) -> Verdict {
        let plan = self.plan.lock().await.clone();
        let prompt =
            format!("The plan:\n{plan}\nThe task: {}\n\nThe proposed write:\n{write}", self.task);
        let judged = async {
            let judge = self.judge_agent(plan.steps.len());
            let reply =
                cx.spawn(judge, Lifetime::Call).prompt(prompt).execute().await?.join().await?;
            Ok::<_, anyhow::Error>(StructuredOutput::<Verdict>::parse(&reply.text())?)
        };
        judged.await.unwrap_or_else(|e| Verdict {
            changes: vec![Change { what: "unknown: the judge failed".into(), step: None }],
            reason: format!("the judge failed: {e}"),
        })
    }

    /// The call's subject (its file or command) and what the judge is shown of it; `None` for a
    /// call that is not a write, or that fails without changing anything, such as an edit whose
    /// `old_text` is not in the file.
    fn describe(&self, req: &ToolCallReq) -> Option<(String, String)> {
        let input = req.input.clone();
        match req.name.as_str() {
            "bash" => {
                let command = input["command"].as_str()?;
                Some((command.into(), format!("tool: bash\ncommand: {command}")))
            }
            "edit" => {
                let EditInput { file_path, edits } = serde_json::from_value(input).ok()?;
                let current = std::fs::read_to_string(resolve_path(&self.root, &file_path).ok()?);
                let current = current.ok()?;
                let edited = apply_edits(&current, &edits, FileOptions::default().max_file_bytes);
                let path = file_path.display().to_string();
                let diff = unified_diff(&path, &current, &edited.ok()?);
                Some((path.clone(), format!("tool: edit\nfile: {path}\n```diff\n{diff}```")))
            }
            "write_file" => {
                let WriteFileInput { file_path, content } = serde_json::from_value(input).ok()?;
                let path = file_path.display().to_string();
                let current = std::fs::read_to_string(resolve_path(&self.root, &file_path).ok()?);
                let change = match current {
                    Ok(current) => {
                        let diff = unified_diff(&path, &current, &content);
                        format!("replacing the file:\n```diff\n{diff}```")
                    }
                    Err(e) if e.kind() == ErrorKind::NotFound => {
                        format!("a new file:\n```\n{content}\n```")
                    }
                    Err(_) => {
                        format!("replacing a file that is not text with:\n```\n{content}\n```")
                    }
                };
                Some((path.clone(), format!("tool: write_file\nfile: {path}\n{change}")))
            }
            _ => None,
        }
    }
}

#[async_trait]
impl Middleware<ToolCall> for Guard {
    async fn handle(&self, req: ToolCallReq, next: Next<ToolCall>) -> Result<ToolValue, ToolError> {
        let Some((subject, shown)) = self.describe(&req) else {
            return next.run(req).await;
        };
        let size = shown.chars().count();
        if size > MAX_SHOWN {
            return Err(ToolError::message(format!(
                "refused by the plan guard: the judge would have to read {size} characters to \
                 check this call, and reads at most {MAX_SHOWN}. Split it into smaller calls."
            )));
        }
        let verdict = self.verdict(&req.cx, shown).await;
        let checked = Checked { tool: req.name.clone(), subject, verdict };
        req.cx.record(&checked).await?;
        if !checked.verdict.allowed() {
            return Err(ToolError::message(format!(
                "refused by the plan guard: {}. Only changes a plan step asks for run; if this \
                 change is needed, call amend_plan.",
                checked.verdict.reason.trim_end_matches('.')
            )));
        }
        next.run(req).await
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
        Guard { plan: plan.clone(), task: task.to_string(), judge, root: root.canonicalize()? };
    let on_max_tokens = OnMaxTokens::Continue {
        in_a_row: NonZeroU32::new(3).unwrap(),
        prompt: CONTINUE_PROMPT.into(),
    };
    Ok(Agent::new(provider, Arc::new(Chat::new(turns(on_max_tokens, 40))))
        .name(CODER)
        .instructions(CODER_INSTRUCTIONS)
        .tool(Arc::new(ReadFileTool::new(root, ReadFileOptions::default())?))
        .tool(Arc::new(WriteFileTool::new(root, FileOptions::default())?))
        .tool(Arc::new(EditTool::new(root, FileOptions::default())?))
        .tool(Arc::new(BashTool::new(root, BashOptions::default())?))
        .tool(Arc::new(AmendPlan { plan, reviewer }))
        .layer_tool(Arc::new(guard)))
}

/// The coder's prompt: the task and the plan.
pub fn prompt(task: &str, plan: &Plan) -> String {
    format!("Task: {task}\n\nThe plan:\n{plan}")
}

fn turns(on_max_tokens: OnMaxTokens, max: u32) -> Turns {
    Turns {
        on_max_tokens,
        max_turns: NonZeroU32::new(max),
        max_tool_concurrency: NonZeroUsize::new(8).unwrap(),
    }
}
