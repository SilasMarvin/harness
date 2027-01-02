//! Small programs, run in every way one thing can go wrong in them; see
//! [`variants`](crate::campaign::variants).

use crate::plan::Plan;

macro_rules! scenarios {
    ($($name:literal)*) => {
        &[$(($name, include_str!(concat!("../scenarios/", $name, ".json")))),*]
    };
}

type Plans = &'static [(&'static str, &'static str)];

const SCENARIOS: Plans = scenarios![
    "tools" "same-ids" "crash" "conversation" "sub-agents" "shutdown" "cancel" "steps"
    "dropped-step" "requests" "waiting" "layers" "compaction" "two-runtimes" "cycle" "interrupts"
    "deliveries" "invoked" "parked" "parked-stops" "interrupted-deliveries" "elsewhere" "drawn" "watching"
    "after-errors" "two-sub-agents" "asked-back" "asked-apart" "dropped-write" "invoked-apart"
    "delivery-of-another" "spawn-unpolled" "resume-unpolled" "abandon-unpolled"
    "dropped-outside-runtime" "waker-panics-at-spawn" "waker-panics-at-unreserve"
    "reservation-of-spawner" "reservation-of-ancestor" "reservation-after-failure"
    "reservation-elsewhere" "waker-calls-back" "error-calls-back" "journal-drop-panics"
    "journal-drop-panics-at-drop" "tool-drop-panics" "policy-drop-panics" "resume-again"
    "resume-on-finish" "test-agent" "spawn-after-call" "reservation-of-stopped" "repolled"
    "closed-reservation" "to-clients" "resume-after-failure" "abandon-and-resume" "abandon-dropped"
    "shutdown-during-load" "shutdown-during-spawn" "cancel-and-shutdown" "token-at-cancel"
    "interrupt-twice" "interrupt-delivery-twice" "interrupt-once-closed"
    "interrupt-after-dropped-step" "stream-left-open" "spawn-on-finish" "tools-drop-panic"
    "errors-of-others" "too-deep" "resume-twice-at-once" "compact-in-two-runtimes" "dropped-call"
    "step-beside-wait" "append-then-sample" "dropped-sample" "test-record" "dropped-parked"
    "failed-spawn" "failed-resume" "return-as-a-wait-reports" "dropped-parked-returns"
    "resume-of-a-failed-start-in-a-shutdown" "cancel-below-a-stop" "waker-joins-again"
    "request-held-past-the-finish" "request-of-a-finished-agent" "spawn-in-a-shutdown"
    "cancel-at-spawn" "cancel-as-calls-start" "tools-not-offered" "reasoning"
    "reasoning-over-a-parked-call" "call-ends-before-its-sub-agent" "reservation-in-a-shutdown"
    "resume-as-another-finishes" "close-between-starts" "close-in-another-runtime"
    "interrupt-after-dropped-sample" "request-before-a-note" "wait-seen-in-the-next-run"
    "refused-push-after-dropped-step" "resumes-around-a-failed-start" "resumes-at-once"
    "invoked-apart-asks" "test-agent-in-a-shutdown-elsewhere" "abandon-as-its-agent-finishes"
    "interrupt-answers-a-request" "interrupt-again-before-it-is-told" "waits-beside-a-dropped-step"
    "wait-outlives-a-dropped-step" "interrupt-as-a-step-is-dropped" "interrupts-beside-a-wait"
    "note-beside-checkpoints" "test-agent-as-the-harness-drops" "shutdown-as-calls-return"
    "interrupt-of-what-was-reserved-for" "interrupt-for-a-later-delivery"
    "request-answered-unpolled" "shutdown-as-a-calls-sub-agent-ends"
    "interrupt-for-a-delivery-in-a-closed-inbox" "interrupt-after-a-failed-write"
    "wait-beside-a-service" "request-reaches-a-dropped-resume" "cancel-overlaps-a-resume"
    "interrupt-of-another-runtimes-delivery" "wait-as-another-takes" "must-finish"
    "must-finish-inside" "must-finish-in-a-shutdown" "resumed-sub-agent" "resumed-by-a-later-call"
    "call-agent" "call-agents-at-once" "sub-agent-lost-to-the-journal"
    "interrupt-again-as-its-work-rests" "token-outlives-its-call"
    "interrupt-of-a-failed-start"
];

/// Programs that do too much to be run in every way: one with a history of thousands of messages,
/// and one with many tasks that wait for calls nothing ends.
const LONG: Plans = scenarios!["long/history" "long/waits"];

/// Each scenario and its name.
pub fn scenarios() -> impl Iterator<Item = (&'static str, Plan)> {
    read(SCENARIOS)
}

/// Each program that is run once, as it is, and its name.
pub fn long() -> impl Iterator<Item = (&'static str, Plan)> {
    read(LONG)
}

fn read(plans: Plans) -> impl Iterator<Item = (&'static str, Plan)> {
    plans.iter().map(|(name, plan)| (*name, serde_json::from_str(plan).expect("a plan")))
}
