//! Makes a plan smaller while it still breaks the same promise.
//!
//! It edits the plan's JSON: it drops an element of a list or a field that has a default, puts a
//! nested list of acts in its parent's place, and zeroes numbers. An edit that leaves no valid plan
//! is skipped.

use std::time::Duration;
use std::time::Instant;

use serde_json::Value;

use crate::plan::Faults;
use crate::plan::Plan;
use crate::report::Report;
use crate::report::report;
use crate::sched::Schedule;

/// Schedules tried for each smaller plan, when the first breaks nothing: an edit moves every later
/// scheduling choice.
const SCHEDULES: u64 = 6;

/// The smallest plan found within `limit` that has a violation of `kind`, as `plan` does.
pub fn shrink(plan: &Plan, kind: &str, limit: Duration) -> Plan {
    let until = Instant::now() + limit;
    let shows = |plan: &Plan| report(plan, false).shows(kind);
    let mut best = plan.clone();
    let Report { fired, .. } = report(plan, false);
    let listed = Plan { faults: Faults::Listed(fired), ..plan.clone() };
    if shows(&listed) {
        best = listed;
    }
    loop {
        let before = best.clone();
        if let Some(simpler) = simpler_schedule(&best, until, &shows) {
            best = simpler;
        }
        while let Some(smaller) = smaller(&best, until, &shows) {
            best = smaller;
        }
        if best == before || Instant::now() > until {
            return best;
        }
    }
}

/// `plan` with no preemption, or else with one.
fn simpler_schedule(plan: &Plan, until: Instant, shows: &impl Fn(&Plan) -> bool) -> Option<Plan> {
    let with = |schedule| Plan { schedule, ..plan.clone() };
    let schedule = &plan.schedule;
    if *schedule == Schedule::fifo() {
        return None;
    }
    let fifo = with(Schedule::fifo());
    if shows(&fifo) {
        return Some(fifo);
    }
    if !schedule.preempts() || !schedule.at.is_empty() {
        return None;
    }
    for seed in 0..SCHEDULES {
        let calm = Schedule { seed, preempt: 0.0, preempt_hot: 0.0, ..schedule.clone() };
        if shows(&with(calm.clone())) {
            return Some(with(calm));
        }
    }
    let points = report(&fifo, false).points;
    (0..points)
        .take_while(|_| Instant::now() < until)
        .map(|at| with(Schedule { at: vec![at], ..Schedule::fifo() }))
        .find(shows)
}

/// The first smaller plan that still shows the violation.
fn smaller(plan: &Plan, until: Instant, shows: &impl Fn(&Plan) -> bool) -> Option<Plan> {
    let mut whole = serde_json::to_value(plan).expect("a plan is plain data");
    whole.as_object_mut().expect("a plan is an object").remove("schedule");
    let mut edits = Vec::new();
    edit(&whole, &mut |edited| edits.push(edited));
    // The largest cuts first.
    edits.sort_by_cached_key(|edited| edited.to_string().len());
    let schedule = serde_json::to_value(&plan.schedule).expect("a schedule is plain data");
    for mut edited in edits {
        if Instant::now() > until {
            return None;
        }
        edited["schedule"] = schedule.clone();
        let Ok(candidate) = serde_json::from_value::<Plan>(edited) else { continue };
        if candidate == *plan || !candidate.is_valid() {
            continue;
        }
        if shows(&candidate) {
            return Some(candidate);
        }
        for candidate in reschedule(&candidate, plan) {
            if shows(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

/// `candidate`, an edit of `plan`, under other schedules of the same sort.
fn reschedule(candidate: &Plan, plan: &Plan) -> Vec<Plan> {
    let with = |schedule| Plan { schedule, ..candidate.clone() };
    let schedule = &plan.schedule;
    if *schedule == Schedule::fifo() {
        return Vec::new();
    }
    if let [at] = schedule.at[..] {
        // The edit removed some points before it.
        let near = (1..200).filter_map(|back| at.checked_sub(back));
        return near.map(|at| with(Schedule { at: vec![at], ..schedule.clone() })).collect();
    }
    (0..SCHEDULES).map(|seed| with(Schedule { seed, ..schedule.clone() })).collect()
}

/// Calls `found` with every edit of `value`.
fn edit(value: &Value, found: &mut dyn FnMut(Value)) {
    match value {
        Value::Array(items) => {
            for i in 0..items.len() {
                let mut without = items.clone();
                let item = without.remove(i);
                found(Value::Array(without.clone()));
                let nested = item
                    .as_object()
                    .filter(|o| o.len() == 1)
                    .and_then(|o| o.values().next().and_then(Value::as_array));
                if let Some(nested) = nested {
                    without.splice(i..i, nested.iter().cloned());
                    found(Value::Array(without));
                }
                edit(&item, &mut |edited| {
                    let mut items = items.clone();
                    items[i] = edited;
                    found(Value::Array(items));
                });
            }
            if items.len() > 3 {
                let (left, right) = items.split_at(items.len() / 2);
                found(Value::Array(left.to_vec()));
                found(Value::Array(right.to_vec()));
            }
        }
        Value::Object(fields) => {
            for (name, field) in fields {
                let mut without = fields.clone();
                without.remove(name);
                found(Value::Object(without));
                edit(field, &mut |edited| {
                    let mut fields = fields.clone();
                    fields.insert(name.clone(), edited);
                    found(Value::Object(fields));
                });
            }
        }
        Value::Number(n) if n.as_f64() != Some(0.0) => found(0.into()),
        Value::Bool(true) => found(Value::Bool(false)),
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {}
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn an_edit_drops_zeroes_or_unwraps_one_thing() {
        let mut edits = Vec::new();
        edit(&json!({"acts": [{"Invoke": ["Fail"]}, 7]}), &mut |edited| edits.push(edited));
        for expected in [
            json!({}),
            json!({"acts": [7]}),
            json!({"acts": ["Fail", 7]}),
            json!({"acts": [{"Invoke": []}, 7]}),
            json!({"acts": [{"Invoke": ["Fail"]}]}),
            json!({"acts": [{"Invoke": ["Fail"]}, 0]}),
        ] {
            assert!(edits.contains(&expected), "{expected} is not among {edits:?}");
        }
    }
}
