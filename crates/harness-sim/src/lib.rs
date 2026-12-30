//! A deterministic simulator for `harness-core`: seeded runs of whole programs of agents, with
//! faults, crashes and preemption, each checked against what core promises. See `README.md`.

#![cfg(target_os = "linux")]

mod lane;
mod rng;
mod sched;
