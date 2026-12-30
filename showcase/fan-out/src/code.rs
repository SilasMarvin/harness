//! Engineers who each do the request in a git worktree of their own, and a lead that ranks the
//! best two. When an engineer is done, its changes are committed on the worktree's branch, the
//! tests run there, and its reply is its summary, test result and diff.

use std::num::NonZeroU32;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use anyhow::Context as _;
use async_trait::async_trait;
use harness_core::Agent;
use harness_core::Error;
use harness_core::Message;
use harness_core::Policy;
use harness_core::Result;
use harness_core::Session;
use harness_core::ToolError;
use harness_core::ToolValue;
use harness_core::middleware::Middleware;
use harness_core::middleware::Next;
use harness_core::middleware::ToolCall;
use harness_core::middleware::ToolCallReq;
use harness_middleware::TurnLimit;
use harness_middleware::TurnWarning;
use harness_policies::Chat;
use harness_policies::StructuredOutput;
use harness_tools::BashOptions;
use harness_tools::BashTool;
use harness_tools::EditTool;
use harness_tools::FileOptions;
use harness_tools::ReadFileOptions;
use harness_tools::ReadFileTool;
use harness_tools::WriteFileTool;
use schemars::JsonSchema;
use serde::Deserialize;
use showcase_term as term;

use crate::Seat;
use crate::turns;

pub const ROLE: &str = "Do the request completely, then reply with a short summary of what you \
                        changed and why.";

pub const LEAD: &str = "You are the lead engineer. Each request the user makes is done \
                        independently by several engineers, each in a copy of the repository; \
                        their reports (summary, test result, diff) follow the request. Present \
                        the user with the best two, best first. Judge from the diffs, not the \
                        summaries: does it do what was asked, is it correct, do the tests pass, \
                        is it no bigger than it needs to be. For each, say what it does and why \
                        it ranks there; then the trade-off between the two.";

/// Ways of working, given to the engineers in turn.
pub const STYLES: [(&str, &str); 4] = [
    ("minimal", "Make the smallest change that does the request. No refactors, no extras."),
    ("test-first", "Write tests for the request first and watch them fail, then make them pass."),
    ("refactor", "Shape the code so the change fits cleanly: restructure what is in the way."),
    (
        "polish",
        "Think like the user: clear error messages, help text, and the edge cases they will hit.",
    ),
];

const MAX_TURNS: u32 = 30;
const TEST_TIMEOUT: Duration = Duration::from_secs(120);
const TEST_TAIL: usize = 1500;
const DIFF_MAX: usize = 15000;

/// The template for engineer `i`: `eng-{i+1}` on `seats[i]`, in a new worktree of `trees`, with
/// `role` and the next style in its instructions. `test` is the shell command that tests a
/// worktree.
pub fn subagent(
    trees: Arc<Worktrees>,
    test: String,
    role: String,
    seats: Vec<Seat>,
) -> impl Fn(usize) -> Result<Agent> + Send + Sync {
    move |i| {
        let (seat, (style, how)) = (&seats[i % seats.len()], STYLES[i % STYLES.len()]);
        let (dir, base) = trees.add(i).map_err(|e| Error::Failed(format!("{e:#}")))?;
        let instructions = format!(
            "You are eng-{}, one of {} engineers doing the same request independently, each in a \
             git worktree of its own. Yours is {}; work only inside it. You have read_file, \
             write_file, edit, and bash, which runs in your worktree. The project's tests run \
             with `{test}`. Leave your changes uncommitted. A lead will compare your work with \
             the others' and show the best two to the user. Nobody will answer questions.\n\n\
             {role}\n\nYour style: {how}",
            i + 1,
            seats.len(),
            dir.display(),
        );
        let model = seat.provider.model();
        let temperature = seat.params.temperature.map(|t| format!(" t{t:.1}")).unwrap_or_default();
        let tested = Tested {
            dir: dir.clone(),
            base,
            test: test.clone(),
            label: format!("{style:<10} {model}{temperature}"),
        };
        let tool = |e: harness_tools::BuildError| Error::Failed(e.to_string());
        Ok(Agent::new(seat.provider.clone(), Arc::new(tested))
            .name(format!("eng-{}", i + 1))
            .instructions(instructions)
            .params(seat.params.clone())
            .tool(Arc::new(ReadFileTool::new(&dir, ReadFileOptions::default()).map_err(tool)?))
            .tool(Arc::new(WriteFileTool::new(&dir, FileOptions::default()).map_err(tool)?))
            .tool(Arc::new(EditTool::new(&dir, FileOptions::default()).map_err(tool)?))
            .tool(Arc::new(BashTool::new(&dir, without_secrets()).map_err(tool)?))
            .layer_tool(Arc::new(Confine(dir)))
            .layer_model(Arc::new(TurnLimit::new(MAX_TURNS)))
            .layer_context(Arc::new(TurnWarning::new(MAX_TURNS, 5, |left| {
                format!("{left} turns left: wrap up and reply with your summary.")
            }))))
    }
}

/// The lead's fan-in: a [`Ranking`] of up to two variants that changed something.
pub fn lead(trees: Arc<Worktrees>) -> StructuredOutput<Ranking> {
    let attempts = NonZeroU32::new(3).expect("nonzero");
    StructuredOutput::<Ranking>::new(turns(), attempts).check(move |ranking, _| {
        let changed = trees.changed();
        let want = changed.len().min(2);
        let picked: Vec<usize> = ranking.top.iter().map(|c| c.variant).collect();
        if picked.len() != want {
            return Err(format!("rank exactly {want} variant(s) in `top`"));
        }
        if picked.iter().any(|n| !changed.contains(n)) || (want == 2 && picked[0] == picked[1]) {
            return Err(format!("pick distinct variants from those that changed: {changed:?}"));
        }
        Ok(())
    })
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
    /// The variant's number: its reply's number.
    pub variant: usize,
    /// What the variant does, in one sentence the user can check against its diff.
    pub what: String,
    /// Why it ranks here, in one sentence.
    pub why: String,
}

/// Runs [`Chat`] in a worktree, then commits what changed and runs the tests. Its result is the
/// summary, the test result and the diff.
struct Tested {
    dir: PathBuf,
    base: String,
    test: String,
    label: String,
}

#[async_trait]
impl Policy for Tested {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "Tested".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        let summary = match Chat::new(turns()).run(session).await {
            Ok(reply) => reply.text(),
            Err(e @ (Error::Cancelled | Error::ShutDown)) => return Err(e),
            Err(e) => format!("(stopped: {e})"),
        };
        let name = session.cx().agent_name().unwrap_or("eng").to_string();
        let report = self.report(&name, &summary).await;
        Ok(Arc::new(Message::assistant(report.map_err(|e| Error::Failed(format!("{e:#}")))?)))
    }
}

impl Tested {
    async fn report(&self, name: &str, summary: &str) -> anyhow::Result<String> {
        let dir = &self.dir;
        git(dir, &["add", "-A"])?;
        if !git(dir, &["diff-index", "--cached", "--name-only", "HEAD"])?.is_empty() {
            let title = summary.lines().find(|l| !l.trim().is_empty()).unwrap_or_default();
            let title: String = title.trim().chars().take(72).collect();
            git(dir, &["commit", "-q", "-m", &format!("{name}: {title}")])?;
        }
        let stat = shortstat(dir, &self.base)?;
        if stat.is_empty() {
            term::note_as(name, "", format!("{}  no change", self.label));
            return Ok(format!("No change.\n\nSummary:\n{}", summary.trim()));
        }
        let (passed, tests) = run_tests(dir, &self.test).await;
        let result = if passed { "pass" } else { "FAIL" };
        term::note_as(name, "", format!("{}  tests {result}  {stat}", self.label));
        let diff = git(dir, &["diff-tree", "-p", "-M", &self.base, "HEAD"])?;
        Ok(format!(
            "Summary:\n{}\n\nTests {result}:\n```\n{tests}\n```\n\nDiff ({stat}):\n```diff\n{}\n```",
            summary.trim(),
            cut_front(&diff, DIFF_MAX),
        ))
    }
}

/// Bash options whose environment leaves out credentials.
fn without_secrets() -> BashOptions {
    let remove_env = std::env::vars_os()
        .map(|(name, _)| name)
        .filter(|name| {
            let name = name.to_string_lossy().to_uppercase();
            ["KEY", "TOKEN", "SECRET", "PASSWORD"].iter().any(|s| name.contains(s))
        })
        .collect();
    BashOptions { remove_env, ..BashOptions::default() }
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
            (out.status.success(), cut_front(output.trim(), TEST_TAIL))
        }
        Ok(Err(error)) => (false, format!("could not run the tests: {error}")),
        Err(_) => (false, "the tests timed out".into()),
    }
}

/// `text`, or its last `max` characters after a line that says how many came before.
fn cut_front(text: &str, max: usize) -> String {
    match text.chars().count().checked_sub(max) {
        None | Some(0) => text.into(),
        Some(cut) => {
            let kept: String = text.chars().skip(cut).collect();
            format!("[characters left out here: {cut}]\n{kept}")
        }
    }
}

/// The worktrees of the current message's engineers, each on its own branch of `repo`; removed
/// by [`clear`](Self::clear) and when dropped.
pub struct Worktrees {
    repo: PathBuf,
    trees: Mutex<Vec<Tree>>,
}

struct Tree {
    index: usize,
    dir: PathBuf,
    branch: String,
    base: String,
    _tmp: tempfile::TempDir,
}

impl Worktrees {
    /// Worktrees of the git repository `repo`, each starting from its `HEAD`.
    pub fn new(repo: PathBuf) -> Arc<Self> {
        Arc::new(Self { repo, trees: Mutex::new(Vec::new()) })
    }

    /// A new worktree for engineer `index`: its directory and base commit.
    fn add(&self, index: usize) -> anyhow::Result<(PathBuf, String)> {
        let base = git(&self.repo, &["rev-parse", "HEAD"])?.trim().to_string();
        let tmp = tempfile::Builder::new().prefix("fan-out-").tempdir()?;
        let dir = tmp.path().canonicalize()?.join("repo");
        let run = tmp.path().file_name().context("no temp dir name")?.to_string_lossy();
        let branch = format!("{run}/eng-{}", index + 1);
        let path = dir.to_string_lossy();
        git(&self.repo, &["worktree", "add", "-q", "-b", &branch, &path, &base])?;
        let tree = Tree { index, dir: dir.clone(), branch, base: base.clone(), _tmp: tmp };
        self.trees.lock().unwrap().push(tree);
        Ok((dir, base))
    }

    /// The numbers (from 1) of the variants that changed something.
    pub fn changed(&self) -> Vec<usize> {
        let trees = self.trees.lock().unwrap();
        let changed =
            |t: &&Tree| git(&t.dir, &["rev-parse", "HEAD"]).is_ok_and(|h| h.trim() != t.base);
        trees.iter().filter(changed).map(|t| t.index + 1).collect()
    }

    /// How much variant `n` (from 1) changed.
    pub fn stat(&self, n: usize) -> anyhow::Result<String> {
        let trees = self.trees.lock().unwrap();
        let tree = trees.iter().find(|t| t.index + 1 == n).context("no such variant")?;
        shortstat(&tree.dir, &tree.base)
    }

    /// Fast-forward the repository to variant `n` (from 1), committed anew as the repository's
    /// user commits: under their identity as committer, with their hooks and signature. A failure
    /// names the engineer's commit, which outlives its worktree until git collects it.
    pub fn land(&self, n: usize) -> anyhow::Result<()> {
        let trees = self.trees.lock().unwrap();
        let tree = trees.iter().find(|t| t.index + 1 == n).context("no such variant")?;
        let commit = git(&tree.dir, &["rev-parse", "HEAD"])?.trim().to_string();
        let land = || {
            git(&tree.dir, &["reset", "-q", "--soft", &tree.base])?;
            run_git(&tree.dir, &["commit", "-q", "-C", &commit])?;
            run_git(&self.repo, &["merge", "--ff-only", "-q", &tree.branch])
        };
        land().map(drop).or_else(|error| {
            git(&tree.dir, &["reset", "-q", "--soft", &commit])?;
            Err(error.context(format!("commit {commit} did not land")))
        })
    }

    /// The worktrees' directories.
    pub fn dirs(&self) -> Vec<PathBuf> {
        self.trees.lock().unwrap().iter().map(|t| t.dir.clone()).collect()
    }

    /// Remove every worktree and its branch.
    pub fn clear(&self) {
        for tree in self.trees.lock().unwrap_or_else(|p| p.into_inner()).drain(..) {
            let removed =
                git(&self.repo, &["worktree", "remove", "--force", &tree.dir.to_string_lossy()])
                    .and_then(|_| git(&self.repo, &["branch", "-D", &tree.branch]));
            if let Err(error) = removed {
                term::note(format!("cleanup: {error:#}"));
            }
        }
    }
}

impl Drop for Worktrees {
    fn drop(&mut self) {
        self.clear();
    }
}

/// What changed in `dir` from the commit `base` to `HEAD`, as `git diff --shortstat` says it.
fn shortstat(dir: &Path, base: &str) -> anyhow::Result<String> {
    Ok(git(dir, &["diff-tree", "--shortstat", "-M", base, "HEAD"])?.trim().to_string())
}

/// Run git in `dir` as the `fan-out` identity, without the hooks and signatures the repository's
/// user has for their own commits; its stdout.
fn git(dir: &Path, args: &[&str]) -> anyhow::Result<String> {
    let own = [
        "-c",
        "user.name=fan-out",
        "-c",
        "user.email=fan-out@localhost",
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "commit.gpgSign=false",
    ];
    run_git(dir, &[&own, args].concat())
}

/// Run git in `dir` with the user's settings; its stdout.
fn run_git(dir: &Path, args: &[&str]) -> anyhow::Result<String> {
    let out = std::process::Command::new("git").arg("-C").arg(dir).args(args).output()?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cut_text_keeps_as_many_characters_as_it_may_and_says_it_is_cut() {
        assert_eq!(cut_front("añb", 3), "añb");
        assert_eq!(cut_front("añbc", 2), "[characters left out here: 2]\nbc");
    }
}
