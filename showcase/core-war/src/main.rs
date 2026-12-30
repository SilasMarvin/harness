//! Core War: two teams of agents fight over one runtime. Red keeps troops alive, Blue
//! cancels them, and each agent's tools are runtime operations: spawn (attached or detached),
//! ps, cancel, interrupt and whisper. The screen redraws both process trees once a second.
//!
//! ```sh
//! HARNESS_MODEL=<commander model> HARNESS_FAST_MODEL=<troop model> \
//!   cargo run -p core-war -- [--rounds 2] [--secs 60]
//! ```
//!
//! `examples/README.md` lists the environment variables. Output that is not a terminal gets the log
//! as it happens and the trees every ten seconds.

use std::io::IsTerminal as _;
use std::io::Write as _;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context as _;
use core_war::Arena;
use core_war::Referee;
use core_war::Rules;
use core_war::Team;
use core_war::arena::State;
use showcase_term as term;

/// How long a dead agent stays on the screen once nothing below it is live.
const LINGER: Duration = Duration::from_secs(8);

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let rules = rules()?;
    let referee = Referee::new(rules.clone(), term::provider(4096)?, term::fast_provider(1024)?);
    let tty = std::io::stdout().is_terminal();
    let color = tty && std::env::var_os("NO_COLOR").is_none();
    let display = tokio::spawn(show(referee.arena.clone(), tty, color));

    for _ in 0..rules.rounds {
        if referee.arena.budget.tokens_spent() >= rules.max_total_tokens {
            referee.arena.state().log("token budget spent");
            break;
        }
        let score = referee.play_round().await?;
        let line = format!("bell: red {:+}, blue {:+} this round", score.red, score.blue);
        referee.arena.state().log(line);
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    display.abort();
    let state = referee.arena.state().clone();
    let spent = referee.arena.budget.tokens_spent();
    let frame = if tty {
        format!("\x1b[H\x1b[2J{}", frame(&state, &rules, spent, color))
    } else {
        header(&state, &rules, spent, color) + &tree(&state, &rules, color)
    };
    let total = state.total;
    let winner = match total.red.cmp(&total.blue) {
        std::cmp::Ordering::Greater => paint(color, "1;31", "RED WINS"),
        std::cmp::Ordering::Less => paint(color, "1;34", "BLUE WINS"),
        std::cmp::Ordering::Equal => paint(color, "1", "DRAW"),
    };
    println!("{frame}\n{winner}  red {} · blue {} · {spent} tokens", total.red, total.blue);
    referee.shutdown().await;
    Ok(())
}

async fn show(arena: Arc<Arena>, tty: bool, color: bool) {
    let rules = arena.rules.clone();
    let (mut printed, mut second) = (0, 0u64);
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    loop {
        tick.tick().await;
        second += 1;
        let state = arena.state().clone();
        let spent = arena.budget.tokens_spent();
        let out = if tty {
            format!("\x1b[H\x1b[2J{}", frame(&state, &rules, spent, color))
        } else {
            let mut out = log(&state.log[printed..], color);
            if second.is_multiple_of(10) {
                out += &(header(&state, &rules, spent, color) + &tree(&state, &rules, color));
            }
            out
        };
        printed = state.log.len();
        let mut stdout = std::io::stdout().lock();
        let _ = stdout.write_all(out.as_bytes());
        let _ = stdout.flush();
    }
}

fn frame(state: &State, rules: &Rules, spent: u64, color: bool) -> String {
    let log = log(&state.log[state.log.len().saturating_sub(12)..], color);
    format!("{}\n{}\n{log}", header(state, rules, spent, color), tree(state, rules, color))
}

fn header(state: &State, rules: &Rules, spent: u64, color: bool) -> String {
    let title = format!(
        "CORE WAR · round {}/{} · {}s/{}s · live {}/{} · tokens {}k/{}k",
        state.round,
        rules.rounds,
        state.elapsed().min(rules.round).as_secs(),
        rules.round.as_secs(),
        state.live().count(),
        rules.max_live_agents,
        spent / 1000,
        rules.max_total_tokens / 1000,
    );
    let (total, round) = (state.total, state.round_score);
    let red = format!("RED {} ({:+} this round)", total.red, round.red);
    let blue = format!("BLUE {} ({:+} this round)", total.blue, round.blue);
    let (title, red, blue) =
        (paint(color, "1", &title), paint(color, "1;31", &red), paint(color, "1;34", &blue));
    format!("{title}\n{red}  {blue}\n")
}

fn tree(state: &State, rules: &Rules, color: bool) -> String {
    let lines = state.tree(rules.ttl, LINGER).into_iter().map(|(team, alive, line)| {
        let sgr = match (alive, team) {
            (false, _) => "2",
            (true, Team::Red) => "31",
            (true, Team::Blue) => "34",
        };
        paint(color, sgr, &line) + "\n"
    });
    lines.collect()
}

fn log(lines: &[String], color: bool) -> String {
    let paint_line = |line: &String| {
        let sgr = match line.get(6..).and_then(|rest| rest.chars().next()) {
            Some('✝') => "31",
            Some('⚡') => "33",
            Some('✋') => "36",
            Some('✗' | '⌛') => "2",
            Some('─') => "1",
            _ => "",
        };
        paint(color, sgr, line) + "\n"
    };
    lines.iter().map(paint_line).collect()
}

fn paint(color: bool, sgr: &str, text: &str) -> String {
    let text = term::visible(text);
    if color && !sgr.is_empty() { format!("\x1b[{sgr}m{text}\x1b[0m") } else { text }
}

fn rules() -> anyhow::Result<Rules> {
    let mut rules = Rules::default();
    let mut args = std::env::args().skip(1);
    while let Some(flag) = args.next() {
        let value = args.next().with_context(|| format!("{flag} needs a value"))?;
        let number: u64 = value.parse().with_context(|| format!("{flag} takes a number"))?;
        match flag.as_str() {
            "--rounds" => rules.rounds = number as u32,
            "--secs" => rules.round = Duration::from_secs(number),
            _ => anyhow::bail!("unknown flag {flag}; see the module docs"),
        }
    }
    Ok(rules)
}
