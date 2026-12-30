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
    "cancel-as-interrupt"
    "A session call that a cancel or a shutdown stops can fail with `Interrupted`, and an interrupt \
     nobody made is journaled."
    ["error/interrupted-by-nobody" "interrupt/twice" "interrupt/by-nobody"]

    "recv-cancel-as-interrupt"
    "The same for a wait for input."
    ["error/recv-interrupted-by-nobody" "interrupt/twice" "interrupt/by-nobody"]

    "shutdown-as-parent-finished"
    "A sub-agent that a shutdown stops can report that its parent finished."
    ["cause/parent-finished-for-shutdown"]

    "cancel-as-parent-finished"
    "A sub-agent stopped by a cancel of its ancestor can report that its parent finished."
    ["cause/parent-finished-for-cancel"]

    "shutdown-as-cancel"
    "A sub-agent of a model call or context update can report that it was cancelled, when a shutdown \
     or the end of its agent's parent stopped them all."
    ["cause/cancelled-by-shutdown" "cause/cancelled-by-parent-finished"
     "tool/answer-to-shutdown-as-cancel"]

    "stop-as-failure"
    "A model call or context update that a stop ends can fail with `Failed`, so the agent reports a \
     failure, and a service answers a request with it rather than leave the request to a resume."
    ["error/stop-reported-as-failure"]

    "reply-lost"
    "`Cx::reply` can succeed although the request it answers fails, as it timed out, its recipient \
     finished or its sender was cancelled at the same moment."
    ["reply-lost"]

    "same-ids"
    "A reply whose tool uses share an id is journaled. No resume with other instructions succeeds \
     after that."
    ["history/same-id/reply" "unresumable/same-id/reply" "request/same-id/reply"
     "sub-agent-outlives-call/same-id/reply"]

    "same-ids-compaction"
    "After such a reply, a context update that keeps it fails the agent."
    ["error/same-id/reply"]

    "same-ids-hide-a-call"
    "After such a reply, a resume takes one result for the answer to both calls."
    ["resumed-with-open-calls/same-id/reply" "open-calls/same-id/reply"]

    "seed"
    "A seed that is not a valid history is accepted, and the agent cannot be resumed."
    ["history/message-before-results/seed" "unresumable/message-before-results/seed"
     "request/message-before-results/seed" "open-calls/message-before-results/seed"
     "error/message-before-results/seed" "history/orphan-result/seed"
     "unresumable/orphan-result/seed" "request/orphan-result/seed" "open-calls/orphan-result/seed"
     "error/orphan-result/seed"]

    "push"
    "`Session::push` accepts a tool message with no result, or one that answers no call."
    ["history/orphan-result/push" "unresumable/orphan-result/push" "request/orphan-result/push"
     "open-calls/orphan-result/push" "error/orphan-result/push" "history/no-results/push"
     "unresumable/no-results/push" "request/no-results/push" "open-calls/no-results/push"
     "error/no-results/push"]

    "note"
    "An interrupt's note may hold a tool use, and the agent cannot be resumed."
    ["history/call-outside-assistant/note" "unresumable/call-outside-assistant/note"
     "request/call-outside-assistant/note" "open-calls/call-outside-assistant/note"
     "error/call-outside-assistant/note" "live-state/call-outside-assistant/note"]

    "reply-role"
    "A reply that middleware turned into a user message is journaled as the reply."
    ["history/reply-role/reply" "unresumable/reply-role/reply" "request/reply-role/reply"
     "open-calls/reply-role/reply" "error/reply-role/reply"]

    "stop-before-dispatch"
    "An agent whose policy is stopped, fails or panics between `call` and `dispatch` finishes with \
     its calls unanswered."
    ["open-calls/stopped" "open-calls/policy-returned" "open-calls/policy-panicked"]

    "dropped-step"
    "An agent whose policy drops a session call and returns finishes with calls unanswered."
    ["open-calls/session-call-dropped"]

    "dropped-step-token"
    "The token a tool or middleware handed out is not cancelled when the session call that ran it \
     is dropped, or its policy panics."
    ["token"]

    "dropped-spawn"
    "A spawn dropped while it journals leaves an agent open that nothing runs."
    ["left-open/spawn-dropped"]

    "dropped-spawn-in-tool"
    "The same when core drops the tool call that spawns."
    ["left-open/spawn-dropped-with-its-call"]

    "dropped-resume"
    "A resume dropped while it journals leaves the agent open. The write of a dropped spawn, \
     resume or abandon goes on while the next resume runs, so subscribers see the two out of order."
    ["left-open/resume-dropped" "concurrent-writes/dropped-start" "after-finish/dropped-start"
     "subscription/dropped-start" "live-state/dropped-start"]

    "failed-spawn"
    "A spawn or a resume whose append is kept and reported as failed leaves the agent open."
    ["left-open/spawn-failed" "left-open/resume-failed"]

    "model-call-after-failure"
    "After an append failed, `call` and `sample` still call the model."
    ["model-call-after-failure"]

    "hanging-recover"
    "A tool whose `recover` never returns keeps `shutdown` from returning."
    ["stuck/recovering" "left-running/recovering"]

    "resume-after-shutdown"
    "A resume after `shutdown` has returned can fail with `Journal` rather than `ShutDown`."
    ["start/shutdown-as-journal-error"]

    "model-call-unended"
    "A model call that is dropped with its session call, or whose middleware panics, is reported to \
     start and never to end."
    ["model-call-ends/dropped" "model-call-ends/panicked"]

    "tool-call-unended"
    "The same for a tool call that is dropped with its session call, or whose result could not be \
     journaled."
    ["tool-call-ends/dropped" "tool-call-ends/journal-failed"]

    "interrupt-lost"
    "An interrupt a session call reported is not journaled if the policy also waits for input."
    ["interrupt/lost"]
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
