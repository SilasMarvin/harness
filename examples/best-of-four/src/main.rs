//! `best-of-four`: type a request; four engineers each do it in their own git worktree of the
//! target, a lead ranks the best two, and the one you pick lands on the target.
//!
//! ```sh
//! cargo run -p best-of-four                                   # on a fresh copy of the ledger
//! cargo run -p best-of-four -- --target ~/repo --test "cargo test"
//! echo 1 | cargo run -p best-of-four -- --task "Fix TASKS.md item 1"   # unattended
//! ```
//!
//! At the pick prompt, `1` or `2` lands that variant, `none` or an empty line drops them all,
//! and anything else is the next request. The provider comes from the environment, as in
//! `showcase-term`: `HARNESS_MODEL` for the lead and two engineers, `HARNESS_FAST_MODEL` for the
//! other two.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context as _;
use best_of_four::Bench;
use best_of_four::Engineer;
use best_of_four::Round;
use best_of_four::STYLES;
use harness_core::ModelParams;
use showcase_term as term;

/// The i-th engineer's model and temperature: the fast model or not.
const ROSTER: [(bool, f32); 4] = [(true, 0.2), (false, 0.5), (false, 0.9), (true, 1.0)];

struct Args {
    target: Option<PathBuf>,
    test: String,
    task: Option<String>,
}

fn args() -> anyhow::Result<Args> {
    let mut args =
        Args { target: None, test: "python3 -m unittest discover -s tests".into(), task: None };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        let mut value = || it.next().with_context(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--target" => args.target = Some(value()?.into()),
            "--test" => args.test = value()?,
            "--task" => args.task = Some(value()?),
            other => anyhow::bail!("unknown argument {other}"),
        }
    }
    Ok(args)
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = args()?;
    let finished = tokio::select! {
        result = session(args) => Some(result),
        _ = tokio::signal::ctrl_c() => None,
    };
    finished.unwrap_or_else(|| {
        term::note("interrupted; worktrees removed");
        std::process::exit(130)
    })
}

async fn session(args: Args) -> anyhow::Result<()> {
    let repo = match &args.target {
        Some(target) => target.canonicalize()?,
        None => term::fixture("best-of-four")?,
    };
    let (pro, fast) = (term::provider()?, term::fast_provider()?);
    let engineers = ROSTER.iter().zip(&STYLES).enumerate().map(|(i, (&(is_fast, t), style))| {
        let mut params = ModelParams { temperature: Some(t), ..Default::default() };
        params.extra.insert("thinking".into(), serde_json::json!({"type": "disabled"}));
        let provider = Arc::clone(if is_fast { &fast } else { &pro });
        Engineer { name: format!("eng-{}", i + 1), style, provider, params }
    });
    let bench = Bench {
        repo,
        test: args.test,
        engineers: engineers.collect(),
        lead: pro.clone(),
        lead_params: ModelParams::default(),
    };
    term::note(format!("target {}  tests: `{}`", bench.repo.display(), bench.test));

    let mut next = args.task;
    loop {
        let request = match next.take() {
            Some(request) => request,
            None => match term::ask("request> ").await {
                Some(line) if line.trim().is_empty() => continue,
                Some(line) => line,
                None => return Ok(()),
            },
        };
        let round = match bench.round(&request).await {
            Ok(round) => round,
            Err(error) => {
                term::note(format!("round failed: {error:#}"));
                continue;
            }
        };
        show(&round);
        if round.ranking.is_none() {
            continue;
        }
        let Some(answer) = term::ask("pick 1 or 2, none, or a new request> ").await else {
            return Ok(());
        };
        match answer.trim() {
            "1" | "2" => match round.land(answer.trim().parse()?) {
                Ok(v) => term::note(format!("landed {} ({}): {}", v.name, v.style, v.stat)),
                Err(error) => term::note(format!("could not land it: {error:#}")),
            },
            "" | "none" => term::note("nothing landed"),
            request => next = Some(request.to_string()),
        }
    }
}

fn show(round: &Round) {
    let mut tokens = round.lead.tokens;
    for v in &round.variants {
        tokens += v.usage.tokens;
        let tests = if v.passed { "tests pass" } else { "tests FAIL" };
        let stat = if v.stat.is_empty() { "no change" } else { v.stat.as_str() };
        let (u, style, model) = (&v.usage, v.style, &v.model);
        let line = format!(
            "{style:<10} {model:<16} {} {:>2} turns {:>6} tok  {tests}  {stat}",
            clock(u.time),
            u.turns,
            kilo(u.tokens)
        );
        term::note_as(&v.name, "", line);
    }
    let lead = kilo(round.lead.tokens);
    term::note(format!("round {}, {} tokens (lead {lead})", clock(round.elapsed), kilo(tokens)));
    let Some(ranking) = &round.ranking else {
        term::note("no variant changed anything");
        return;
    };
    for (rank, choice) in ranking.top.iter().enumerate() {
        let v = &round.variants[choice.variant - 1];
        term::note(format!("#{}  {} ({}, {})  {}", rank + 1, v.name, v.style, v.model, v.stat));
        term::note(format!("    what: {}", choice.what));
        term::note(format!("    why:  {}", choice.why));
    }
    term::note(format!("trade-off: {}", ranking.tradeoff));
}

fn clock(time: std::time::Duration) -> String {
    format!("{}m{:02}s", time.as_secs() / 60, time.as_secs() % 60)
}

fn kilo(n: u64) -> String {
    if n < 1000 { n.to_string() } else { format!("{:.1}k", n as f64 / 1000.0) }
}
