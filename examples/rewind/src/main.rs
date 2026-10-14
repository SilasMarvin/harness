//! rewind: a coding agent that rewinds its own dead ends. After each attempt the harness runs
//! the check; on a failure it keeps a one-line lesson, resets the files with git, and rewinds the
//! agent's context to the task plus the lessons, so the context stays small while they pile up.
//!
//! ```sh
//! cargo run -p rewind                        # TASKS.md item 4 on a fresh copy of the fixture
//! cargo run -p rewind -- --no-rewind         # baseline: failures are fed back in place
//! cargo run -p rewind -- --target DIR --task "..." --check "make test"
//! ```
//!
//! Other flags: `--attempts N` (default 4), `--turns N` model turns per attempt (default 30),
//! `--thinking` to show the model's thinking.

use std::num::NonZeroU32;
use std::num::NonZeroUsize;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context as _;
use harness_core::Agent;
use harness_core::Event;
use harness_core::Events;
use harness_core::Harness;
use harness_journal_jsonl::JsonlJournal;
use harness_middleware::Retry;
use harness_policies::OnMaxTokens;
use harness_policies::Turns;
use harness_tools::BashOptions;
use harness_tools::BashTool;
use harness_tools::EditFileTool;
use harness_tools::FileOptions;
use harness_tools::ReadFileOptions;
use harness_tools::ReadFileTool;
use harness_tools::WriteFileTool;
use rewind::Lesson;
use rewind::Rewind;
use rewind::Verdict;
use rewind::Workspace;
use showcase_term as term;

const ACCEPTANCE: &str = include_str!("../accept/test_currency.py");
const TOKENS_PER_CELL: u64 = 1000;
const BAR_CELLS: usize = 40;

const INSTRUCTIONS: &str = "You are a software engineer working in a git repository, the \
    working directory of your tools. Read the code before changing it, make focused changes, and \
    run the tests as you go. When the task is done, reply with a short summary and no tool call: \
    the harness then runs its check, the test suite plus acceptance tests you cannot see. Do not \
    commit.";

const TASK: &str = "Implement item 4 of TASKS.md: multiple currencies. Entries may carry a \
currency (`ledger FILE add \"EUR 12.50\" food`); plain amounts stay USD. `ledger FILE rate CODE \
RATE` sets a conversion rate in USD per unit (`rate EUR 1.10`), kept in the same file, and \
`balance` and `report` convert to USD. The CLI is `python3 -m ledger.cli FILE ...`; the tests \
run with `python3 -m unittest discover -s tests`.";

struct Args {
    target: Option<PathBuf>,
    task: Option<String>,
    check: Option<String>,
    attempts: u32,
    turns: NonZeroU32,
    rewind: bool,
    thinking: bool,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = parse_args()?;
    let run = tempfile::Builder::new().prefix("rewind-").tempdir()?.keep();
    let (target, task, check) = setup(&args, &run)?;
    let workspace = Workspace::open(&target, &check).await?;
    term::note(format!("target {}  (base {})", target.display(), &workspace.base()[..7]));
    term::note(format!("check  {check}"));

    let journal_path = run.join("journal.jsonl");
    let journal = Arc::new(JsonlJournal::open(&journal_path).await?);
    let retry =
        Retry::new(NonZeroU32::new(4).unwrap(), Duration::from_secs(1), Duration::from_secs(20));
    let harness = Harness::builder(journal).layer_model(Arc::new(retry)).build();
    let capacity = NonZeroUsize::new(1 << 16).unwrap();
    let printer =
        if args.thinking { term::Printer::new() } else { term::Printer::new().hide_thinking() };
    let printer = printer.spawn(harness.subscribe(capacity));
    let board = tokio::spawn(board(harness.subscribe(capacity), args.rewind));

    let turns = Turns {
        on_max_tokens: OnMaxTokens::Fail,
        max_turns: Some(args.turns),
        max_tool_concurrency: NonZeroUsize::new(8).unwrap(),
    };
    let policy = Rewind { workspace, attempts: args.attempts, turns, rewind: args.rewind };
    let agent = Agent::new(term::provider(16_000)?, Arc::new(policy))
        .name("engineer")
        .instructions(INSTRUCTIONS)
        .tool(Arc::new(ReadFileTool::new(&target, ReadFileOptions::default())?))
        .tool(Arc::new(EditFileTool::new(&target, FileOptions::default())?))
        .tool(Arc::new(WriteFileTool::new(&target, FileOptions::default())?))
        .tool(Arc::new(BashTool::new(&target, without_secrets())?));
    let mut handle = harness.spawn(agent).prompt(task).execute().await?;
    let result = handle.join().await;
    let context = handle.snapshot().history.len();
    harness.shutdown().await;
    printer.await?;
    let board = board.await?;

    let records = std::fs::read_to_string(&journal_path)?.lines().count();
    match &result {
        Ok(_) => term::note("✓ done: the check passes"),
        Err(error) => term::note(format!("✗ {error}")),
    }
    term::note(format!(
        "{} attempt(s), {} lesson(s), {} tokens spent; the model's context ends at {context} \
         messages while the journal keeps all {records} records",
        board.verdicts,
        board.lessons.len(),
        kilo(board.spent),
    ));
    let diff =
        std::process::Command::new("git").args(["diff", "--stat"]).current_dir(&target).output()?;
    term::note(format!("diff:\n{}", String::from_utf8_lossy(&diff.stdout).trim_end()));
    term::note(format!("journal {}", journal_path.display()));
    Ok(result.map(drop)?)
}

/// What the board saw by the end of the run.
#[derive(Default)]
struct Board {
    verdicts: u32,
    messages: usize,
    spent: u64,
    lessons: Vec<String>,
}

/// Print a context gauge after every model turn, each verdict, each rewind and the lessons list.
async fn board(mut events: Events, rewind: bool) -> Board {
    let mut board = Board::default();
    while let Ok(event) = events.recv().await {
        match &*event {
            Event::MessageAppended(_) => board.messages += 1,
            Event::ModelCallCompleted(e) => {
                board.spent += e.usage.total_input() + e.usage.output_tokens;
                if e.turn.is_some() {
                    let context = e.usage.total_input() + e.usage.output_tokens;
                    let cells = ((context / TOKENS_PER_CELL) as usize).clamp(1, BAR_CELLS);
                    term::note(format!(
                        "attempt {} │ context {} {} tok, {} msgs │ spent {} tok",
                        board.verdicts + 1,
                        "█".repeat(cells),
                        kilo(context),
                        board.messages,
                        kilo(board.spent)
                    ));
                }
            }
            Event::ContextCheckpoint(e) => {
                term::note(format!(
                    "⟲ rewind: context {} → {} messages, files reset",
                    board.messages,
                    e.messages.len()
                ));
                board.messages = e.messages.len();
            }
            Event::Custom(custom) => {
                if let Some(Ok(verdict)) = custom.parse::<Verdict>() {
                    board.verdicts = verdict.attempt;
                    if verdict.passed {
                        term::note(format!("✓ attempt {} passed the check", verdict.attempt));
                    } else {
                        term::note(format!(
                            "✗ attempt {} failed:\n{}",
                            verdict.attempt,
                            failures(&verdict.report)
                        ));
                        if !rewind {
                            term::note("(no rewind: the failure goes back into the same context)");
                        }
                    }
                } else if let Some(Ok(lesson)) = custom.parse::<Lesson>() {
                    board.lessons.push(lesson.text);
                    let list: Vec<String> = board
                        .lessons
                        .iter()
                        .enumerate()
                        .map(|(i, l)| format!("  {}. {l}", i + 1))
                        .collect();
                    term::note(format!("lessons:\n{}", list.join("\n")));
                }
            }
            _ => {}
        }
    }
    board
}

/// The lines of a check report that name a failure, or its last line.
fn failures(report: &str) -> String {
    let lines: Vec<&str> = report
        .lines()
        .filter(|l| {
            ["FAIL:", "ERROR:", "FAILED", "AssertionError", "Error:"].iter().any(|k| l.contains(k))
        })
        .take(10)
        .collect();
    let lines = if lines.is_empty() { report.lines().last().into_iter().collect() } else { lines };
    lines.iter().map(|l| format!("    {}", l.trim())).collect::<Vec<_>>().join("\n")
}

fn kilo(tokens: u64) -> String {
    format!("{:.1}k", tokens as f64 / 1000.0)
}

/// The target, the task, and the check. Without `--target`, a fresh git copy of the fixture, with
/// the item 4 task and its acceptance tests in `run` unless `--task` or `--check` is given.
fn setup(args: &Args, run: &Path) -> anyhow::Result<(PathBuf, String, String)> {
    let tests = "python3 -m unittest discover -s tests".to_string();
    let target = match &args.target {
        Some(target) => std::fs::canonicalize(target)?,
        None => term::fixture("rewind")?,
    };
    let task = args.task.clone().unwrap_or_else(|| TASK.to_string());
    let check = match (&args.check, &args.task) {
        (Some(check), _) => check.clone(),
        (None, Some(_)) => tests,
        (None, None) => {
            let accept = run.join("accept");
            std::fs::create_dir_all(&accept)?;
            std::fs::write(accept.join("test_currency.py"), ACCEPTANCE)?;
            let accept = accept.display();
            format!("{tests} && python3 -m unittest discover -s '{accept}' -t '{accept}'")
        }
    };
    Ok((target, task, check))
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

fn parse_args() -> anyhow::Result<Args> {
    let mut args = Args {
        target: None,
        task: None,
        check: None,
        attempts: 4,
        turns: NonZeroU32::new(30).unwrap(),
        rewind: true,
        thinking: false,
    };
    let mut argv = std::env::args().skip(1);
    while let Some(flag) = argv.next() {
        let mut value = || argv.next().with_context(|| format!("{flag} needs a value"));
        match flag.as_str() {
            "--target" => args.target = Some(value()?.into()),
            "--task" => args.task = Some(value()?),
            "--check" => args.check = Some(value()?),
            "--attempts" => args.attempts = value()?.parse()?,
            "--turns" => args.turns = value()?.parse()?,
            "--no-rewind" => args.rewind = false,
            "--thinking" => args.thinking = true,
            _ => anyhow::bail!(
                "usage: rewind [--target DIR] [--task TEXT] [--check CMD] [--attempts N] [--turns N] [--no-rewind] [--thinking]"
            ),
        }
    }
    Ok(args)
}
