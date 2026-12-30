//! Many runs at once: of seeds, or of every way one small run can go wrong.

use std::ops::Range;
use std::time::Duration;
use std::time::Instant;

use serde::Deserialize;
use serde::Serialize;

use crate::check::Violation;
use crate::isolate::pool;
use crate::plan::Faults;
use crate::plan::Io;
use crate::plan::Plan;
use crate::report::report;
use crate::sched::Schedule;

/// One run of a campaign.
#[derive(Debug, Serialize, Deserialize)]
pub struct Ran {
    /// Which run it was.
    pub number: u64,
    /// How long after the start of the campaign it ended.
    pub after: Duration,
    pub violations: Vec<Violation>,
}

/// Runs the plans of `numbers` in `jobs` processes, until all are done or `limit` has passed, and
/// gives each run's result to `each` until that returns false.
pub fn campaign(
    jobs: usize,
    numbers: Range<u64>,
    limit: Duration,
    plan: impl Fn(u64) -> Plan,
    each: impl FnMut(Ran) -> bool,
) {
    let start = Instant::now();
    let work = |job: usize, send: &mut dyn FnMut(Ran)| {
        for number in numbers.clone().skip(job).step_by(jobs) {
            if start.elapsed() > limit {
                return;
            }
            let violations = report(&plan(number), false).violations;
            send(Ran { number, after: start.elapsed(), violations });
        }
    };
    pool(jobs, work, each);
}

/// Every variant of `plan` in which one more thing goes wrong: each operation in each way it can
/// fail, the program cut short at each operation, and the running task suspended once, at each
/// point it can be. `plan` lists its own faults.
pub fn variants(plan: &Plan) -> Vec<Plan> {
    let base = Plan { schedule: Schedule::fifo(), ..plan.clone() };
    let ran = report(&base, false);
    let mut variants = vec![base.clone()];
    for key in &ran.operations {
        let io = Io::of(key);
        for fault in io.failures().into_iter().chain(io.cuts()) {
            let mut faults = ran.fired.clone();
            if faults.insert(key.clone(), fault).is_none() {
                variants.push(Plan { faults: Faults::Listed(faults), ..base.clone() });
            }
        }
    }
    for at in 0..ran.points {
        let schedule = Schedule { at: vec![at], ..Schedule::fifo() };
        variants.push(Plan { schedule, ..base.clone() });
    }
    variants
}
