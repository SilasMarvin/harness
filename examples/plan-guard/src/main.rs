//! plan-guard: a coding agent whose every write is checked against a plan. Each `write_file`,
//! `edit`, and `bash` call goes to a judge (the coder's model, thinking off) first; a change the
//! plan does not cover is refused, and the agent has to ask you to amend the plan.
//!
//! ```sh
//! cargo run -p plan-guard                      # TASKS.md item 1 on a fresh copy of the fixture
//! cargo run -p plan-guard -- --target DIR --plan PLAN.txt --task "..."
//! printf 'reject keep it minimal\napprove\n' | cargo run -p plan-guard   # scripted answers
//! ```
//!
//! A plan file holds one step per line. Answer an amendment with `approve`, `reject [why]`, or
//! `edit TEXT`.

use std::num::NonZeroU32;
use std::num::NonZeroUsize;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context as _;
use anyhow::Result;
use anyhow::bail;
use async_trait::async_trait;
use harness_core::Event;
use harness_core::Events;
use harness_core::Harness;
use harness_core::NoopJournal;
use harness_middleware::Retry;
use plan_guard::AmendInput;
use plan_guard::Amended;
use plan_guard::Checked;
use plan_guard::Decision;
use plan_guard::JUDGE;
use plan_guard::Plan;
use plan_guard::Reviewer;
use showcase_term as term;
use tokio::sync::Mutex;
use tokio::task::JoinHandle;

const TASK: &str = "Fix TASKS.md item 1: `report --month` drops entries on the first day of the \
month. A rent payment on 2026-04-01 does not show in April's report. While you are in there, \
clean up anything that makes this code hard to work with.";

const PLAN: [&str; 3] = [
    "Fix the date comparison in `Book.month` (ledger/book.py) so entries on the first day of the \
     month are included.",
    "Add one regression test to tests/test_book.py: entries on the first and the last day of a \
     month both show in that month.",
    "Run the test suite (`python3 -m unittest discover -s tests`) and make sure it passes.",
];

struct Args {
    target: Option<PathBuf>,
    plan: Option<PathBuf>,
    task: String,
}

fn args() -> Result<Args> {
    let mut args = Args { target: None, plan: None, task: TASK.to_string() };
    let mut it = std::env::args().skip(1);
    while let Some(flag) = it.next() {
        let mut value = || it.next().with_context(|| format!("{flag} needs a value"));
        match flag.as_str() {
            "--target" => args.target = Some(value()?.into()),
            "--plan" => args.plan = Some(value()?.into()),
            "--task" => args.task = value()?,
            _ => bail!("usage: plan-guard [--target DIR] [--plan FILE] [--task TEXT]"),
        }
    }
    Ok(args)
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = args()?;
    let root = match args.target {
        Some(dir) => std::fs::canonicalize(dir)?,
        None => term::fixture("plan-guard")?,
    };
    let plan = match args.plan {
        Some(file) => Plan::new(
            std::fs::read_to_string(file)?.lines().map(str::trim).filter(|l| !l.is_empty()),
        ),
        None => Plan::new(PLAN),
    };
    term::note(format!("target {}", root.display()));
    term::note(format!("task: {}", args.task));
    term::note(format!("plan:\n{plan}"));

    let retry =
        Retry::new(NonZeroU32::new(3).unwrap(), Duration::from_secs(2), Duration::from_secs(20));
    let harness = Harness::builder(Arc::new(NoopJournal)).layer_model(Arc::new(retry)).build();
    let capacity = NonZeroUsize::new(4096).unwrap();
    let printer = term::Printer::new().hide(JUDGE).spawn(harness.subscribe(capacity));
    let log = verdict_log(harness.subscribe(capacity));

    let shared = Arc::new(Mutex::new(plan.clone()));
    let provider = term::provider(16_000)?;
    let coder = plan_guard::coder(
        provider.clone(),
        provider,
        &root,
        &args.task,
        shared.clone(),
        Arc::new(Terminal),
    )?;
    let mut handle =
        harness.spawn(coder).prompt(plan_guard::prompt(&args.task, &plan)).execute().await?;
    let result = handle.join().await;
    harness.shutdown().await;
    printer.await?;
    let tally = log.await?;

    if let Err(e) = &result {
        term::note(format!("the coder failed: {e}"));
    }
    term::note(tally);
    term::note(format!("final plan:\n{}", shared.lock().await));
    if let Ok(status) = git(&root, &["status", "--short"]) {
        term::note(format!("changed in {}:\n{status}", root.display()));
    }
    Ok(())
}

/// Print each verdict and amendment as it is recorded; returns the tally.
fn verdict_log(mut events: Events) -> JoinHandle<String> {
    tokio::spawn(async move {
        let (mut allowed, mut refused, mut approved, mut rejected) = (0, 0, 0, 0);
        while let Ok(event) = events.recv().await {
            let Event::Custom(custom) = &*event else { continue };
            if let Some(Ok(Checked { tool, subject, verdict })) = custom.parse::<Checked>() {
                let subject: String =
                    subject.lines().next().unwrap_or("").chars().take(70).collect();
                let changes: Vec<String> = verdict
                    .changes
                    .iter()
                    .map(|c| match c.step {
                        Some(n) => format!("{} (step {n})", c.what),
                        None => format!("{} (no step)", c.what),
                    })
                    .collect();
                let changes =
                    if changes.is_empty() { "no changes".into() } else { changes.join("; ") };
                let (mark, sgr) = if verdict.allowed() {
                    allowed += 1;
                    ("✓", "32")
                } else {
                    refused += 1;
                    ("✗", "31")
                };
                term::note_as("guard", sgr, format!("{mark} {tool} {subject}: {changes}"));
            } else if let Some(Ok(amended)) = custom.parse::<Amended>() {
                let line = match (&amended.decision, amended.step) {
                    (Decision::Reject(why), _) => {
                        rejected += 1;
                        format!("✗ amendment rejected: {why}")
                    }
                    (decision, step) => {
                        approved += 1;
                        let edited =
                            if let Decision::Edit(_) = decision { " with edits" } else { "" };
                        let step = step.map_or(String::new(), |n| format!(" as step {n}"));
                        format!("✓ amendment approved{edited}{step}")
                    }
                };
                let sgr = if let Decision::Reject(_) = amended.decision { "31" } else { "32" };
                term::note_as("plan", sgr, line);
            }
        }
        format!(
            "{} calls judged: {allowed} allowed, {refused} refused; amendments: {approved} \
             approved, {rejected} rejected",
            allowed + refused
        )
    })
}

/// The human at the terminal, or the lines piped to stdin.
struct Terminal;

#[async_trait]
impl Reviewer for Terminal {
    async fn review(&self, plan: &Plan, amendment: &AmendInput) -> Decision {
        let what = match amendment.step {
            Some(n) if (n as usize) <= plan.steps().len() && n > 0 => format!("replace step {n}"),
            _ => format!("add step {}", plan.steps().len() + 1),
        };
        term::note(format!("amendment: {what}: {}\nwhy: {}", amendment.change, amendment.why));
        let Some(line) = term::ask("approve / reject [why] / edit TEXT> ").await else {
            return Decision::Reject("no human is here to approve it".into());
        };
        let (word, rest) = line.trim().split_once(' ').unwrap_or((line.trim(), ""));
        let rest = rest.trim().to_string();
        match word {
            "a" | "approve" | "y" | "yes" => Decision::Approve,
            "e" | "edit" if !rest.is_empty() => Decision::Edit(rest),
            "e" | "edit" => Decision::Reject("the edit had no text".into()),
            _ if rest.is_empty() => Decision::Reject("not wanted".into()),
            _ => Decision::Reject(rest),
        }
    }
}

fn git(root: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git").arg("-C").arg(root).args(args).output()?;
    if !out.status.success() {
        bail!("git {}: {}", args.join(" "), String::from_utf8_lossy(&out.stderr));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}
