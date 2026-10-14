//! Best of four: every request is done four times, by four engineers in four git worktrees of
//! the target, in parallel. When all four are done the harness runs the tests in each worktree,
//! and a lead reads every variant's diff, test result and summary and ranks the best two. The
//! variant the user picks lands on the target; the worktrees are removed whatever happens.

use std::collections::HashMap;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use anyhow::Context as _;
use async_trait::async_trait;
use harness_core::Agent;
use harness_core::AgentId;
use harness_core::Event;
use harness_core::Harness;
use harness_core::Middleware;
use harness_core::ModelParams;
use harness_core::Next;
use harness_core::Provider;
use harness_core::ToolCall;
use harness_core::ToolCallReq;
use harness_core::ToolError;
use harness_core::ToolValue;
use harness_middleware::Retry;
use harness_middleware::TurnLimit;
use harness_policies::Chat;
use harness_policies::StructuredOutput;
use harness_tools::BashTool;
use harness_tools::EditFileTool;
use harness_tools::ReadFileTool;
use harness_tools::WriteFileTool;
use schemars::JsonSchema;
use serde::Deserialize;
use showcase_term as term;

const TEST_TIMEOUT: Duration = Duration::from_secs(120);
const TEST_TAIL: usize = 1500;
const DIFF_MAX: usize = 15000;
const MAX_TURNS: u32 = 30;

/// A way of working, given to an engineer in its instructions.
pub struct Style {
    pub name: &'static str,
    pub prompt: &'static str,
}

pub const STYLES: [Style; 4] = [
    Style {
        name: "minimal",
        prompt: "Make the smallest change that does the request. No refactors, no extras.",
    },
    Style {
        name: "test-first",
        prompt: "Write tests for the request first and watch them fail, then make them pass.",
    },
    Style {
        name: "refactor",
        prompt: "Shape the code so the change fits cleanly: restructure what is in the way.",
    },
    Style {
        name: "polish",
        prompt: "Think like the user: clear error messages, help text, and the edge cases they \
                 will hit.",
    },
];

/// One of the four: its name, style, model and sampling.
pub struct Engineer {
    pub name: String,
    pub style: &'static Style,
    pub provider: Arc<dyn Provider>,
    pub params: ModelParams,
}

/// The target, the engineers, and the lead who ranks their work.
pub struct Bench {
    /// A git repository; every round starts from its `HEAD`.
    pub repo: PathBuf,
    /// The shell command that tests a worktree: passing when it exits 0.
    pub test: String,
    pub engineers: Vec<Engineer>,
    pub lead: Arc<dyn Provider>,
    pub lead_params: ModelParams,
}

/// One engineer's take on the request, committed on its own branch.
pub struct Variant {
    pub name: String,
    pub style: &'static str,
    pub model: String,
    /// The engineer's final reply, or why it stopped.
    pub summary: String,
    pub passed: bool,
    /// The end of the test command's output.
    pub tests: String,
    /// `git diff --shortstat` against the round's base; empty for no change.
    pub stat: String,
    pub diff: String,
    pub usage: Usage,
    pub dir: PathBuf,
    branch: String,
}

/// An agent's model calls, tokens in and out, and when it finished from the start of the round.
#[derive(Clone, Copy, Debug, Default)]
pub struct Usage {
    pub turns: u32,
    pub tokens: u64,
    pub time: Duration,
}

/// The lead's pick of the best two variants.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct Ranking {
    /// The best two variants, best first.
    pub top: Vec<Choice>,
    /// What the user gains and gives up by picking the first over the second, in two sentences
    /// at most.
    pub tradeoff: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct Choice {
    /// The variant's number.
    pub variant: usize,
    /// What the variant does, in one sentence the user can check against its diff.
    pub what: String,
    /// Why it ranks here, in one sentence.
    pub why: String,
}

/// A finished round. Its worktrees and branches are removed when it is dropped.
pub struct Round {
    pub variants: Vec<Variant>,
    /// `None` when no variant changed anything.
    pub ranking: Option<Ranking>,
    pub lead: Usage,
    pub elapsed: Duration,
    repo: PathBuf,
    _worktrees: Worktrees,
    _dir: tempfile::TempDir,
}

impl Bench {
    /// Do `request` four ways and rank the results.
    pub async fn round(&self, request: &str) -> anyhow::Result<Round> {
        let start = Instant::now();
        let base = git(&self.repo, &["rev-parse", "HEAD"])?.trim().to_string();
        let dir = tempfile::Builder::new().prefix("best-of-four-").tempdir()?;
        let root = dir.path().canonicalize()?;
        let run = root.file_name().context("no temp dir name")?.to_string_lossy().to_string();
        let mut worktrees = Worktrees { repo: self.repo.clone(), trees: Vec::new() };
        for e in &self.engineers {
            let (tree, branch) = (root.join(&e.name), format!("{run}/{}", e.name));
            git(
                &self.repo,
                &["worktree", "add", "-q", "-b", &branch, &tree.to_string_lossy(), &base],
            )?;
            worktrees.trees.push((tree, branch));
        }

        let harness =
            Harness::builder().layer_model(Arc::new(Retry::new().max_attempts(6))).build();
        let printer = term::Printer::new().hide("lead").spawn(harness.subscribe());
        let usage = Arc::new(Mutex::new(HashMap::<AgentId, Usage>::new()));
        let tally = tokio::spawn({
            let (mut events, usage) = (harness.subscribe(), usage.clone());
            async move {
                while let Ok(event) = events.recv().await {
                    let mut usage = usage.lock().unwrap();
                    match &*event {
                        Event::ModelCallCompleted(e) => {
                            let entry = usage.entry(e.agent).or_default();
                            entry.turns += 1;
                            entry.tokens += e.usage.total_input() + e.usage.output_tokens;
                        }
                        Event::AgentFinished(e) => {
                            usage.entry(e.agent).or_default().time = start.elapsed();
                        }
                        _ => {}
                    }
                }
            }
        });

        let mut handles = Vec::new();
        for (e, (tree, _)) in self.engineers.iter().zip(&worktrees.trees) {
            let agent = engineer(e, tree, &self.test)?;
            handles.push(harness.spawn(agent).prompt(request).execute().await?);
        }
        let ids: Vec<AgentId> = handles.iter().map(|h| h.id()).collect();
        let mut variants = Vec::new();
        for ((e, mut handle), (tree, branch)) in
            self.engineers.iter().zip(handles).zip(&worktrees.trees)
        {
            let summary = match handle.join().await {
                Ok(reply) => reply.text(),
                Err(error) => format!("(stopped: {error})"),
            };
            if !git(tree, &["status", "--porcelain"])?.is_empty() {
                git(tree, &["add", "-A"])?;
                git(tree, &["commit", "-q", "-m", &format!("{}: {request}", e.name)])?;
            }
            let (passed, tests) = run_tests(tree, &self.test).await;
            variants.push(Variant {
                name: e.name.clone(),
                style: e.style.name,
                model: e.params.model.clone().unwrap_or(e.provider.default_model().into()),
                summary,
                passed,
                tests,
                stat: git(tree, &["diff", "--shortstat", &base, "HEAD"])?.trim().to_string(),
                diff: git(tree, &["diff", &base, "HEAD"])?,
                usage: Usage::default(),
                dir: tree.clone(),
                branch: branch.clone(),
            });
        }

        let candidates: Vec<usize> =
            (1..=variants.len()).filter(|&n| !variants[n - 1].stat.is_empty()).collect();
        let mut lead_id = None;
        let ranking = if candidates.is_empty() {
            None
        } else {
            let want = candidates.len().min(2);
            let allowed = candidates.clone();
            let policy = StructuredOutput::<Ranking>::new().check(move |r| {
                let picked: Vec<usize> = r.top.iter().map(|c| c.variant).collect();
                if picked.len() != want {
                    return Err(format!("rank exactly {want} variant(s) in `top`"));
                }
                if picked.iter().any(|n| !allowed.contains(n)) || picked.first() == picked.get(1) {
                    return Err(format!("pick distinct variants from {allowed:?}"));
                }
                Ok(())
            });
            let lead = Agent::new(self.lead.clone(), Arc::new(policy))
                .name("lead")
                .instructions(LEAD)
                .params(self.lead_params.clone());
            let prompt = brief(request, &self.test, &variants);
            let mut handle = harness.spawn(lead).prompt(prompt).execute().await?;
            lead_id = Some(handle.id());
            Some(StructuredOutput::<Ranking>::parse(&*handle.join().await?)?)
        };

        harness.shutdown().await;
        let _ = tally.await;
        let _ = printer.await;
        let usage = usage.lock().unwrap();
        for (variant, id) in variants.iter_mut().zip(ids) {
            variant.usage = usage.get(&id).copied().unwrap_or_default();
        }
        let lead = lead_id.and_then(|id| usage.get(&id)).copied().unwrap_or_default();
        Ok(Round {
            variants,
            ranking,
            lead,
            elapsed: start.elapsed(),
            repo: self.repo.clone(),
            _worktrees: worktrees,
            _dir: dir,
        })
    }
}

impl Round {
    /// The variant the lead ranked `rank`th (1 or 2).
    pub fn ranked(&self, rank: usize) -> Option<&Variant> {
        let choice = self.ranking.as_ref()?.top.get(rank.checked_sub(1)?)?;
        self.variants.get(choice.variant.checked_sub(1)?)
    }

    /// Fast-forward the target to the variant ranked `rank`th.
    pub fn land(&self, rank: usize) -> anyhow::Result<&Variant> {
        let variant = self.ranked(rank).with_context(|| format!("no variant ranked {rank}"))?;
        git(&self.repo, &["merge", "--ff-only", "-q", &variant.branch])?;
        Ok(variant)
    }
}

const LEAD: &str = "You are the lead engineer. Four engineers did the same request \
                    independently, each in a copy of the repository. Read each variant's diff, \
                    test result and summary, and present the user with the best two, best first. \
                    Judge from the diffs, not the summaries: does it do what was asked, is it \
                    correct, do the tests pass, is it no bigger than it needs to be. For each, say \
                    what it does and why it ranks there; then the trade-off between the two.";

/// The lead's prompt: the request and every variant.
fn brief(request: &str, test: &str, variants: &[Variant]) -> String {
    let mut brief = format!("The request:\n{request}\n\nThe tests run with `{test}`.\n");
    for (n, v) in variants.iter().enumerate() {
        let n = n + 1;
        let tests = if v.passed { "pass" } else { "FAIL" };
        brief += &format!("\n## Variant {n} ({}, style {})\n\n", v.name, v.style);
        if v.stat.is_empty() {
            brief += "No change.\n";
            continue;
        }
        let diff = cut_front(&v.diff, DIFF_MAX);
        brief += &format!(
            "Summary:\n{}\n\nTests {tests}:\n```\n{}\n```\n\nDiff ({}):\n```diff\n{diff}\n```\n",
            v.summary.trim(),
            v.tests,
            v.stat,
        );
    }
    brief
}

fn engineer(e: &Engineer, dir: &Path, test: &str) -> anyhow::Result<Agent> {
    let instructions = format!(
        "You are {name}, one of four engineers doing the same request independently, each in a \
         git worktree of its own. Yours is {dir}; work only inside it. Your style: {style}\n\n\
         You have read_file, write_file, edit, and bash, which runs in your worktree. The \
         project's tests run with `{test}`. Leave your changes uncommitted.\n\n\
         When you are done, reply with a short summary of what you changed and why. A lead will \
         compare your work with the others' and show the best two to the user. Nobody will \
         answer questions.",
        name = e.name,
        dir = dir.display(),
        style = e.style.prompt,
    );
    Ok(Agent::new(e.provider.clone(), Arc::new(Chat))
        .name(e.name.clone())
        .instructions(instructions)
        .params(e.params.clone())
        .tool(Arc::new(ReadFileTool::new(dir)?))
        .tool(Arc::new(WriteFileTool::new(dir)?))
        .tool(Arc::new(EditFileTool::new(dir)?))
        .tool(Arc::new(BashTool::new(dir)?))
        .layer_tool(Arc::new(Confine(dir.to_path_buf())))
        .layer_model(Arc::new(TurnLimit::new(MAX_TURNS).warn_within(5, |left| {
            format!("{left} turns left: wrap up and reply with your summary.")
        }))))
}

/// Run `test` in `dir`: whether it passed, and the end of its output.
async fn run_tests(dir: &Path, test: &str) -> (bool, String) {
    let run = tokio::process::Command::new("sh")
        .arg("-c")
        .arg(test)
        .current_dir(dir)
        .kill_on_drop(true)
        .output();
    match tokio::time::timeout(TEST_TIMEOUT, run).await {
        Ok(Ok(out)) => {
            let output = String::from_utf8_lossy(&out.stdout).to_string()
                + &String::from_utf8_lossy(&out.stderr);
            (out.status.success(), cut_front(output.trim(), TEST_TAIL).to_string())
        }
        Ok(Err(error)) => (false, format!("could not run the tests: {error}")),
        Err(_) => (false, "the tests timed out".into()),
    }
}

/// The last `max` characters of `text`.
fn cut_front(text: &str, max: usize) -> &str {
    let start = text.char_indices().rev().nth(max).map_or(0, |(i, _)| i);
    &text[start..]
}

/// A round's worktrees and branches in `repo`, removed when dropped.
struct Worktrees {
    repo: PathBuf,
    trees: Vec<(PathBuf, String)>,
}

impl Drop for Worktrees {
    fn drop(&mut self) {
        for (dir, branch) in &self.trees {
            let removed =
                git(&self.repo, &["worktree", "remove", "--force", &dir.to_string_lossy()])
                    .and_then(|_| git(&self.repo, &["branch", "-D", branch]));
            if let Err(error) = removed {
                term::note(format!("cleanup: {error}"));
            }
        }
    }
}

/// Run git in `dir` as the `best-of-four` identity; its stdout.
fn git(dir: &Path, args: &[&str]) -> anyhow::Result<String> {
    let identity = ["-c", "user.name=best-of-four", "-c", "user.email=best-of-four@localhost"];
    let mut git = std::process::Command::new("git");
    let out = git.arg("-C").arg(dir).args(identity).args(args).output()?;
    anyhow::ensure!(
        out.status.success(),
        "git {}: {}",
        args.join(" "),
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Refuses file tool calls whose `file_path` resolves outside the worktree.
struct Confine(PathBuf);

#[async_trait]
impl Middleware<ToolCall> for Confine {
    async fn handle(&self, req: ToolCallReq, next: Next<ToolCall>) -> Result<ToolValue, ToolError> {
        if let Some(path) = req.input["file_path"].as_str()
            && !inside(&self.0, path)
        {
            let root = self.0.display();
            return Err(ToolError::message(format!("{path} is outside your worktree {root}")));
        }
        next.run(req).await
    }
}

/// Whether `path`, relative to `root` or absolute, names something under `root`, judged from the
/// path's text alone.
fn inside(root: &Path, path: &str) -> bool {
    let mut resolved = PathBuf::new();
    for component in root.join(path).components() {
        match component {
            Component::ParentDir => {
                resolved.pop();
            }
            Component::CurDir => {}
            other => resolved.push(other),
        }
    }
    resolved.starts_with(root)
}
