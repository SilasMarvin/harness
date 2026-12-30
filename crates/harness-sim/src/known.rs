//! The bugs core has that the simulator finds. A run that breaks any other promise fails the tests,
//! and so does a bug listed here that no longer shows.

use std::time::Duration;

use crate::isolate::pool;
use crate::plan::Plan;
use crate::report::report;
use crate::sched::Schedule;

pub struct Known {
    /// Its name, and that of the file in `known` that holds a plan which shows it.
    pub id: &'static str,
    pub what: &'static str,
    /// The kinds of violation it causes.
    pub kinds: &'static [&'static str],
    plan: &'static str,
}

macro_rules! known {
    ($($id:literal $what:literal [$($kind:literal)*])*) => {
        &[$(Known {
            id: $id,
            what: $what,
            kinds: &[$($kind),*],
            plan: include_str!(concat!("../known/", $id, ".json")),
        }),*]
    };
}

/// Every known bug.
pub const KNOWN: &[Known] = known! {
    "wait-dropped-by-nobody"
    "A wait for input through the policy's own `Cx` fails as a dropped call would, when the policy \
     returns while the interrupt the wait is to report is being journaled."
    ["error/wait-dropped-by-nobody"]

    "cancel-late"
    "`cancel` can return before the tokens of a descendant are cancelled, when another task was \
     passing the same stop on to it."
    ["cancel/late"]

    "resume-outlasts-shutdown"
    "A resume that waits for the end of an earlier start of its agent, which failed or was given \
     up, does not fail when the harness shuts down, but once that end is journaled."
    ["start/claim-outlasts-stop"]

    "dropped-call-keeps-no-text"
    "An interrupted call that is dropped while the report waits behind another write is journaled \
     without the text it had streamed."
    ["interrupt/empty-reply" "interrupt/streamed"]

    "step-beside-a-wait"
    "A step does not end with an interrupt that comes between its model call and its dispatch while \
     the policy also waits for input, or with one of the delivery it serves."
    ["interrupt/goes-on" "interrupt/later-note"]

    "usage-after-append-reply"
    "`usage` of an agent's records leaves out a sample that follows an appended reply."
    ["usage/of-records"]

    "failed-after-finish"
    "The failure of a dropped sample is published after its agent has finished, when the write \
     before the sample's fails."
    ["emitted/after-finish"]

    "test-agent-record-lost"
    "A record that a test agent asked for is not written, or not waited for by a shutdown, when the \
     last of its `Cx`s is dropped."
    ["record/lost" "shutdown/test-append"]
};

impl Known {
    pub fn plan(&self) -> Plan {
        serde_json::from_str(self.plan).expect("a known plan is a plan")
    }

    pub fn explains(&self, kind: &str) -> bool {
        self.kinds.contains(&kind)
    }

    /// Whether the bug still shows: in its plan, or, as a change of core moves the scheduling
    /// choices, in one that schedules the same program otherwise.
    fn shows(&self) -> bool {
        let shows = |plan: &Plan| {
            report(plan, false).violations.iter().any(|violation| self.explains(&violation.kind))
        };
        let plan = self.plan();
        if shows(&plan) {
            return true;
        }
        let with = |schedule| Plan { schedule, ..plan.clone() };
        if !plan.schedule.at.is_empty() {
            let mut points: Vec<u64> = (0..report(&plan, false).points).collect();
            points.sort_by_key(|point| point.abs_diff(plan.schedule.at[0]));
            let at = |at| with(Schedule { at: vec![at], ..plan.schedule.clone() });
            return points.into_iter().map(at).any(|plan| shows(&plan));
        }
        plan.schedule != Schedule::fifo()
            && (0..SCHEDULES)
                .map(|seed| with(Schedule { seed, ..plan.schedule.clone() }))
                .any(|plan| shows(&plan))
    }
}

/// Seeds tried for the schedule of a known bug's plan.
const SCHEDULES: u64 = 500;

/// The known bug that explains a violation of `kind`.
pub fn known(kind: &str) -> Option<&'static Known> {
    KNOWN.iter().find(|known| known.explains(kind))
}

/// The known bugs that no longer show.
pub fn fixed(jobs: usize) -> Vec<&'static Known> {
    let mut fixed = Vec::new();
    let work = |job: usize, send: &mut dyn FnMut(usize)| {
        for (number, known) in KNOWN.iter().enumerate().skip(job).step_by(jobs) {
            if !known.shows() {
                send(number);
            }
        }
    };
    pool(jobs, work, |number| {
        fixed.push(&KNOWN[number]);
        true
    });
    fixed
}

/// How long to look for a smaller plan that shows a violation.
pub const SHRINKING: Duration = Duration::from_secs(20);
