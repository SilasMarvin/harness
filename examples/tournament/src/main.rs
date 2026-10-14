//! `tournament`: N engineers race on one task in N git worktrees of the target; the first green
//! submission wins and the referee cancels everyone else mid-work.
//!
//! ```sh
//! cargo run -p tournament                                  # TASKS.md item 3 on a fresh ledger
//! cargo run -p tournament -- --n 3 --target ~/repo --test "cargo test" --apply "<task>"
//! ```
//!
//! Flags: `--n` engineers (4), `--target` git repo (a fresh copy of the showcase ledger),
//! `--test` judging command, `--hidden FILE` an acceptance test the referee adds as
//! `tests/<FILE's name>`, `--apply` fast-forwards the target to the winning branch. The provider
//! comes from the environment, as in `showcase-term`.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context as _;
use harness_core::ModelParams;
use showcase_term as term;
use tournament::Engineer;
use tournament::Hidden;
use tournament::Race;
use tournament::STYLES;

const DEFAULT_TASK: &str = "Implement TASKS.md item 3. Feature: budgets. `ledger FILE budget \
                            CATEGORY AMOUNT` sets a monthly budget for a category, stored in the \
                            same file; `report --month` marks categories over budget with `!`.";
const BUDGET_TEST: &str = include_str!("../referee/test_referee_budget.py");
const PYTHON_TESTS: &str = "python3 -m unittest discover -s tests";

/// Which provider and temperature the i-th engineer gets, cycling: fast model or not.
const ROSTER: [(bool, f32); 4] = [(true, 0.2), (false, 0.5), (false, 0.9), (true, 1.0)];

struct Args {
    n: usize,
    target: Option<PathBuf>,
    test: String,
    hidden: Option<PathBuf>,
    apply: bool,
    task: Option<String>,
}

fn args() -> anyhow::Result<Args> {
    let mut args = Args {
        n: 4,
        target: None,
        test: PYTHON_TESTS.into(),
        hidden: None,
        apply: false,
        task: None,
    };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        let mut value = || it.next().with_context(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--n" => args.n = value()?.parse()?,
            "--target" => args.target = Some(value()?.into()),
            "--test" => args.test = value()?,
            "--hidden" => args.hidden = Some(value()?.into()),
            "--apply" => args.apply = true,
            flag if flag.starts_with("--") => anyhow::bail!("unknown flag {flag}"),
            _ => args.task = Some(arg),
        }
    }
    anyhow::ensure!(args.n > 0, "--n must be at least 1");
    Ok(args)
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = args()?;
    let dir = tempfile::Builder::new().prefix("tournament-").tempdir()?;
    let repo = match &args.target {
        Some(target) => target.canonicalize()?,
        None => term::fixture("tournament")?,
    };
    let hidden = match (&args.hidden, &args.task) {
        (Some(file), _) => Some(Hidden {
            path: PathBuf::from("tests").join(file.file_name().context("--hidden needs a file")?),
            contents: std::fs::read_to_string(file)?,
        }),
        (None, None) => Some(Hidden {
            path: "tests/test_referee_budget.py".into(),
            contents: BUDGET_TEST.into(),
        }),
        (None, Some(_)) => None,
    };
    let task = args.task.clone().unwrap_or_else(|| DEFAULT_TASK.into());

    let (pro, fast) = (term::provider()?, term::fast_provider()?);
    let engineers = (0..args.n).map(|i| {
        let (is_fast, temperature) = ROSTER[i % ROSTER.len()];
        let mut params = ModelParams { temperature: Some(temperature), ..Default::default() };
        params.extra.insert("thinking".into(), serde_json::json!({"type": "disabled"}));
        Engineer {
            name: format!("eng-{}", i + 1),
            style: &STYLES[i % STYLES.len()],
            provider: Arc::clone(if is_fast { &fast } else { &pro }),
            params,
        }
    });

    term::note(format!("target {}  task: {task}", repo.display()));
    term::note(format!(
        "judge: `{}`{}",
        args.test,
        if hidden.is_some() { " + hidden tests" } else { "" }
    ));
    let race = Race { task, repo: repo.clone(), dir: dir.path().into(), test: args.test, hidden };
    let finish = tournament::race(race, engineers.collect()).await?;

    let Some(winner) = finish.winner else {
        term::note("no green submission: nobody wins");
        return Ok(());
    };
    term::note(format!("winning diff ({}, branch {}):", winner.name, winner.branch));
    println!("{}", winner.diff);
    if args.apply {
        git(&repo, &["merge", "--ff-only", "-q", &winner.branch])?;
        term::note(format!("applied: {} is now at {}", repo.display(), winner.branch));
    } else {
        term::note(format!("not applied; the branch is {} in {}", winner.branch, repo.display()));
    }
    Ok(())
}

fn git(dir: &std::path::Path, args: &[&str]) -> anyhow::Result<()> {
    let status = std::process::Command::new("git").arg("-C").arg(dir).args(args).status()?;
    anyhow::ensure!(status.success(), "git {} failed", args.join(" "));
    Ok(())
}
