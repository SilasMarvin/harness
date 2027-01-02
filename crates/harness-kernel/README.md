# harness-kernel

One LLM agent as a synchronous state machine: which messages may follow which, and what happens
when, whatever order the world reports things in. It is internal to `harness-core`, which drives
it, and its API is not stable.

It has no dependencies and performs no IO. It knows no clock, task, string or message body: a
message is its role, the ids of its tool uses and the ids its results answer.

## Driving it

Hold one `State` per agent in a mutex. To tell it something, lock, call `step`, and carry out the
effects in order before unlocking. Carrying out an effect must not wait or step the same agent
again: hand a write to a writer task, start a tool call as a task, answer a ticket through a
channel, stop something by its token. `tests/driver/agent.rs` is a complete driver.

Every request carries a ticket, a number greater than all before it, and gets exactly one
`Effect::Reply`. When a future that waits for one is dropped before it has returned the reply, it
sends `Input::Drop`.

| To implement | The driver |
|---|---|
| Spawn | sends `Spawn` from a task the runtime owns, and starts the policy on the reply |
| Resume | reads the journal and sends `Resume`; answers each `Recover` once the tool has recovered or given up; appends the first `Write` as a claim, see below |
| `push` | sends `Begin` and awaits the reply |
| `checkpoint_context` | sends `Begin` with an empty push until one is answered at once, so that nothing is changing the history, then in the same lock compares the history with the one the policy saw and sends `Begin` with the checkpoint |
| `build_request`, `call`, `sample` | sends `Begin`; on `Run`, runs the middleware chain in the same future until it ends or `Abort` stops it; sends `ContextEnded` or `ModelEnded` and awaits the reply |
| `dispatch` | sends `Begin` and awaits the reply, while each `StartCall` runs as a task and ends with `CallEnded` |
| `step` | does what `call` does, but with `Step`, then in the same poll what `dispatch` does |
| `recv` | sends `Receive` with `Ready`, awaits the reply, then sends `Take` in the same poll |
| `try_recv` | sends `Receive` with `Take`, which replies at once |
| `wait_for_delivery` | sends `Receive` with `Ready` for the policy, with `Peek` for a tool |
| `record` | sends `Record` and awaits the reply |
| `parked` | sends `Park`, awaits the reply, awaits what it guards, sends `Unpark` and awaits the reply; if dropped in between, sends `Unpark` |
| A handle's `send`, `close_inbox`, `cancel`, `interrupt` | sends `Deliver`, `CloseInbox`, `Stop`, `Interrupt` or `InterruptDelivery`; an interrupt that is `Ignored` asks `interrupt_of` and `reporting` whose report it is to wait for |
| `join` | waits for `Over` |
| The policy's end | sends `Returned`, also after a panic |
| Sub-agents | stops them on `Stopped`, `Abort`, `AbortCall` and `CloseChildren`, each with the cause given; ends a call only after its sub-agents, and answers `CloseChildren` only after all of them |

A resume is one write: the spawn, the recovered results and the seed. Its spawn is a claim on the
agent. The driver gives it the sequence number of the last record it read, and the journal refuses
it, appending nothing, if the agent's newest record is by then another. The check and the append are
one step for the journal, as they are for the spawn of a new agent, which the journal refuses if it
holds any record of the agent. The driver answers either refusal with `Written::Refused`. The kernel
cannot tell whether the number was given: without it, two resumes of one agent both run.

What stays with the driver is what the kernel cannot see: that every `Write` reaches the journal
whole or not at all, and in order, that whatever it is told to stop ends, that ids are unique among
agents and to one runtime, and the replies to requests between agents.

## What always holds

The history:

- Every write is checked against the history it will follow, by the rules `History::check` states,
  before the journal sees it. Seeds, notes, replies, checkpoints and resumed journals obey the same
  ones. What a resumed journal says about notes is not checked: an `Interrupted` entry may claim one
  where the message before it is none. Nothing in the history depends on it.
- `State::history` is what `replay` gives for the agent's durable entries, whether from the first
  or from the newest checkpoint. It changes only when a write becomes durable.
- A call gets one result. It is given a result it did not return only once it has ended.

Writes:

- At most one is unacknowledged, and they are made in the order they were asked for.
- A failed one may be durable nevertheless, and then whole. After it, nothing is written but the
  finish, and nothing at all if it was that of a resume: another runtime may by then run the agent.
- After a refused spawn nothing is written, and after a finish nothing is.
- A reply that says something is done comes after the write that makes it durable.

Operations:

- One runs at a time, in the order of their `Begin`, but for samples, which run together.
- When several things end an operation, its reply names the first of these that applied when its
  end was decided: the stop, the interrupt, its own result. That is when its chain has ended, when
  its calls have and what they returned is durable, or, if it had started neither, when its turn
  comes. What comes after does not change the reply, though its last write still waits or is in
  flight, except for a failed journal: an operation that is not answered by then names that.
- Neither a stop nor an interrupt ends a push, a checkpoint, or a dispatch that finds no call open.
- An operation that the policy drops is answered `Dropped` at once, whatever else ended it. The
  return of the policy does the same, but answers `Closed` to one that waits for the report of an
  interrupt.
- When a dispatch is dropped, its calls are stopped and every open call, parked or not, is answered
  before the next operation begins. The same follows a dropped call to the model whose reply held
  tool uses. The return of the policy drops every operation not yet answered, those that have not
  begun included, and a dispatch dropped before or by it still answers its calls.
- A dropped push, checkpoint or model reply whose write was already asked for takes effect.

Stops and interrupts:

- The first cause is recorded before anything is told to stop, and everything is told that one.
- Work ends when the report of its interrupt is queued, or when the policy waits for input
  (`Receive` with `Ready`) with no operation in progress. The deliveries taken by then are served.
  A step counts as one operation: from its `Step` until its dispatch ends, or until it is dropped.
  After a `Call` the policy is free to wait, as for an approval, before it dispatches.
  Such a wait forgets a pending interrupt, but for one that finds the inbox closed: it reports the
  interrupt instead, once a dropped operation has settled. If the operation was dropped with its
  report queued already, the policy has given up hearing of the interrupt, and the wait is told
  `Closed`. A wait beside an operation that was not dropped does neither, even if that operation
  learns of another interrupt or of none: it may be answered `Closed` or `Ready`, and the interrupt
  stays pending for the next operation or wait.
- The agent then rests, and an interrupt finds no work, until the policy takes a delivery or begins
  an operation. Without either it rests no longer once its wait is answered `Closed`, or the last of
  its waits is dropped before it returned. A wait that finds a delivery queued takes the place of
  those told before it.
- An interrupt belongs to the work it finds, or to the one that will serve its delivery. It is
  answered once. `Reported`: every open call is answered, and the note and the interrupt are
  journaled, in one write, and only then does an operation learn of it. `Ignored`: there was no
  work, it was already interrupted, it ended first, or a write failed before the report was durable.
- A further `Interrupt` is ignored from the time one is accepted until someone was told of it, or
  everyone who was to be told was dropped: the operations that wait for the report, and the samples
  it cut that have not ended. `InterruptDelivery` of a delivery taken since the report was queued is
  not, as it belongs to the work that follows.
- A sample learns of the interrupt that cut it, and of no other.
- A stop, a failed write or the return of the policy answers at once every interrupt whose report is
  not already queued. The return also ends every wait with `Closed`, one that was to be told of an
  interrupt included.
- Cancels and interrupts answer parked calls, and so does a dropped dispatch, whether its calls end
  before the policy returns or after. If the agent keeps parked calls, they stay open in two cases:
  a shutdown is recorded before the calls of the dispatch, dropped or not, have ended and what they
  returned is durable, or the policy returns with no dispatch in progress or waiting to begin.

The end:

- An agent whose spawn was asked for ends with `Finished`, unless the journal refuses the spawn or
  fails the finish. A resumed one does once the write of its resume is durable.
- A resume that is refused, or stopped before its write, leaves the journal as it was. One whose
  write fails leaves the agent open, with all of the resume in its journal or none of it. Resuming
  it again is allowed either way, and may append the seed a second time.
- `Finished` follows the end of the policy, of its calls and of its sub-agents, and carries the
  recorded cause.
- Nothing waits for more than the acknowledgements the kernel asked for: once they arrive, every
  operation is answered, and after the policy has returned, so is every ticket.

## Translation

Aeneas translates `step`, `replay` and all they use to Lean, without axioms or opaque definitions.
The derived `Debug`, `Hash` and `Eq`, and `PartialEq` and `Clone` where the kernel does not use
them, are outside what it accepts and are left out with Charon's `--exclude`.

## License

Licensed under either of the [Apache License, Version 2.0][apache] or the [MIT license][mit], at
your option.

[apache]: https://github.com/SilasMarvin/harness/blob/main/LICENSE-APACHE
[mit]: https://github.com/SilasMarvin/harness/blob/main/LICENSE-MIT
