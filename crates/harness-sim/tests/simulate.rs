//! Runs the simulator's fixed seeds and scenarios against core.

#![cfg(target_os = "linux")]

use std::process::Command;

/// The simulator forks a process for each run, so it runs in one that has no other thread.
#[test]
fn every_violation_is_a_known_bug_and_every_known_bug_still_shows() {
    let cores = std::thread::available_parallelism().map_or(1, usize::from);
    let output = Command::new(env!("CARGO_BIN_EXE_harness-sim"))
        .arg("check")
        .env("JOBS", cores.min(8).to_string())
        .output()
        .expect("the simulator starts");
    let said = String::from_utf8_lossy(&output.stdout);
    let failed = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{said}\n{failed}");
}
