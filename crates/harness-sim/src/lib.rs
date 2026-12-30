//! A deterministic simulator for `harness-core`: seeded runs of whole programs of agents, with
//! faults, crashes and preemption, each checked against what core promises. See `README.md`.

#![cfg(target_os = "linux")]

mod act;
mod agent;
mod campaign;
mod check;
mod command;
mod isolate;
mod journal;
mod known;
mod lane;
mod plan;
mod policy;
mod report;
mod rng;
mod rules;
mod run;
mod scenarios;
mod sched;
mod shrink;
mod world;

pub use command::main;
