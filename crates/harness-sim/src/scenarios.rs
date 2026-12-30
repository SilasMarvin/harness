//! Small programs, run in every way one thing can go wrong in them; see
//! [`variants`](crate::campaign::variants).

use crate::plan::Plan;

macro_rules! scenarios {
    ($($name:literal)*) => {
        &[$(($name, include_str!(concat!("../scenarios/", $name, ".json")))),*]
    };
}

const SCENARIOS: &[(&str, &str)] = scenarios!["tools" "same-ids" "crash" "conversation" "sub-agents" "shutdown" "cancel" "steps"
               "dropped-step" "requests" "waiting" "layers" "compaction" "two-runtimes" "cycle"
               "interrupts" "deliveries" "invoked" "parked" "parked-stops"
               "interrupted-deliveries" "elsewhere"];

/// Each scenario and its name.
pub fn scenarios() -> impl Iterator<Item = (&'static str, Plan)> {
    SCENARIOS.iter().map(|(name, plan)| (*name, serde_json::from_str(plan).expect("a plan")))
}
