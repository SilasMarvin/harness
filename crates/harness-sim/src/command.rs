//! The `harness-sim` command.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::process::ExitCode;
use std::time::Duration;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use crate::campaign::Ran;
use crate::campaign::campaign;
use crate::campaign::variants;
use crate::check::Violation;
use crate::known::KNOWN;
use crate::known::SHRINKING;
use crate::known::fixed;
use crate::known::known;
use crate::plan::Faults;
use crate::plan::Plan;
use crate::report::Report;
use crate::report::report;
use crate::report::report_here;
use crate::scenarios::long;
use crate::scenarios::scenarios;
use crate::shrink::shrink;

const USAGE: &str = "\
harness-sim check             What the tests run: fixed seeds, every scenario with each thing that
                              can go wrong in it, and whether each known bug still shows.
harness-sim fuzz [SECONDS]    Fresh seeds, for a minute or for SECONDS.
harness-sim sweep FROM TO     The seeds from FROM up to TO.
harness-sim survey [SECONDS]  When random seeds, and then the scenarios, first find each known bug.
harness-sim replay RUN [here] One run: its trace and what it broke. `here` runs it in this process,
                              for a debugger.
harness-sim shrink RUN KIND   The smallest plan found that breaks what RUN breaks, of that kind.
harness-sim exhaust RUN       RUN with each thing that can go wrong in it.

A RUN is a seed, the name of a scenario or a known bug, or a file that holds a plan. JOBS sets how
many processes run at once: one per core by default.";

/// Seeds the tests run.
const SEEDS: u64 = 3_000;
/// Seeds the tests run twice, to see that a seed decides its run.
const TWICE: u64 = 100;
const FOREVER: Duration = Duration::from_secs(1 << 30);

/// Runs the `harness-sim` command with the process's arguments. The calling process must have no
/// other thread: runs are forked from it.
pub fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let jobs = std::env::var("JOBS").ok().and_then(|jobs| jobs.parse().ok());
    let jobs = jobs.unwrap_or_else(|| std::thread::available_parallelism().map_or(1, usize::from));
    match args[..] {
        ["check"] => check(jobs),
        ["fuzz"] => fuzz(jobs, 60),
        ["fuzz", seconds] => fuzz(jobs, number(seconds)),
        ["sweep", from, to] => {
            let mut tally = Tally::default();
            campaign(jobs, number(from)..number(to), FOREVER, Plan::generate, |ran| tally.add(ran));
            tally.finish(Plan::generate)
        }
        ["survey"] => survey(jobs, 60),
        ["survey", seconds] => survey(jobs, number(seconds)),
        ["replay", run] => show(&report(&plan(run), true)),
        ["replay", run, "here"] => show(&report_here(&plan(run), true)),
        ["shrink", run, kind] => {
            let plan = shrink(&plan(run), kind, SHRINKING * 3);
            let code = show(&report(&plan, true));
            println!("{}", plan.to_json());
            code
        }
        ["exhaust", run] => exhaust(jobs, run, &plan(run)),
        _ => {
            eprintln!("{USAGE}");
            ExitCode::FAILURE
        }
    }
}

fn number(arg: &str) -> u64 {
    arg.parse().unwrap_or_else(|_| panic!("{arg} is not a number\n\n{USAGE}"))
}

/// The plan `run` names.
fn plan(run: &str) -> Plan {
    if let Ok(seed) = run.parse() {
        return Plan::generate(seed);
    }
    if let Some((_, plan)) = scenarios().chain(long()).find(|(name, _)| *name == run) {
        return plan;
    }
    if let Some(known) = KNOWN.iter().find(|known| known.id == run) {
        return known.plan();
    }
    let json = std::fs::read_to_string(run).unwrap_or_else(|e| panic!("{run}: {e}\n\n{USAGE}"));
    serde_json::from_str(&json).unwrap_or_else(|e| panic!("{run} is not a plan: {e}"))
}

fn show(report: &Report) -> ExitCode {
    println!("{}", report.trace);
    for Violation { kind, detail } in &report.violations {
        println!("{kind}: {detail}");
    }
    ExitCode::SUCCESS
}

/// What a campaign found.
#[derive(Default)]
struct Tally {
    runs: u64,
    /// How many runs showed each kind of violation, and the first that did.
    kinds: BTreeMap<String, (u64, u64)>,
}

impl Tally {
    fn add(&mut self, ran: Ran) -> bool {
        self.runs += 1;
        let kinds: BTreeSet<String> = ran.violations.into_iter().map(|v| v.kind).collect();
        for kind in kinds {
            let (count, first) = self.kinds.entry(kind).or_insert((0, ran.number));
            *count += 1;
            *first = ran.number.min(*first);
        }
        true
    }

    /// Prints what was found. A run that shows a bug that is not known is shrunk and printed, and
    /// makes it fail.
    fn finish(self, plan: impl Fn(u64) -> Plan) -> ExitCode {
        println!("{} runs", self.runs);
        for (kind, (count, first)) in &self.kinds {
            let id = known(kind).map_or("NOT KNOWN", |known| known.id);
            println!("{count:>7}  {kind} (first in {first}): {id}");
        }
        let mut code = ExitCode::SUCCESS;
        for (kind, (_, first)) in self.kinds.iter().filter(|(kind, _)| known(kind).is_none()) {
            println!("\n{kind}, first in {first}, shrunk:\n");
            let plan = shrink(&plan(*first), kind, SHRINKING);
            show(&report(&plan, true));
            println!(
                "\nReplay it with `harness-sim replay FILE`, where FILE holds:\n{}",
                plan.to_json()
            );
            code = ExitCode::FAILURE;
        }
        code
    }
}

fn fuzz(jobs: usize, seconds: u64) -> ExitCode {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).expect("after 1970");
    // Short enough to read, and far enough from the last start not to repeat its seeds.
    let first = now.as_millis() as u64 * 1_000;
    let mut tally = Tally::default();
    let limit = Duration::from_secs(seconds);
    campaign(jobs, first..u64::MAX, limit, Plan::generate, |ran| tally.add(ran));
    tally.finish(Plan::generate)
}

fn exhaust(jobs: usize, name: &str, plan: &Plan) -> ExitCode {
    let variants = variants(plan);
    println!("{name}:");
    let variant = |number: u64| variants[number as usize].clone();
    let mut tally = Tally::default();
    campaign(jobs, 0..variants.len() as u64, FOREVER, variant, |ran| tally.add(ran));
    tally.finish(variant)
}

fn check(jobs: usize) -> ExitCode {
    let mut good = true;
    let mut expect = |code| good &= code == ExitCode::SUCCESS;
    for known in fixed(jobs) {
        println!(
            "{} no longer shows: remove it from `known.rs`. It was:\n{}",
            known.id, known.what
        );
        expect(ExitCode::FAILURE);
    }
    for seed in 0..TWICE {
        let trace = || report(&Plan::generate(seed), true).trace;
        if trace() != trace() {
            println!("seed {seed} does not decide its run");
            expect(ExitCode::FAILURE);
        }
    }
    let mut tally = Tally::default();
    campaign(jobs, 0..SEEDS, FOREVER, Plan::generate, |ran| tally.add(ran));
    expect(tally.finish(Plan::generate));
    for (name, plan) in scenarios() {
        expect(exhaust(jobs, name, &plan));
    }
    let plans: Vec<Plan> = long().map(|(_, plan)| plan).collect();
    println!("long programs:");
    let mut tally = Tally::default();
    let plan = |number: u64| plans[number as usize].clone();
    campaign(jobs, 0..plans.len() as u64, FOREVER, plan, |ran| tally.add(ran));
    expect(tally.finish(plan));
    if good { ExitCode::SUCCESS } else { ExitCode::FAILURE }
}

/// How a campaign first showed a known bug.
type Finds = BTreeMap<&'static str, (Duration, String)>;

fn note(finds: &mut Finds, ran: &Ran, name: &str) {
    for id in ran.violations.iter().filter_map(|v| known(&v.kind)).map(|known| known.id) {
        let run = format!("{name}{}", ran.number);
        let find = finds.entry(id).or_insert((ran.after, run.clone()));
        if ran.after < find.0 {
            *find = (ran.after, run);
        }
    }
}

fn survey(jobs: usize, seconds: u64) -> ExitCode {
    let mut random = Finds::new();
    let limit = Duration::from_secs(seconds);
    let mut runs = 0;
    campaign(jobs, 0..u64::MAX, limit, Plan::generate, |ran| {
        runs += 1;
        note(&mut random, &ran, "");
        random.len() < KNOWN.len()
    });
    println!("{runs} random runs in {jobs} processes");
    let mut exhaustive = BTreeMap::<&str, Vec<String>>::new();
    for (name, plan) in scenarios() {
        let (variants, mut finds) = (variants(&plan), Finds::new());
        let variant = |number: u64| variants[number as usize].clone();
        campaign(jobs, 0..variants.len() as u64, FOREVER, variant, |ran| {
            note(&mut finds, &ran, "");
            true
        });
        println!("{name}: {} variants", variants.len());
        for (id, (after, run)) in finds {
            let variant = &variants[run.parse::<usize>().expect("a number")];
            let how = match &variant.faults {
                Faults::Listed(faults) if !faults.is_empty() => format!("{faults:?}"),
                _ => format!("suspended at {:?}", variant.schedule.at),
            };
            let found = format!("{name} {how} ({:.1} s)", after.as_secs_f64());
            exhaustive.entry(id).or_default().push(found);
        }
    }
    for known in KNOWN {
        let random = random.get(known.id).map_or("not found".into(), |(after, seed)| {
            format!("seed {seed} after {:.1} s", after.as_secs_f64())
        });
        println!("{}\n    random: {random}", known.id);
        for found in exhaustive.remove(known.id).unwrap_or_default() {
            println!("    exhaustive: {found}");
        }
    }
    ExitCode::SUCCESS
}
