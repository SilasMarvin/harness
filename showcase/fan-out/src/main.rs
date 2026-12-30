//! `fan-out`: chat with a lead agent that sends every request to N sub-agents at once and answers
//! from all N replies.
//!
//! ```sh
//! cargo run -p fan-out                                   # ask: 4 read-only engineers, the ledger
//! cargo run -p fan-out -- --n 10 --target ~/repo         # ask 10 about another repository
//! cargo run -p fan-out -- --preset code --test "cargo test"
//! echo 1 | cargo run -p fan-out -- --preset code --task "Fix TASKS.md item 1."   # unattended
//! ```
//!
//! `--preset ask` engineers read the code and answer; the lead merges their answers and says
//! where they disagree. `--preset code` engineers each change the code in a git worktree; the
//! lead ranks the best two, and the one you pick lands on the target. `--instructions` replaces
//! the engineers' role, `--lead` the lead's instructions, and `--models mix|pro|fast` picks
//! `HARNESS_MODEL` (pro) or `HARNESS_FAST_MODEL` (fast) for them. `--temperatures` spreads them
//! over temperatures from 0.2 to 1.0 with thinking off, which newer Claude models refuse.
//! `examples/README.md` lists the environment variables.

use std::collections::BTreeMap;
use std::num::NonZeroU32;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use anyhow::Context as _;
use async_trait::async_trait;
use fan_out::FanOut;
use fan_out::Seat;
use fan_out::ask;
use fan_out::code;
use fan_out::code::Ranking;
use fan_out::code::Worktrees;
use fan_out::turns;
use harness_core::Agent;
use harness_core::Harness;
use harness_core::ModelParams;
use harness_core::NoopJournal;
use harness_core::Outcome;
use harness_core::Policy;
use harness_core::middleware::Middleware;
use harness_core::middleware::ModelCall;
use harness_core::middleware::ModelCallReq;
use harness_core::middleware::Next;
use harness_core::text_content;
use harness_middleware::Retry;
use harness_policies::Chat;
use harness_policies::Service;
use harness_policies::StructuredOutput;
use showcase_term as term;

const ASK_LEAD: &str = "You lead several engineers. Every message the user sends goes to all of \
                        them at once; each reads the code on its own and replies, and their \
                        replies follow the message. Answer the user in one reply. State what \
                        they agree on once, with their file:line references. Where they \
                        disagree, or one found something the others missed, say so, naming the \
                        replies, and say which is right when the replies' evidence settles it. \
                        Drop what is wrong. Be brief.";

const USAGE: &str = "\
usage: fan-out [--preset ask|code] [--n N] [--target DIR] [--test CMD] [--task TEXT]
               [--instructions TEXT] [--lead TEXT] [--models mix|pro|fast] [--temperatures]
--temperatures spreads the engineers over temperatures from 0.2 to 1.0 with thinking off; newer
Claude models refuse both, and every call then fails";

struct Args {
    code: bool,
    n: usize,
    target: Option<PathBuf>,
    test: String,
    task: Option<String>,
    role: Option<String>,
    lead: Option<String>,
    models: String,
    temperatures: bool,
}

fn args() -> anyhow::Result<Args> {
    let mut args = Args {
        code: false,
        n: 4,
        target: None,
        test: "python3 -m unittest discover -s tests".into(),
        task: None,
        role: None,
        lead: None,
        models: "mix".into(),
        temperatures: false,
    };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        let mut value = || it.next().with_context(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--preset" => match value()?.as_str() {
                "ask" => args.code = false,
                "code" => args.code = true,
                other => anyhow::bail!("unknown preset {other}: ask or code"),
            },
            "--n" => args.n = value()?.parse().context("--n takes a number")?,
            "--target" => args.target = Some(value()?.into()),
            "--test" => args.test = value()?,
            "--task" => args.task = Some(value()?),
            "--instructions" => args.role = Some(value()?),
            "--lead" => args.lead = Some(value()?),
            "--models" => args.models = value()?,
            "--temperatures" => args.temperatures = true,
            other => anyhow::bail!("unknown argument {other}\n{USAGE}"),
        }
    }
    anyhow::ensure!(args.n > 0, "--n must be at least 1");
    anyhow::ensure!(["mix", "pro", "fast"].contains(&&*args.models), "--models: mix, pro or fast");
    Ok(args)
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = args()?;
    let repo = match &args.target {
        Some(target) => target.canonicalize()?,
        None => term::fixture("fan-out")?,
    };
    let trees = Worktrees::new(repo.clone());
    let finished = tokio::select! {
        result = session(args, repo, trees.clone()) => Some(result),
        _ = tokio::signal::ctrl_c() => None,
    };
    trees.clear();
    finished.unwrap_or_else(|| {
        term::note("interrupted");
        std::process::exit(130)
    })
}

/// The settings of sub-agent `i` of `n`: the provider's defaults or, if `temperatures`, one of a
/// spread from 0.2 to 1.0, with thinking off so that it applies.
fn params(i: usize, n: usize, temperatures: bool) -> ModelParams {
    if !temperatures {
        return ModelParams::new();
    }
    let t = if n == 1 { 0.5 } else { 0.2 + 0.8 * i as f32 / (n - 1) as f32 };
    ModelParams::new().temperature(t).disable_thinking()
}

/// Sub-agent `i` of `n`: alternately on the pro and the fast model (or all on one), with its
/// [`params`].
fn seats(n: usize, models: &str, temperatures: bool) -> anyhow::Result<Vec<Seat>> {
    let (pro, fast) = (term::provider(16_000)?, term::fast_provider(16_000)?);
    let seat = |i: usize| {
        let is_fast = models == "fast" || (models == "mix" && i % 2 == 1);
        let provider = if is_fast { fast.clone() } else { pro.clone() };
        Seat { provider, params: params(i, n, temperatures) }
    };
    Ok((0..n).map(seat).collect())
}

async fn session(args: Args, repo: PathBuf, trees: Arc<Worktrees>) -> anyhow::Result<()> {
    let seats = seats(args.n, &args.models, args.temperatures)?;
    let fan_out: Arc<dyn Policy> = if args.code {
        let role = args.role.unwrap_or(code::ROLE.into());
        let subagent = code::subagent(trees.clone(), args.test.clone(), role, seats);
        Arc::new(FanOut::new(args.n, subagent, code::lead(trees.clone())))
    } else {
        let role = args.role.unwrap_or(ask::ROLE.into());
        Arc::new(FanOut::new(args.n, ask::subagent(repo.clone(), role, seats), Chat::new(turns())))
    };
    let instructions = args.lead.unwrap_or(if args.code { code::LEAD } else { ASK_LEAD }.into());
    let lead = Agent::new(term::provider(16_000)?, Arc::new(Service::new(fan_out)))
        .name("lead")
        .instructions(instructions);

    let meter = Arc::new(Meter::default());
    let retry =
        Retry::new(NonZeroU32::new(6).unwrap(), Duration::from_secs(1), Duration::from_secs(30));
    let harness = Harness::builder(Arc::new(NoopJournal))
        .layer_model(meter.clone())
        .layer_model(Arc::new(retry))
        .build();
    let printer = term::Printer::new().hide_thinking();
    let printer = if args.code { printer.hide("lead") } else { printer };
    let printer = printer.spawn(harness.subscribe(NonZeroUsize::new(1 << 16).unwrap()));
    let lead = harness.spawn(lead).execute().await?;
    let me = harness.endpoint();
    let preset = if args.code { "code" } else { "ask" };
    term::note(format!("{preset} × {} on {}", args.n, repo.display()));

    let mut next = args.task;
    loop {
        let message = match next.take() {
            Some(message) => message,
            None => match term::ask("you> ").await {
                Some(line) if line.trim().is_empty() => continue,
                Some(line) => line,
                None => break,
            },
        };
        let start = Instant::now();
        let reply = me.request(lead.id(), text_content(message), Duration::MAX).await;
        term::note(format!("{} {}", clock(start.elapsed()), meter.take()));
        match reply {
            Err(error) => term::note(format!("the lead failed: {error}")),
            Ok(reply) if args.code => {
                let ranking = StructuredOutput::<Ranking>::parse(&reply.text());
                match ranking {
                    Ok(ranking) if !ranking.top.is_empty() => {
                        show(&trees, &ranking);
                        let Some(answer) = term::ask("pick 1 or 2, none, or a new request> ").await
                        else {
                            break;
                        };
                        next = land(&trees, &ranking, answer);
                    }
                    Ok(_) => term::note("no engineer changed anything"),
                    Err(error) => term::note(format!("the lead's ranking is unreadable: {error}")),
                }
            }
            Ok(_) => {}
        }
        trees.clear();
    }
    lead.close_inbox();
    let _ = lead.join().await;
    harness.shutdown().await;
    let _ = printer.await;
    Ok(())
}

fn show(trees: &Worktrees, ranking: &Ranking) {
    for (rank, choice) in ranking.top.iter().enumerate() {
        let stat = trees.stat(choice.variant).unwrap_or_default();
        term::note(format!("#{}  eng-{}  {stat}", rank + 1, choice.variant));
        term::note(format!("    what: {}", choice.what));
        term::note(format!("    why:  {}", choice.why));
    }
    term::note(format!("trade-off: {}", ranking.tradeoff));
}

/// Land the variant `answer` picks; the next request if `answer` is one instead.
fn land(trees: &Worktrees, ranking: &Ranking, answer: String) -> Option<String> {
    let choice = match answer.trim() {
        "1" => &ranking.top[0],
        "2" if ranking.top.len() == 2 => &ranking.top[1],
        "" | "none" => {
            term::note("nothing landed");
            return None;
        }
        _ => return Some(answer),
    };
    match trees.land(choice.variant) {
        Ok(()) => term::note(format!("landed eng-{}", choice.variant)),
        Err(error) => term::note(format!("could not land it: {error:#}")),
    }
    None
}

/// Model calls and tokens per model since the last [`take`](Self::take).
#[derive(Default)]
struct Meter(Mutex<BTreeMap<String, [u64; 3]>>);

impl Meter {
    fn take(&self) -> String {
        let counts = std::mem::take(&mut *self.0.lock().unwrap());
        let models = counts.iter().map(|(model, [calls, input, output])| {
            format!("{model}: {calls} calls, {} in, {} out", kilo(*input), kilo(*output))
        });
        models.collect::<Vec<_>>().join("; ")
    }
}

#[async_trait]
impl Middleware<ModelCall> for Meter {
    async fn handle(
        &self,
        req: ModelCallReq,
        next: Next<ModelCall>,
    ) -> harness_core::Result<Outcome> {
        let model = req.provider.model().to_string();
        let outcome = next.run(req).await?;
        let mut counts = self.0.lock().unwrap();
        let entry = counts.entry(model).or_default();
        entry[0] += 1;
        entry[1] += outcome.usage.total_input();
        entry[2] += outcome.usage.output_tokens;
        Ok(outcome)
    }
}

fn clock(time: Duration) -> String {
    format!("{}m{:02}s", time.as_secs() / 60, time.as_secs() % 60)
}

fn kilo(n: u64) -> String {
    if n < 1000 { n.to_string() } else { format!("{:.1}k", n as f64 / 1000.0) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sub_agents_run_on_the_providers_defaults_unless_asked_for_temperatures() {
        assert!((0..3).all(|i| params(i, 3, false) == ModelParams::new()));
        let spread = [0.2, 0.6, 1.0].map(|t| ModelParams::new().temperature(t).disable_thinking());
        assert_eq!([0, 1, 2].map(|i| params(i, 3, true)), spread);
    }
}
