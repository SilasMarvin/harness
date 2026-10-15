//! em: work with an engineering manager. You talk to the EM; it has no file tools, sends
//! read-only scouts to learn the repository, plans with you, and once you `/approve` the plan has
//! engineers with edit tools build it step by step, reviewing each diff against the plan and
//! Ponytail.
//!
//! `cargo run -p em -- [--repo DIR] [--test CMD] [--task TEXT] [--thinking]`. Without `--repo` it
//! works on a fresh git copy of `examples/showcase-fixture/ledger`. Lines come from stdin, so a
//! file of lines piped in runs it unattended. Commands: `/approve`, `/plan`, `/quit`. The EM uses
//! `HARNESS_MODEL`, scouts and engineers `HARNESS_FAST_MODEL` (or `HARNESS_MODEL`), on the
//! Anthropic-compatible API at `ANTHROPIC_BASE_URL` with `ANTHROPIC_API_KEY` or
//! `ANTHROPIC_AUTH_TOKEN`.

use std::num::NonZeroU32;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context as _;
use anyhow::bail;
use em::Board;
use em::Team;
use harness_core::Harness;
use harness_core::NoopJournal;
use harness_core::text_content;
use harness_middleware::Retry;
use showcase_term as term;

const LEDGER_TEST: &str = "python3 -m unittest discover -s tests";

struct Args {
    repo: Option<PathBuf>,
    test: String,
    task: Option<String>,
    thinking: bool,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = parse_args()?;
    let dir = match args.repo {
        Some(repo) => repo.canonicalize().with_context(|| format!("no repository at {repo:?}"))?,
        None => term::fixture("em")?,
    };
    term::note(format!("repository: {}", dir.display()));

    let board = Board::default();
    let team = Arc::new(Team {
        dir: dir.clone(),
        test: args.test,
        em: term::provider(16_000)?,
        engineers: term::fast_provider(16_000)?,
        board: board.clone(),
    });
    let retry =
        Retry::new(NonZeroU32::new(5).unwrap(), Duration::from_secs(2), Duration::from_secs(30));
    let harness = Harness::builder(Arc::new(NoopJournal)).layer_model(Arc::new(retry)).build();
    let mut printer = term::Printer::new();
    if !args.thinking {
        printer = printer.hide_thinking();
    }
    let printer = printer.spawn(harness.subscribe(NonZeroUsize::new(4096).unwrap()));
    let em = harness.spawn(team.em()).execute().await?;
    let me = harness.endpoint();

    let mut first = args.task;
    let mut prompt = "you> ";
    loop {
        let line = match first.take() {
            Some(task) => {
                term::note(format!("you> {task}"));
                task
            }
            None => match term::ask(prompt).await {
                Some(line) => line,
                None => break,
            },
        };
        let message = match line.trim() {
            "" => continue,
            "/quit" => break,
            "/plan" => {
                match board.plan() {
                    Some((version, plan)) => {
                        term::note(format!("plan v{version}\n{}", plan.render()))
                    }
                    None => term::note("no plan yet"),
                }
                continue;
            }
            "/approve" => match board.approve() {
                Some(version) => {
                    term::note(format!("plan v{version} approved"));
                    format!("I approve plan v{version}. Build it.")
                }
                None => {
                    term::note("no plan to approve yet");
                    continue;
                }
            },
            text => text.to_string(),
        };

        let before = board.plan().map(|(version, _)| version);
        let reply = me.request(em.id(), text_content(message), Duration::from_secs(3600));
        if let Err(e) = reply.await {
            term::note(format!("the EM could not answer: {e}"));
        }
        prompt = "you> ";
        if let Some((version, plan)) = board.plan()
            && Some(version) != before
            && !board.approved()
        {
            term::note(format!("plan v{version}\n{}", plan.render()));
            prompt = "/approve, or say what to change> ";
        }
    }

    em.close_inbox();
    let _ = em.join().await;
    harness.shutdown().await;
    printer.await?;
    term::note(format!("repository: {} (git diff HEAD to review)", dir.display()));
    Ok(())
}

fn parse_args() -> anyhow::Result<Args> {
    let mut args = Args { repo: None, test: LEDGER_TEST.into(), task: None, thinking: false };
    let mut argv = std::env::args().skip(1);
    while let Some(flag) = argv.next() {
        let mut value = || argv.next().with_context(|| format!("{flag} needs a value"));
        match flag.as_str() {
            "--repo" => args.repo = Some(value()?.into()),
            "--test" => args.test = value()?,
            "--task" => args.task = Some(value()?),
            "--thinking" => args.thinking = true,
            _ => bail!("usage: em [--repo DIR] [--test CMD] [--task TEXT] [--thinking]"),
        }
    }
    Ok(args)
}
