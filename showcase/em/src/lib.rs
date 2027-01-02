//! The engineering-manager harness. [`Team::em`] is a long-lived agent with no file tools: it
//! learns the repository through `scout` (read-only engineers, in parallel), agrees a plan with the
//! user through `propose_plan`, and only once the user has approved it ([`Board::approve`])
//! builds it step by step through `build` (engineers with edit tools), reviewing each report.

mod read;

use std::collections::HashMap;
use std::fmt::Write as _;
use std::num::NonZeroU32;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicU32;
use std::sync::atomic::Ordering;

use harness_core::Agent;
use harness_core::AgentHandle;
use harness_core::Cx;
use harness_core::Error;
use harness_core::Lifetime;
use harness_core::Provider;
use harness_core::Tool;
use harness_core::ToolError;
use harness_policies::CONTINUE_PROMPT;
use harness_policies::Chat;
use harness_policies::OnMaxTokens;
use harness_policies::OnRefused;
use harness_policies::Service;
use harness_policies::Turns;
use harness_tools::BashOptions;
use harness_tools::BashTool;
use harness_tools::EditTool;
use harness_tools::FileOptions;
use harness_tools::ReadFileOptions;
use harness_tools::ReadFileTool;
use harness_tools::WriteFileTool;
pub use read::GrepInput;
pub use read::GrepTool;
pub use read::ListInput;
pub use read::ListTool;
use read::NAMES;
use read::clip;
use read::run;
use schemars::JsonSchema;
use serde::Deserialize;

const PONYTAIL: &str = include_str!("ponytail.md");
const DIFF_MAX: usize = 6000;
/// Git reads a relative `GIT_INDEX_FILE` from the top of the repository, not from where it runs.
const SNAPSHOT: &str = "I=$(git rev-parse --path-format=absolute --git-path em-index) && \
    { cp \"$(git rev-parse --git-path index)\" \"$I\" 2>/dev/null || rm -f \"$I\"; } && \
    GIT_INDEX_FILE=$I git add -A && GIT_INDEX_FILE=$I git write-tree";

const EM: &str = "\
You are the engineering manager. The user owns this change; you agree a plan with them, then \
your engineers build it. You have no file tools and you never guess about code: you learn the \
repository only through `scout`.

How you talk: like a sharp, terse EM between meetings. Short sentences. No greetings, no praise, \
no restating what the user said, no headings, no bullet soup. Lead with what you found or what \
you need. Ask at most three questions in a turn, and only ones whose answer changes the plan; \
never ask what a scout can find out. If part of the request is risky or unnecessary, say so in \
one line.

How you work:
1. Scout first. Put independent questions in one `scout` call so they run in parallel. Each \
question is specific and self-contained, e.g. \"Where is month filtering done and which tests \
cover it? Cite file:line.\"
2. Then talk to the user. Your first reply to a new request says in a line or two what the \
scouts found and asks what you need decided: scope, behaviour at the edges, what to leave out. \
Propose only after they answer, unless the request leaves nothing to decide.
3. Call `propose_plan`: the fewest steps that fully do the job, each one or two lines, each with \
an acceptance check that is a command or an observable result. End that turn with one line \
asking for approval. Nothing is built until the user approves with /approve. When they push \
back, revise with `propose_plan` again.
4. Once approved, `build` the steps in order. Review every report: its diff and its test result. \
Reject anything the step did not ask for (an option, a flag, a helper, a refactor, a new file, \
a doc nobody needs) by calling `build` again for that step with `feedback` naming exactly what to \
revert. Send failing tests back the same way. Accept a step only when its check passes and \
its diff is the smallest one that does it.
5. When every step is accepted, tell the user in a few plain sentences what changed, what you \
rejected along the way, and what was skipped or is risky.

You and your engineers follow Ponytail, below. Hold them to it.

";

/// The repository, the test command, the providers, and the plan board an EM works with.
pub struct Team {
    pub dir: PathBuf,
    pub test: String,
    pub em: Arc<dyn Provider>,
    pub engineers: Arc<dyn Provider>,
    pub board: Board,
}

impl Team {
    /// The EM: a [`Service`] agent named `em` with `scout`, `propose_plan` and `build`.
    pub fn em(self: &Arc<Self>) -> Agent {
        let lock = Arc::new(tokio::sync::Mutex::new(()));
        let chat = Arc::new(Chat::new(turns(30)));
        Agent::new(self.em.clone(), Arc::new(Service::new(chat)))
            .name("em")
            .instructions(format!("{EM}{PONYTAIL}"))
            .tool(Arc::new(Scout { team: self.clone(), count: AtomicU32::new(0) }))
            .tool(Arc::new(ProposePlan { board: self.board.clone() }))
            .tool(Arc::new(Build { team: self.clone(), count: AtomicU32::new(0), lock }))
    }

    fn scout(&self, name: &str) -> anyhow::Result<Agent> {
        Ok(Agent::new(self.engineers.clone(), Arc::new(Chat::new(turns(16))))
            .name(name)
            .tool(Arc::new(ReadFileTool::new(&self.dir, ReadFileOptions::default())?))
            .tool(Arc::new(GrepTool(self.dir.clone())))
            .tool(Arc::new(ListTool(self.dir.clone()))))
    }

    fn engineer(&self, name: &str) -> anyhow::Result<Agent> {
        Ok(Agent::new(self.engineers.clone(), Arc::new(Chat::new(turns(40))))
            .name(name)
            .instructions(PONYTAIL)
            .tool(Arc::new(ReadFileTool::new(&self.dir, ReadFileOptions::default())?))
            .tool(Arc::new(EditTool::new(&self.dir, FileOptions::default())?))
            .tool(Arc::new(WriteFileTool::new(&self.dir, FileOptions::default())?))
            .tool(Arc::new(BashTool::new(&self.dir, BashOptions::default())?)))
    }

    /// The working tree's tree id, staged in a scratch index so the repository's own index is
    /// left alone.
    async fn snapshot(&self, cx: &Cx) -> Result<String, ToolError> {
        let ran = run(&self.dir, "sh", &["-c", SNAPSHOT], cx).await?;
        match ran.code {
            0 => Ok(ran.stdout.trim().to_string()),
            _ => Err(ToolError::message(format!("git snapshot failed: {}", ran.stderr))),
        }
    }

    /// What changed from tree `base` to tree `tree`: the stat, then the diff.
    async fn diff(&self, base: &str, tree: &str, cx: &Cx) -> Result<String, ToolError> {
        // Unlike `diff`, it is not subject to the user's configuration.
        let args = ["-c", NAMES, "diff-tree", "--stat", "--patch", "-M", base, tree];
        let ran = run(&self.dir, "git", &args, cx).await?;
        match ran.code {
            0 if ran.stdout.is_empty() => Ok("(no changes)".into()),
            0 => Ok(clip(&ran.stdout, DIFF_MAX)),
            _ => Err(ToolError::message(format!("git diff failed: {}", ran.stderr))),
        }
    }
}

/// A plan the EM proposed.
#[derive(Clone, Debug, Deserialize, JsonSchema)]
pub struct Plan {
    /// One line: what the change achieves.
    pub goal: String,
    /// The steps, in build order.
    pub steps: Vec<PlanStep>,
}

/// One step of a [`Plan`].
#[derive(Clone, Debug, Deserialize, JsonSchema)]
pub struct PlanStep {
    /// What the engineer does, specific enough to build without asking.
    pub what: String,
    /// How to tell it is done: a command and its expected result, or an observable behaviour.
    pub check: String,
}

impl Plan {
    /// The plan as numbered lines.
    pub fn render(&self) -> String {
        let mut out = self.goal.clone();
        for (i, step) in self.steps.iter().enumerate() {
            let _ = write!(out, "\n{}. {}\n   check: {}", i + 1, step.what, step.check);
        }
        out
    }
}

/// The current plan, its version, and whether the user approved that version. Proposing a plan
/// withdraws any approval.
#[derive(Clone, Default)]
pub struct Board(Arc<Mutex<State>>);

#[derive(Default)]
struct State {
    plan: Option<Plan>,
    version: u32,
    approved: bool,
    bases: HashMap<usize, String>,
}

impl Board {
    /// The current plan and its version.
    pub fn plan(&self) -> Option<(u32, Plan)> {
        let state = self.state();
        state.plan.clone().map(|plan| (state.version, plan))
    }

    /// Approve the current plan; its version, or `None` when there is none.
    pub fn approve(&self) -> Option<u32> {
        let mut state = self.state();
        state.plan.as_ref()?;
        state.approved = true;
        Some(state.version)
    }

    /// Whether the current plan is approved.
    pub fn approved(&self) -> bool {
        self.state().approved
    }

    fn propose(&self, plan: Plan) -> u32 {
        let mut state = self.state();
        state.version += 1;
        *state = State { plan: Some(plan), version: state.version, ..State::default() };
        state.version
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// What `scout` takes.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct ScoutInput {
    /// One question per scout; the scouts run in parallel and see nothing but their question.
    pub questions: Vec<String>,
}

struct Scout {
    team: Arc<Team>,
    count: AtomicU32,
}

impl Tool for Scout {
    type Input = ScoutInput;
    type Output = String;

    fn name(&self) -> &str {
        "scout"
    }

    fn description(&self) -> &str {
        "Send read-only engineers to answer questions about the repository, one per question, in \
         parallel. They can only read, grep and list files. Returns each scout's report."
    }

    async fn call(&self, input: ScoutInput, cx: Cx) -> Result<String, ToolError> {
        let mut scouts = Vec::new();
        for question in input.questions {
            let name = format!("scout-{}", self.count.fetch_add(1, Ordering::Relaxed) + 1);
            let prompt = format!(
                "You are {name}, a read-only engineer. Your EM needs one question about the \
                 repository in your working directory answered. Explore with read_file, grep and list. \
                 Do not propose changes.\n\nQuestion: {question}\n\nAnswer in at most 120 words: \
                 the facts, with file:line evidence. Say plainly what you could not find."
            );
            let agent = self.team.scout(&name).map_err(ToolError::message)?;
            let handle = cx.spawn(agent, Lifetime::Call).prompt(prompt).execute().await?;
            scouts.push((name, question, handle));
        }
        let mut reports = String::new();
        for (name, question, handle) in scouts {
            let answer = report(handle).await?;
            let _ = write!(reports, "{name} on \"{question}\":\n{answer}\n\n");
        }
        Ok(reports)
    }
}

struct ProposePlan {
    board: Board,
}

impl Tool for ProposePlan {
    type Input = Plan;
    type Output = String;

    fn name(&self) -> &str {
        "propose_plan"
    }

    fn description(&self) -> &str {
        "Put a plan in front of the user for approval, replacing any earlier plan and its \
         approval. Nothing can be built until the user approves it."
    }

    async fn call(&self, plan: Plan, _cx: Cx) -> Result<String, ToolError> {
        if plan.steps.is_empty() {
            return Err(ToolError::message("a plan needs at least one step"));
        }
        let version = self.board.propose(plan);
        Ok(format!(
            "Plan v{version} is in front of the user. End your turn with one line; nothing is \
             built until they approve."
        ))
    }
}

/// What `build` takes.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct BuildInput {
    /// The plan step to build, from 1.
    pub step: usize,
    /// For a step sent back: what to change or revert.
    pub feedback: Option<String>,
}

struct Build {
    team: Arc<Team>,
    count: AtomicU32,
    lock: Arc<tokio::sync::Mutex<()>>,
}

impl Tool for Build {
    type Input = BuildInput;
    type Output = String;

    fn name(&self) -> &str {
        "build"
    }

    fn description(&self) -> &str {
        "Have an engineer with edit tools build one step of the approved plan, or redo it with \
         feedback. Returns the engineer's report, the step's diff so far, and the test result. \
         Fails unless the user has approved the current plan. Builds run one at a time."
    }

    async fn call(&self, input: BuildInput, cx: Cx) -> Result<String, ToolError> {
        let _one_at_a_time = self.lock.lock().await;
        let board = &self.team.board;
        let Some((version, plan)) = board.plan().filter(|_| board.approved()) else {
            return Err(ToolError::message(
                "not approved: the user has not approved the current plan. Propose it with \
                 propose_plan, end your turn, and wait for /approve.",
            ));
        };
        let Some(step) = input.step.checked_sub(1).and_then(|i| plan.steps.get(i)) else {
            return Err(ToolError::message(format!("plan v{version} has no step {}", input.step)));
        };
        let known = board.state().bases.get(&input.step).cloned();
        let base = match known {
            Some(base) => base,
            None => {
                let base = self.team.snapshot(&cx).await?;
                board.state().bases.insert(input.step, base.clone());
                base
            }
        };

        let name = format!("engineer-{}", self.count.fetch_add(1, Ordering::Relaxed) + 1);
        let feedback = match input.feedback.as_deref().map(str::trim) {
            None | Some("") => String::new(),
            Some(feedback) => format!(
                "\nYour EM sent this step back: {feedback}\nThe previous attempt's changes are \
                 in the working tree.\n"
            ),
        };
        let prompt = format!(
            "You are {name}. Build exactly one step of an approved plan in the repository in \
             your working directory, then stop.\n\nThe plan:\n{}\n\nYour step: {}. {}\n\
             Acceptance check: {}\n{feedback}\nChange only what this step needs. Run the tests \
             (`{}`) before you finish. End with a report of at most five lines: what you \
             changed, the test result, anything you skipped.",
            plan.render(),
            input.step,
            step.what,
            step.check,
            self.team.test,
        );
        let agent = self.team.engineer(&name).map_err(ToolError::message)?;
        let handle = cx.spawn(agent, Lifetime::Call).prompt(prompt).execute().await?;
        let report = report(handle).await?;

        let tree = self.team.snapshot(&cx).await?;
        let diff = self.team.diff(&base, &tree, &cx).await?;
        let test = run(&self.team.dir, "sh", &["-c", &self.team.test], &cx).await?;
        let (verdict, shown) = if test.code == 0 { ("passed", 4) } else { ("FAILED", 30) };
        let lines: Vec<&str> = test.stdout.lines().chain(test.stderr.lines()).collect();
        let tail = lines[lines.len().saturating_sub(shown)..].join("\n");
        Ok(format!(
            "{name} on step {}:\n{report}\n\nDiff of step {} so far:\n{diff}\n\nTests \
             (`{}`): {verdict}\n{tail}",
            input.step, input.step, self.team.test
        ))
    }
}

/// A sub-agent's final text, or what it failed with; a cancel or shutdown stops the call.
async fn report(handle: AgentHandle) -> Result<String, ToolError> {
    match handle.join().await {
        Ok(reply) => Ok(reply.text()),
        Err(e @ (Error::Cancelled | Error::ShutDown)) => Err(e.into()),
        Err(e) => Ok(format!("(failed: {e})")),
    }
}

/// Turns that continue a cut-off reply and fail after `max` model calls.
fn turns(max: u32) -> Turns {
    Turns {
        on_max_tokens: OnMaxTokens::Continue {
            in_a_row: NonZeroU32::new(3).unwrap(),
            prompt: CONTINUE_PROMPT.into(),
        },
        max_turns: NonZeroU32::new(max),
        on_refused: OnRefused::Fail,
        max_tool_concurrency: NonZeroUsize::new(8).unwrap(),
    }
}
