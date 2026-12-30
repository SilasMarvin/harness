# Proofs about harness-kernel

[Aeneas](https://github.com/AeneasVerif/aeneas) translates `crates/harness-kernel` to Lean, and the
proofs here are about that translation. They cover the history rules, `rules.rs` and `ids.rs`: which
entries may follow which, and what a journal replays to. They also cover the state machine, `step`,
for any inputs in any order.

```sh
mise run prove            # check that the translation is current, and the proofs
mise run prove --update   # after a change to the kernel: rewrite the translation, then check
```

## What is proved

### The history rules

The rules are stated in [`History/Rules.lean`](History/Rules.lean), over plain lists and numbers and
without reference to the code. [`History/Theorems.lean`](History/Theorems.lean) relates them to the
translated functions, for every history that `new`, `restore` and `apply` can give and for inputs of
any size a `Vec` can hold.

| | Theorems |
|---|---|
| `check`, `apply`, `restore` and `replay` return: no panic, overflow or endless loop | `check_total`, `apply_total`, `restore_total`, `replay_total` |
| They accept exactly what the rules allow; a refused entry changes nothing | `check_exact`, `apply_exact`, `applyAll_exact`, `restore_exact`, `refused` |
| The fields of `History` are what their docs say | `open_means`, `parked_means`, `turns_means`, `is_empty_means`, `ends_in_reply_means`, `is_interrupted_means` |
| Replaying a legal journal, whole or from its newest checkpoint, gives the state that wrote it | `replay_legal`, `replay_legal_suffix` |
| What precedes the newest checkpoint does not affect a resume | `replay_ignores_before` |
| Which journals `replay` accepts, and which entry it names when it refuses | `replay_exact_without`, `replay_exact`, `replay_accepts_an_end`, `replay_refuses_at`, `replay_refuses_from` |
| A checkpoint of the same history under new instructions is accepted where no call is open, and changes nothing about the journal, whatever follows | `instructed_accepted`, `instructed_replays` |
| A tool use has at most one result, and only tool messages come between | `one_result`, `result_has_use`, `only_tools_between` |
| A model reply never follows an open call | `reply_after_answers` |

The code has one size limit: a turn past `u32::MAX` is refused, which the rules state as `maxTurns`.

What the theorems do not say:

- `replay` reads nothing before the newest checkpoint, so it accepts a journal whose earlier entries
  are illegal, or whose newest checkpoint does not carry on the turn count, the reply or the
  interrupt that they imply.
- The rules do not look at an interrupt's `note`, nor at where `Spawned` and `Finished` come.
- Which `Rule` a refused entry is reported with is not related to that rule's docs.

### The state machine

[`Machine/Theorems.lean`](Machine/Theorems.lean) states the theorems about runs. A run starts from
`State::new` and gives `step` any inputs whatsoever, one after the other. The theorems name only the
inputs given and the effects returned, which [`Machine/Io.lean`](Machine/Io.lean) and
[`Machine/Trace.lean`](Machine/Trace.lean) describe over plain lists and numbers, and what the
kernel asks of the driver, which is in [`Machine/Asks.lean`](Machine/Asks.lean), what of that was
answered, which is in [`Machine/Outstanding.lean`](Machine/Outstanding.lean), of interrupts, which
is in [`Machine/Interrupts.lean`](Machine/Interrupts.lean), of dropped dispatches and calls to the
model, which is in [`Machine/Drops.lean`](Machine/Drops.lean), when an operation begins and what it
does, which is in [`Machine/Turns.lean`](Machine/Turns.lean), what its reply says and when that was
decided, which is in [`Machine/Verdicts.lean`](Machine/Verdicts.lean), which entries do what was
asked for, which is in [`Machine/Enacts.lean`](Machine/Enacts.lean), and how an agent ends, which is
in [`Machine/Endings.lean`](Machine/Endings.lean).

| | Theorems |
|---|---|
| `State::new` and `step` return: no panic, overflow or endless loop | `new_total`, `step_total` |
| Whatever `step` hands to the journal may follow what is durable by then, and `State::history` is what `replay` gives for the journal | `writes_legal` |
| So the journal is legal, unless the agent resumed one that is not | `spawned_legal`, `resumed_legal` |
| At most one write is unacknowledged. After a failed one only the finish is written, after the finish nothing. `Finished` is the last entry of its write | `writes_orderly` |
| The first `Stop` is the one that is recorded, unless the finish was due by then, and `Finished` names it. Without a failed write, the calls left open are parked, and the agent keeps parked calls and was at most shut down | `stop_recorded`, `finish_closes` |
| No ticket is answered twice, and once the agent is over each one it took is answered | `one_reply` |
| An interrupt answered `Reported` is in the write acknowledged right before, with an answer to every open call, and is reported once | `interrupt_reported` |
| When the write of a report is acknowledged as durable, the same step answers the interrupt `Reported` | `report_answered` |
| An operation is told `Interrupted` only once the report of an interrupt is durable: of the one that cut it, or else of the one acknowledged just now | `interrupted_learns` |
| From the time an interrupt is accepted until somebody is told of it, no second one is, but for one of a delivery taken since | `one_interrupt` |
| An accepted interrupt is answered `Reported`. It is answered `Ignored` only if the policy returned, a stop was recorded, a write failed, or the policy came to rest with the inbox open | `interrupt_answered` |
| On a closed inbox a wait for input is told of an accepted interrupt. It is told `Ready` or `Closed` only while something else reports it, an operation in progress or the rest of a step or another wait, or once the report is queued | `wait_answered` |
| A call is started when the durable journal leaves it open, and while it does not run | `call_starts` |
| A result written for a call is what it returned after `StartCall`, or the kernel's own, or in a message the agent pushed or was seeded with, and the call does not run then. The journal holds at most one for each tool use | `call_results` |
| The calls that run at any time are of one dispatch, and no more than its `max`, or one if that is 0. Parked calls count. They start in the order of their tool uses, with none left out and none twice | `calls_limited`, `calls_in_order` |
| Each call that is open when an unanswered dispatch is dropped, or the policy returns from one, is answered by an entry that follows: by the time the agent finishes, and once the driver has answered all it was asked for. A failed write and a shutdown are the exceptions | `dropped_answers` |
| Each call that the reply of a dropped call to the model asks for is answered by an entry that follows the reply, by the same two times. The call may be a step's, and the driver may drop it or the policy return from it: before the reply is written, while it is, or once it is durable and no other operation came after it, as while a step waits for its dispatch. A failed write is the only exception | `dropped_reply_answers` |
| Deliveries are numbered from 1 as they are queued and are taken in that order, each once. `Ready` is said only while one is there to take | `deliveries_in_order` |
| Once the driver has answered all it was asked for and the policy has returned, the agent never wrote anything or is over. While the policy runs, only one that waits for input and interrupts not yet reported lack an answer, and after a stop none | `nothing_stalls` |
| No wakeup is lost. A `Receive` without an answer waits on an open inbox, and all that was queued was taken, or it is a `Ready` that is to be told of an accepted interrupt, and the driver still owes something | `no_lost_wakeup` |
| After a stop or a failed write no chain and no call starts | `nothing_starts` |
| After a stop or a failed write every chain and call that runs has been told to stop, and so has every call of a dropped dispatch and of a policy that has returned. The same holds while an accepted interrupt has no answer. Each is told once, while it runs, with the cause that is recorded if one is | `told_to_stop`, `interrupt_stops`, `dropped_told`, `told_once` |
| After a stop the kernel asks for a bounded number of things: at most 26 for each input before it, one for each call that runs, and one for each operation or record that is requested later | `asks_bounded` |
| A stopped agent ends. While something it asked for is outstanding, some input answers it. The driver can give no more such answers than it was asked for things before the stop and `asks_bounded` allows after it. Once nothing is outstanding and the policy has returned or never ran, an agent that wrote anything is over | `stopped_ends` |
| Operations run one at a time, in the order in which the policy began them, but for samples, which may run together. Once an operation shows that it has begun, by its chain, a call, a write of its messages or its reply, each one before it was answered, and nothing more is done for that one. Only the usage of a sample may be recorded later | `one_at_a_time` |
| The calls of a dropped dispatch, and those that the reply of a dropped call to the model asks for, are answered before an operation begins that was asked for later: the answer is durable by then. A failed write is the exception, and for a dispatch a shutdown, which leaves parked calls open | `dropped_answers_first`, `dropped_reply_answers_first` |
| The reply to an operation names the first of these that applied when its end was decided: the stop, the interrupt, its own result. That is when its chain ended, when its calls had and what they returned was durable, or when its turn came if it started nothing. What comes later changes the reply only if it is a failed write: then the reply is `Journal`. A push, a checkpoint and a dispatch that finds no call open in the journal when its turn comes are never told of a stop or an interrupt: they always get their own result. A dispatch whose turn comes after the stop, with calls open, starts none and is told `Stopped`. `Dropped` is said once the policy dropped the operation or returned, `Closed` if the operation is refused as it is asked for, or the policy returned | `reply_names` |
| `Completed` is said only of what is done. Right before it, in the same step, the journal acknowledged as durable the write that holds it: the spawn or the resume with its seed, the messages of a push, the checkpoint, the reply of a call to the model or of a step, the record of a sample or of usage, that a call is parked or no longer is. It is said without a write in four cases only: an empty push, a chain for the context that changed nothing, a dispatch once no call is open in the durable journal, and a call that was parked when it started | `completed_durable` |
| When `Finished` is written, all else has ended: the policy returned, the kernel asked the children to close after that, and they closed, and no chain and no call runs. If the journal failed the write of the spawn, no policy ran, and `Finished` follows that | `finished_last` |
| `Over` says `journaled` once `Finished` is durable. It is said without only if the journal refused the spawn, failed the finish, failed or refused the resume, or if a resume was stopped before anything was written | `over_finished` |

The hypotheses of `stopped_ends` are the driver's part: that it goes on answering, and that the
policy returns. The kernel cannot make either happen. An answer to a write is `Written`, to a chain
`ContextEnded`, `ModelEnded` or `Drop`, to a call `CallEnded`, to a recovery `Recovered`, and to
closing the children `ChildrenClosed`. The bound is far above what a run needs. An agent that is
stopped before it is started stays as it is, and refuses to start.

The code has one more limit here: a list holds at most `usize::MAX` items. The theorems are about
runs whose inputs are together no larger than a 32nd of that. The size counts each input, each
message and journal entry in one, and each call that these ask for. On a 64-bit machine no driver
reaches it.

What the theorems do not say, of what the kernel's
[README](../crates/harness-kernel/README.md) promises:

- That a dropped push, checkpoint or model reply takes effect if its write was already asked for,
  and that writes are made in the order they were asked for.
- That `Dropped`, and the answers a stop or the return of the policy gives, come at once, and that
  the return drops the operations that have not begun.
- Which deliveries the work in progress serves, when the agent rests, and when a wait is rightly
  told `Closed`. Why an interrupt that was never accepted is `Ignored`, and that another is accepted
  once somebody was told of the last.
- That parked calls do stay open in the two cases the README lists, and which cause `CloseChildren`
  carries.
- That a failed resume is in the journal whole or not at all, and that what is refused as `Invalid`
  breaks the rule, at the position, that the error names.

`reply_names` is weaker than its row where an operation was dropped. A dropped operation counts as
answered, though its calls may still be stopping. So a dispatch behind it may be said to have found
a call open that is answered before the dispatch begins, and `FoundNone` allows that answer to be
written.

## What is assumed

- Lean's kernel is sound, with its three standard axioms: `propext`, `Classical.choice` and
  `Quot.sound`. [`Check.lean`](Check.lean) fails if anything here uses another, `sorry` included.
- Charon and Aeneas translate the crate faithfully, and Aeneas's Lean library describes the parts of
  the Rust standard library the kernel uses, such as `Vec::push`. Allocation always succeeds.
- The compiler that builds the crate agrees with the nightly that Charon reads it with.
- Mathlib's prebuilt files match their sources. The proofs do not use Mathlib, but Aeneas's library
  does.
- The derived impls that [`charon-exclude`](charon-exclude) names, which Aeneas does not accept, are
  left out of the translation. The kernel's logic does not use them.
- The driver gives the kernel the messages that are really journaled, whole and in order, and equal
  ids for equal tool-use strings only.
- It journals what the kernel hands out, and one entry of its own: when a resume brings other
  instructions, a checkpoint of the history under them. It writes that where the history has messages
  and no open call, with the messages of the journal up to there, and the turns, the reply and the
  interrupt that `History` gives. `Instructed` in [`History/Theorems.lean`](History/Theorems.lean)
  says this exactly, and `instructed_replays` that the theorems about the journal then hold with the
  entry as they do without.

## Layout

| | |
|---|---|
| `Generated/` | What Aeneas writes. Never edited by hand |
| `History/Rules.lean` | The rules |
| `History/View.lean` | How a value of the translated types reads as one of the rules' |
| `History/Theorems.lean`, `History/Consequences.lean` | The theorems about the code, and what the rules alone imply |
| `History/Instruct.lean` | A history under new instructions, and why the rules allow a checkpoint of it |
| `History/Examples.lean` | Small legal and illegal journals, to check the rules by |
| `History/Model.lean`, `History/Exact.lean` | The kernel's history over plain lists, and the proof that it keeps the rules |
| `History/Loops.lean`, `History/Refine.lean`, `History/Replay.lean` | The proof that each translated function returns what the model does |
| `Machine/Io.lean`, `Machine/Trace.lean`, `Machine/Asks.lean`, `Machine/Outstanding.lean`, `Machine/Interrupts.lean`, `Machine/Drops.lean`, `Machine/Turns.lean`, `Machine/Verdicts.lean`, `Machine/Enacts.lean`, `Machine/Endings.lean` | The inputs and effects of a run, and what a log of them says |
| `Machine/View.lean` | How a value of the translated types reads as one of the model's |
| `Machine/Theorems.lean` | The theorems about the code |
| `Machine/Model.lean` | The state machine over plain lists, with a log of what passed |
| `Machine/Act.lean`, `Machine/Walk/` | The small actions a step is made of, and the proof that each step is a sequence of them |
| `Machine/Sound.lean`, `Machine/Keep/` | The invariant of the model, and the proof that each action keeps it |
| `Machine/Quiet.lean`, `Machine/Journal.lean` | What an action does to the journal |
| `Machine/Order.lean`, `Machine/Apart.lean` | The order in which the calls of a dispatch start, and why no two of what the state holds have a ticket in common |
| `Machine/Shape.lean`, `Machine/Legal.lean`, `Machine/Queued.lean` | What the writes that wait hold, and why they are legal one after the other |
| `Machine/Good.lean`, `Machine/Run.lean` | The invariants together, and induction over the actions of a step |
| `Machine/Drained.lean`, `Machine/Writes.lean` | When the kernel writes |
| `Machine/Stops.lean`, `Machine/Finishes.lean` | What becomes of a stop, and what the finish says |
| `Machine/Owed.lean`, `Machine/Answers.lean` | The tickets the kernel has yet to answer, and why each is answered once |
| `Machine/Reports.lean` | The interrupts the kernel has yet to report, and what is written with a report |
| `Machine/Prompt.lean` | Why an interrupt is answered as soon as its report is durable |
| `Machine/Calls.lean` | Which calls run, and where their results come from |
| `Machine/Limit.lean` | How many calls run at a time, and in which order they start |
| `Machine/Deliveries.lean` | How deliveries are numbered and taken |
| `Machine/Settled.lean`, `Machine/Chains.lean`, `Machine/Due.lean`, `Machine/Rests.lean` | What a step leaves waiting, and why the driver was asked for each of these |
| `Machine/Starts.lean` | Why nothing starts after a stop or a failed write |
| `Machine/Told.lean`, `Machine/Aborts.lean`, `Machine/Tells.lean` | Why what runs is told to stop, and once |
| `Machine/Heard.lean`, `Machine/Hears.lean`, `Machine/Dropped.lean` | What the log says of what runs, was told to stop or was dropped |
| `Machine/Winds.lean`, `Machine/Ends.lean` | How much the kernel may still ask for after a stop |
| `Machine/Over.lean` | Why the driver can answer whatever is outstanding, and no more often than it was asked |
| `Machine/Load.lean`, `Machine/Known.lean`, `Machine/Size.lean`, `Machine/Room.lean` | How long the lists of a state can get |
| `Machine/Accepted.lean`, `Machine/Cuts.lean`, `Machine/Learns.lean` | Which interrupts were accepted, what each cut, and who is told of it |
| `Machine/Ledger.lean`, `Machine/Window.lean` | What a step keeps of that, and that one interrupt is accepted at a time |
| `Machine/Placed.lean`, `Machine/Excused.lean`, `Machine/Ignored.lean` | Which input brought each ticket that the state holds, and why an accepted interrupt is answered `Ignored` |
| `Machine/Landed.lean`, `Machine/Unreported.lean` | Why the policy is between the two operations of a step, and what a wait for input is told while an interrupt is accepted |
| `Machine/Wakes.lean` | Why a wait has no answer yet |
| `Machine/Coming.lean`, `Machine/Abandoned.lean`, `Machine/Cleared.lean` | What is durable or will be, and why it answers the calls of a dropped dispatch |
| `Machine/Stages.lean`, `Machine/Replied.lean`, `Machine/Carried.lean` | What becomes of the calls that a reply asks for, and why they are answered if the call to the model was dropped |
| `Machine/Samples.lean`, `Machine/Concerns.lean` | Which operations the state and the effects are about |
| `Machine/Activates.lean`, `Machine/Drives.lean` | When the turn of an operation comes, and what each action does to those there are |
| `Machine/Sequence.lean` | Why operations run one after the other |
| `Machine/Before.lean` | Why the calls of a dropped operation are answered before the next one begins |
| `Machine/Speaks.lean`, `Machine/Reasons.lean`, `Machine/Reasoning.lean`, `Machine/Concluding.lean` | Which replies an action gives or puts off, and why each says what applied when it was decided |
| `Machine/Passing.lean`, `Machine/Finding.lean`, `Machine/Founded.lean` | Which dispatches found a call open when their turn came |
| `Machine/Paying.lean`, `Machine/Parking.lean`, `Machine/Paid.lean`, `Machine/Settling.lean` | What each write is for, and why what is told to be done is durable |
| `Machine/Ended.lean` | Why the finish is written last, and why the agent is over |
| `Machine/Refine/` | The proof that each translated function returns what the model does |
| `Check.lean` | The exported theorems, and the check of what they rest on |

A change to the Rust code that keeps its behaviour needs changes in the files named `Refine` and in
`Replay` only. To prove more about `step`, show that every action in `Act.lean` keeps it, and carry
it over to the code with `Run.model`.

The tools' versions and checksums are in [`mise/tasks/prove`](../mise/tasks/prove). To move to a new
Aeneas release, change them there, take `lean-toolchain` and the Mathlib revision from the release's
`backends/lean`, and run `mise run prove --update`. After `prove` has run once, an editor with the
Lean extension works in this directory.
