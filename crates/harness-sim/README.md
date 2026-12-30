# harness-sim

A deterministic simulator for harness-core. One run is a small program of agents, clients and
faults on a scheduler and a clock of its own; at its end, everything seen is checked against what
core promises. A run is decided by its plan, and a plan by its seed, so a failure replays exactly.
It runs on Linux only.

```sh
cargo run --release -p harness-sim -- fuzz 600    # fresh seeds for ten minutes, on every core
cargo run --release -p harness-sim -- replay 1215 # one run's trace, and what it broke
cargo run --release -p harness-sim                # the other commands
cargo test -p harness-sim                         # fixed seeds and scenarios
```

Some scheduling points are allocations, so a seed or a plan replays exactly only in the same build:
a debug and a release build of one commit can differ.

## What a run does

- A plan (`src/plan.rs`) has agents, each with a policy (those of harness-policies, or moves made
  one by one), a scripted model, tools and middleware; clients that spawn, message, interrupt,
  cancel, resume and shut down; faults; and a schedule. A seed generates one.
- The scheduler (`src/sched.rs`) runs one thing at a time. It can suspend a poll part way, where the
  code clones or wakes a waker, spawns, sets a timer or allocates, and run other tasks before it
  goes on, so it reaches interleavings inside a `cancel()` as well as between polls. Time passes
  only when nothing can run.
- Every operation of the journal, the model, tools and `recover` has a name, such as `append a0 3`,
  and can fail, half fail, take long, hang, or have the process stop or someone stop the agent
  there. After a crash the program resumes from what the journal kept.
- The checks are in `src/check.rs` and `src/check/`, by whom the promise is made to. They read what
  was seen and the journal, so they hold for any implementation of core's API. Each violation has a
  kind, such as `left-open/spawn-dropped`.

Two modes make plans. Random seeds vary all of it at once. The scenarios (`scenarios/`) are small
programs, each run once for every way one operation can go wrong and once for every point at which
one poll can be suspended.

## Known bugs

`src/known.rs` lists the bugs core has: what each is, the kinds of violation it causes, and a plan
in `known/` that shows it. The test fails on a violation no listed bug explains, and on a listed bug
that no longer shows; when one is fixed, delete its entry and its plan.

An unknown violation is printed with a shrunk plan and its trace. To add it to the list, save the
plan in `known/`.
