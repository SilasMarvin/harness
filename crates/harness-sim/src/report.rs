//! One run in a process of its own, and what it showed.

use std::collections::BTreeMap;
use std::time::Duration;

use serde::Deserialize;
use serde::Serialize;

use crate::check::Violation;
use crate::isolate::Died;
use crate::isolate::isolated;
use crate::plan::Fault;
use crate::plan::Plan;
use crate::run::run;

/// The longest any run may take. One takes a few milliseconds.
const LIMIT: Duration = Duration::from_secs(20);

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Report {
    pub violations: Vec<Violation>,
    /// Scheduling points passed before the process first stopped.
    pub points: u64,
    /// Every operation that could go wrong, in order, and what did go wrong.
    pub operations: Vec<String>,
    pub fired: BTreeMap<String, Fault>,
    /// Everything seen, one line each, if asked for.
    pub trace: String,
}

impl Report {
    pub fn shows(&self, kind: &str) -> bool {
        self.violations.iter().any(|v| v.kind == kind)
    }
}

/// Runs `plan` in this process, where a debugger can follow it.
pub fn report_here(plan: &Plan, trace: bool) -> Report {
    std::panic::set_hook(Box::new(|_| {}));
    let run = run(plan);
    let (operations, fired) = run.world.with(|w| (w.operations.clone(), w.fired.clone()));
    let trace = if trace { run.world.trace() } else { String::new() };
    Report { violations: run.violations, points: run.points, operations, fired, trace }
}

/// Runs `plan` in a process of its own. A run that hangs or dies is reported as a violation:
/// nothing a program does through core's public API may do that.
pub fn report(plan: &Plan, trace: bool) -> Report {
    isolated(LIMIT, || report_here(plan, trace)).unwrap_or_else(|died| {
        let drops = plan.agents.iter().any(|agent| !agent.tools_dropped.is_empty());
        let kind = match died {
            Died::Hung if plan.polls_in_wakers() => "hung/inline",
            Died::Hung => "hung",
            Died::Ended(_) if drops => "died/tools-dropped",
            Died::Ended(_) => "died",
        };
        let detail = format!("the simulated process: {died:?}");
        Report { violations: vec![Violation { kind: kind.into(), detail }], ..Report::default() }
    })
}
