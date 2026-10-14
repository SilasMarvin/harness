//! A tournament: N engineers race on one task, each in a git worktree of its own. An engineer
//! calls `submit` when it thinks it is done; the referee runs the test suite on a snapshot of its
//! worktree and answers red, with the failures, or green. The first green submission wins: the
//! referee commits it to the engineer's branch and cancels every other engineer at once.

mod board;

use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use anyhow::Context as _;
use async_trait::async_trait;
use harness_core::Agent;
use harness_core::AgentId;
use harness_core::Cx;
use harness_core::Delivery;
use harness_core::Empty;
use harness_core::Endpoint;
use harness_core::Harness;
use harness_core::Message;
use harness_core::Middleware;
use harness_core::ModelParams;
use harness_core::Next;
use harness_core::Provider;
use harness_core::Tool;
use harness_core::ToolCall;
use harness_core::ToolCallReq;
use harness_core::ToolError;
use harness_core::ToolValue;
use harness_core::text_content;
use harness_middleware::Retry;
use harness_middleware::TurnLimit;
use harness_policies::Chat;
use harness_tools::BashTool;
use harness_tools::EditFileTool;
use harness_tools::ReadFileTool;
use harness_tools::WriteFileTool;
use showcase_term as term;
use tokio::sync::mpsc;
use tokio::sync::oneshot;

use crate::board::Board;
pub use crate::board::Row;
pub use crate::board::State;

const TEST_TIMEOUT: Duration = Duration::from_secs(120);
const FAILURES_MAX: usize = 4000;
const MAX_TURNS: u32 = 40;

/// A way of working, given to an engineer in its instructions.
pub struct Style {
    pub name: &'static str,
    pub prompt: &'static str,
}

pub const STYLES: [Style; 4] = [
    Style {
        name: "minimal",
        prompt: "Make the smallest change that does the task. No refactors, no extras.",
    },
    Style {
        name: "test-first",
        prompt: "Write tests for the task first and watch them fail, then make them pass.",
    },
    Style {
        name: "refactor",
        prompt: "Shape the code so the feature fits cleanly: restructure what is in the way.",
    },
    Style {
        name: "speedrun",
        prompt: "Move fast. Read only what you must, make the change and submit early: the \
                 referee's failures tell you what is left.",
    },
];

/// One entrant: its name, style, model and sampling.
pub struct Engineer {
    pub name: String,
    pub style: &'static Style,
    pub provider: Arc<dyn Provider>,
    pub params: ModelParams,
}

/// A file the referee adds to each snapshot before running the tests, at `path` relative to the
/// worktree. Engineers never see it.
pub struct Hidden {
    pub path: PathBuf,
    pub contents: String,
}

/// What to race on and how to judge it.
pub struct Race {
    pub task: String,
    /// A git repository; worktrees start from its `HEAD`.
    pub repo: PathBuf,
    /// An empty directory for the worktrees; its name prefixes their branches.
    pub dir: PathBuf,
    /// The shell command that judges a worktree: green when it exits 0.
    pub test: String,
    pub hidden: Option<Hidden>,
}

pub struct Winner {
    pub name: String,
    /// The branch in `Race::repo` holding the winning commit.
    pub branch: String,
    /// The winning commit's diffstat and diff against the base.
    pub diff: String,
}

pub struct Finish {
    pub winner: Option<Winner>,
    pub rows: Vec<Row>,
}

/// Run the race to its end: a winner, every engineer out, or Ctrl-C. Worktrees are removed
/// afterwards, also on an error, and only the winner's branch is kept.
pub async fn race(race: Race, engineers: Vec<Engineer>) -> anyhow::Result<Finish> {
    let (interrupt_tx, mut interrupted) = oneshot::channel();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            let _ = interrupt_tx.send(());
        }
    });
    let base = git(&race.repo, &["rev-parse", "HEAD"])?;
    let root = race.dir.canonicalize()?;
    let run = root.file_name().context("race dir has no name")?.to_string_lossy().to_string();
    let mut worktrees = Worktrees { repo: race.repo.clone(), trees: Vec::new(), keep: None };
    for e in &engineers {
        let dir = root.join(&e.name);
        let branch = format!("{run}/{}", e.name);
        git(&race.repo, &["worktree", "add", "-q", "-b", &branch, &dir.to_string_lossy(), &base])?;
        worktrees.trees.push((dir, branch));
    }

    let rows = engineers.iter().map(|e| {
        let model = e.params.model.as_deref().unwrap_or(e.provider.default_model());
        Row::new(e.name.clone(), e.style.name, model.to_string(), e.params.temperature)
    });
    let board = Arc::new(Mutex::new(Board::new(rows.collect())));
    let harness = Harness::builder().layer_model(Arc::new(Retry::new().max_attempts(6))).build();
    let printer = term::print(harness.subscribe());
    let watcher = board::watch(harness.subscribe(), board.clone());

    let endpoint = harness.endpoint();
    let n = engineers.len();
    let (done_tx, mut done_rx) = mpsc::unbounded_channel();
    let mut ids = Vec::new();
    for (i, e) in engineers.into_iter().enumerate() {
        let agent = engineer(e, &worktrees.trees[i].0, &race, n, endpoint.id())?;
        let mut handle = harness.spawn(agent).prompt(&race.task).execute().await?;
        ids.push(handle.id());
        let done = done_tx.clone();
        tokio::spawn(async move { done.send((i, handle.join().await)) });
    }
    drop(done_tx);

    let mut referee = Referee {
        endpoint,
        ids,
        dirs: worktrees.trees.iter().map(|(dir, _)| dir.clone()).collect(),
        race: &race,
        board: board.clone(),
        running: vec![true; n],
        winner: None,
    };
    let mut tick = tokio::time::interval(Duration::from_secs(30));
    tick.tick().await;
    while referee.running.contains(&true) {
        tokio::select! {
            Some((i, result)) = done_rx.recv() => referee.finished(i, result).await,
            delivery = referee.endpoint.recv() => referee.submitted(delivery?).await,
            _ = tick.tick() => referee.show(),
            _ = &mut interrupted => {
                term::note("interrupted: stopping every engineer");
                break;
            }
        }
    }
    let won = referee.winner;

    harness.shutdown().await;
    let _ = printer.await;
    let _ = watcher.await;
    if won.is_none() {
        board.lock().unwrap().lines().into_iter().for_each(term::note);
    }
    let rows = board.lock().unwrap().rows.clone();
    worktrees.keep = won;
    let winner = match won {
        Some(i) => {
            let branch = worktrees.trees[i].1.clone();
            let diff = git(&race.repo, &["diff", "--stat", "-p", &base, &branch])?;
            Some(Winner { name: rows[i].name.clone(), branch, diff })
        }
        None => None,
    };
    Ok(Finish { winner, rows })
}

/// The race's worktrees and branches in `repo`, removed when dropped, except the branch of
/// `trees[keep]`.
struct Worktrees {
    repo: PathBuf,
    trees: Vec<(PathBuf, String)>,
    keep: Option<usize>,
}

impl Drop for Worktrees {
    fn drop(&mut self) {
        for (i, (dir, branch)) in self.trees.iter().enumerate() {
            let mut cleanup =
                vec![git(&self.repo, &["worktree", "remove", "--force", &dir.to_string_lossy()])];
            if self.keep != Some(i) {
                cleanup.push(git(&self.repo, &["branch", "-D", branch]));
            }
            for error in cleanup.into_iter().filter_map(Result::err) {
                term::note(format!("cleanup: {error}"));
            }
        }
    }
}

fn engineer(
    e: Engineer,
    dir: &Path,
    race: &Race,
    n: usize,
    referee: AgentId,
) -> anyhow::Result<Agent> {
    let hidden = if race.hidden.is_some() {
        " plus the referee's own hidden acceptance tests for the task"
    } else {
        ""
    };
    let instructions = format!(
        "You are {name}, one of {n} engineers racing to do the same task, each in a git worktree \
         of its own. Yours is {dir}; work only inside it. Your style: {style}\n\n\
         You have read_file, write_file, edit, and bash, which runs in your worktree. The \
         project's tests run with `{test}`.\n\n\
         When the task is done, call `submit`. The referee runs `{test}`{hidden} on a snapshot of \
         your worktree. If it is red you get the failures back: fix them and submit again. The \
         first green submission wins, and every other engineer is stopped on the spot. Nobody \
         will answer questions.",
        name = e.name,
        dir = dir.display(),
        style = e.style.prompt,
        test = race.test,
    );
    Ok(Agent::new(e.provider, Arc::new(Chat))
        .name(e.name)
        .instructions(instructions)
        .params(e.params)
        .tool(Arc::new(ReadFileTool::new(dir)?))
        .tool(Arc::new(WriteFileTool::new(dir)?))
        .tool(Arc::new(EditFileTool::new(dir)?))
        .tool(Arc::new(BashTool::new(dir)?))
        .tool(Arc::new(Submit { referee }))
        .layer_tool(Arc::new(Confine(dir.to_path_buf())))
        .layer_model(Arc::new(TurnLimit::new(MAX_TURNS).warn_within(5, |left| {
            format!("{left} turns left before you are out of the race: submit now.")
        }))))
}

/// The race's judge, answering `submit` requests on its endpoint.
struct Referee<'a> {
    endpoint: Endpoint,
    ids: Vec<AgentId>,
    dirs: Vec<PathBuf>,
    race: &'a Race,
    board: Arc<Mutex<Board>>,
    running: Vec<bool>,
    winner: Option<usize>,
}

struct Verdict {
    green: bool,
    summary: String,
    output: String,
}

impl Referee<'_> {
    async fn submitted(&mut self, delivery: Delivery) {
        let Some(i) = self.ids.iter().position(|id| *id == delivery.from()) else {
            return;
        };
        if self.winner.is_some() {
            let _ = self.endpoint.reply_error(&delivery, "the race is over");
            return;
        }
        let verdict = self.judge(i).await;
        let _ = if verdict.green {
            let text = "GREEN: you won. The other engineers have been stopped. Reply with one \
                        line on what you did, and stop.";
            self.endpoint.reply(&delivery, text_content(text))
        } else {
            let text = format!("RED: {}\n\n{}", verdict.summary, verdict.output);
            self.endpoint.reply_error(&delivery, text)
        };
    }

    async fn finished(&mut self, i: usize, result: harness_core::Result<Arc<Message>>) {
        self.running[i] = false;
        let state = match result {
            Ok(_) if self.winner == Some(i) => State::Won,
            Ok(_) if self.winner.is_none() => {
                term::note(format!("{} stopped without a green submit; judging it", self.name(i)));
                if self.judge(i).await.green { State::Won } else { State::Out("done, red".into()) }
            }
            Ok(_) => State::Out("finished".into()),
            Err(harness_core::Error::Cancelled) => State::Cancelled,
            Err(e) => State::Out(board::cut(&e.to_string(), 60)),
        };
        self.board.lock().unwrap().rows[i].state = state;
    }

    /// Run the tests on a snapshot of engineer `i`'s worktree; the first green one wins.
    async fn judge(&mut self, i: usize) -> Verdict {
        let verdict = run_tests(&self.dirs[i], self.race).await.unwrap_or_else(|e| Verdict {
            green: false,
            summary: "referee error".into(),
            output: e.to_string(),
        });
        {
            let mut board = self.board.lock().unwrap();
            let row = &mut board.rows[i];
            row.submits += 1;
            row.test = if verdict.green { "green".into() } else { verdict.summary.clone() };
        }
        match verdict.green {
            true => term::note(format!("referee: {} is GREEN", self.name(i))),
            false => term::note(format!("referee: {} is red: {}", self.name(i), verdict.summary)),
        }
        if verdict.green && self.winner.is_none() {
            self.win(i);
        }
        verdict
    }

    fn win(&mut self, i: usize) {
        self.winner = Some(i);
        let losers: Vec<usize> =
            (0..self.ids.len()).filter(|&j| j != i && self.running[j]).collect();
        let elapsed = self.board.lock().unwrap().elapsed();
        term::note(format!(
            "{} wins at {elapsed}. Cancelling {} engineer(s):",
            self.name(i),
            losers.len()
        ));
        for j in losers {
            let doing = self.board.lock().unwrap().rows[j].doing();
            let _ = self.endpoint.cancel(self.ids[j]);
            self.board.lock().unwrap().rows[j].state = State::Cancelled;
            term::note(format!("  ✗ {} cancelled mid {doing}", self.name(j)));
        }
        self.board.lock().unwrap().rows[i].state = State::Won;
        let message = format!("{} wins the tournament", self.name(i));
        let commit = git(&self.dirs[i], &["add", "-A"])
            .and_then(|_| git(&self.dirs[i], &["commit", "-q", "--allow-empty", "-m", &message]));
        if let Err(e) = commit {
            term::note(format!("could not commit the winner: {e}"));
        }
        self.show();
    }

    fn show(&self) {
        self.board.lock().unwrap().lines().into_iter().for_each(term::note);
    }

    fn name(&self, i: usize) -> String {
        self.board.lock().unwrap().rows[i].name.clone()
    }
}

/// Copy `dir` but its `.git` to a fresh directory, add the hidden file, and run the test command
/// there.
async fn run_tests(dir: &Path, race: &Race) -> anyhow::Result<Verdict> {
    let snapshot = tempfile::Builder::new().prefix("tournament-judge-").tempdir()?;
    let mut sources = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        if path.file_name() != Some(".git".as_ref()) {
            sources.push(path);
        }
    }
    if !sources.is_empty() {
        let copy = tokio::process::Command::new("cp")
            .arg("-R")
            .args(&sources)
            .arg(snapshot.path())
            .status()
            .await?;
        anyhow::ensure!(copy.success(), "copying {} failed", dir.display());
    }
    if let Some(hidden) = &race.hidden {
        let path = snapshot.path().join(&hidden.path);
        std::fs::create_dir_all(path.parent().context("hidden file has no parent")?)?;
        std::fs::write(path, &hidden.contents)?;
    }
    let run = tokio::process::Command::new("sh")
        .arg("-c")
        .arg(&race.test)
        .current_dir(snapshot.path())
        .kill_on_drop(true)
        .output();
    let out = tokio::time::timeout(TEST_TIMEOUT, run).await.context("the tests timed out")??;
    let output =
        String::from_utf8_lossy(&out.stdout).to_string() + &String::from_utf8_lossy(&out.stderr);
    let last = output.lines().rev().find(|line| !line.trim().is_empty()).unwrap_or_default();
    let summary = match out.status.code() {
        Some(0) => "green".to_string(),
        _ if !last.trim().is_empty() => last.trim().to_string(),
        code => format!("exit {code:?}"),
    };
    let start = output.char_indices().rev().nth(FAILURES_MAX).map_or(0, |(i, _)| i);
    Ok(Verdict { green: out.status.success(), summary, output: output[start..].to_string() })
}

/// Run git in `dir` as the `tournament` identity; its trimmed stdout.
fn git(dir: &Path, args: &[&str]) -> anyhow::Result<String> {
    let identity = ["-c", "user.name=tournament", "-c", "user.email=tournament@localhost"];
    let mut git = std::process::Command::new("git");
    let out = git.arg("-C").arg(dir).args(identity).args(args).output()?;
    anyhow::ensure!(
        out.status.success(),
        "git {}: {}",
        args.join(" "),
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(String::from_utf8_lossy(&out.stdout).trim_end().to_string())
}

/// `submit`: ask the referee to judge this engineer's worktree.
struct Submit {
    referee: AgentId,
}

impl Tool for Submit {
    type Input = Empty;
    type Output = String;

    fn name(&self) -> &str {
        "submit"
    }

    fn description(&self) -> &str {
        "Hand your worktree to the referee, who runs the tests on a snapshot of it. Green wins \
         the race; red returns the failures."
    }

    async fn call(&self, _: Empty, cx: Cx) -> Result<String, ToolError> {
        let request = cx.request(self.referee, text_content("submit"), Duration::MAX).await;
        match request {
            Ok(reply) => Ok(reply.text()),
            Err(harness_core::Error::ErrorReply(failures)) => Err(ToolError::message(failures)),
            Err(e) => Err(e.into()),
        }
    }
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
