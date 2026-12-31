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
  one by one), a scripted model, tools, some of whose calls must finish, and middleware; clients that spawn, message, interrupt,
  cancel, resume and shut down; faults; and a schedule. A seed generates one.
- A policy of moves can do other things while an operation of its session runs, such as wait for a
  delivery, record an event or interrupt itself, and drop the operation part way. A journal that
  takes its time over every append makes such writes wait for each other.
- It can also misuse core as a caller may: start something and stop polling it, poll it with
  another waker, panic or call back into the harness where core wakes a waker or drops a value,
  spawn into a reservation twice or from another harness, and drop a harness where nothing can be
  spawned.
- The scheduler (`src/sched.rs`) runs one thing at a time. It can suspend a poll part way, where the
  code clones or wakes a waker, spawns, sets a timer or allocates, and run other tasks before it
  goes on, so it reaches interleavings inside a `cancel()` as well as between polls. Time passes
  only when nothing can run. Polls that wait for each other's locks, or for their own, end the run,
  which is reported as `deadlock`.
- Every operation of the journal, the model, tools and `recover` has a name, such as `append a0 3`,
  and can fail, take long, hang, or have the process stop or someone stop the agent
  there. After a crash the program resumes from what the journal kept.
- The checks are in `src/check.rs` and `src/check/`, by whom the promise is made to. They read what
  was seen and the journal, so they hold for any implementation of core's API. Each violation has a
  kind, such as `left-open/spawn-dropped`.

Two modes make plans. Random seeds vary all of it at once. The scenarios (`scenarios/`) are small
programs, each run once for every way one operation can go wrong and once for every point at which
one poll can be suspended.

## What a run does not see

- Between two scheduling points a poll is atomic. Two threads that meet between two locks taken
  with no allocation, waker or spawn in between do not meet here, nor does anything that depends
  on the order in which one thread sees another's memory.
- The executor runs every task to its end, so nothing is seen of tasks an executor loses.
- Memory and stack use.
- What an event or an accessor holds, beyond what the checks compare: core's own tests cover the
  fields of `LiveAgent`, tool schemas, and refusals such as `Error::AlreadyJournaled`.

## Known bugs

`src/known.rs` lists the bugs core has: what each is, the kinds of violation it causes, and a plan
in `known/` that shows it. The test fails on a violation no listed bug explains, and on a listed bug
that no longer shows; when one is fixed, delete its entry and its plan.

An unknown violation is printed with a shrunk plan and its trace. To add it to the list, save the
plan in `known/`.
