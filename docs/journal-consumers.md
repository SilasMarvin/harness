# Journal consumers

`Harness::subscribe` is live telemetry: lossy, and gone once the process exits. A consumer that must see every durable record, such as a search index, a memory store or an audit export, reads the journal instead. Two optional traits in harness-core support that. A journal implements them only if it can.

## Reading: `JournalRead`

- `scan(from_seq)` yields every record with a sequence at least `from_seq`, in order, up to the newest record committed when the scan starts. It ends there.
- `head()` is a watch of the newest committed sequence, `None` for an empty journal. Updates may coalesce; it is a wakeup, not a way to receive records.
- `tail(from_seq, cancel)` scans, then waits on `head` and scans again, forever. It subscribes to `head` before its first scan, so no commit falls between replay and following. A slow consumer loses nothing: it scans from further back. Cancelling yields one `Error::Cancelled` and ends the stream.

Sequences are opaque: global across agents and increasing, but with no promised starting value, and possibly with gaps.

Each record's `event` is an `Arc<Event>`; match it by variant. Every model call that returned is journaled as a `ModelCallCompleted` with its usage and the model that replied, and every attempt that failed, was stopped or was given up, or whose reply was let go, as a `ModelAttemptDiscarded` with its own. The two never hold the same tokens, so cost can be derived from the journal by summing both per model; `harness_core::usage` sums them for all models. A `ModelAttemptDiscarded` that is `partial` ended before the provider had said all it used, so its usage is a lower bound, often without most of the output; `AgentUsage::partial_attempts` counts those. What an attempt used is lost if the process ends during it. An `AgentFinished` with an error says what kind it was in `error_kind`, so a program that starts after the run can tell a failure worth retrying from one that is not. Its text leaves out what a provider's API sent with the error, which may quote the conversation; only the error itself, which the policy and `AgentHandle::join` see, has that (`ProviderError::detail`). A reply appended with `Session::append_reply` has no `ModelCallCompleted`: its usage is on its `MessageAppended`, and `counted` there says that it was counted before. An `AgentInterrupted` event marks where an interrupt stopped an agent's work; when its `note` is true, the user message appended immediately before it is the interrupt's note. An event this build cannot read loads as `Event::Unknown`, holding its tag and fields, and serializes back to the JSON it was read from: its tag is one the build does not know, or it names under `needs` a feature the build lacks. `UnknownEvent::needs` lists those features. A consumer can skip an unknown event that needs nothing; one that needs something may change what the agent's other records mean.

## A UI that follows one agent

What such a UI shows is a fold of the agent's records and, while a model call runs, the text it has streamed so far. `Journal::load_from(agent, from_seq)` reads the records on from the last one folded, and `Harness::subscribe` says when to read and streams the text. Every journal has `load_from`; none of the traits above is needed. [`harness-follow`](../crates/harness-follow) does steps 1, 2 and 4 to 6 for an agent, in any process with a journal both can read. A UI that needs something else follows them itself:

1. Subscribe, then read from zero.
2. On a durable event of the agent, or a `Lagged`, read on from one past the last sequence. The event is a wakeup: its record is committed by the time it is received, and the read may return later ones too.
3. Fold the records as `harness_core::history` does: a `MessageAppended` adds its message, and a `ContextCheckpoint` replaces the messages before it as far as the model's context goes. A UI that shows the whole conversation keeps them.
4. Count the turns: a checkpoint sets the count to its `turn`, and each `MessageAppended` of an assistant message after it adds one. The assistant messages inside a checkpoint do not count.
5. On a `ModelCallStarted` whose `turn` is larger than the count, start an empty text for its `call`; one whose `turn` is not larger has its reply among the records already read. Deltas name only their `call`, which is unique within one run of the agent. Clear the text at the call's `ModelAttemptFailed`, which voids what the attempt streamed; the next attempt may start only after a long wait. Clear it at each `ModelAttemptStarted` too, since a middleware may also retry after an attempt that did not fail.
6. Drop the text once the count reaches its turn, or at the call's `ModelCallFailed` or the agent's `AgentFinished`.

To open a long history at its end, start step 1 with `Journal::load_back(agent, None)`, which yields the newest records first and fetches them as the stream is read. Drop the stream once it has enough to show. The first record it yields has the sequence to read on from in step 2, and `load_back(agent, Some(seq))` goes on below the oldest record held when the reader asks for more. The turn count is that of the newest record that says it, plus one for each `MessageAppended` of an assistant message after that record: a `ContextCheckpoint` says it, and so does a `ModelCallCompleted` with a `turn`, which follows the reply it counts. It is zero before the agent's first record. A checkpoint marks where the model's context was replaced, and the original records before it are still there unless the backend removed them.

After a `Lagged`, the text of the call under way may lack its beginning, or its `ModelCallStarted` may be missing. The records lack nothing.

The subscription shows only runs in its own runtime. For an agent that another process runs, poll `load_from`, or follow `head` where the journal has it. A run whose finish could not be journaled, because the journal kept failing or another runtime took the agent, ends with no `AgentFinished`: the program that runs the agent learns of it from `AgentHandle::join`, and has to tell the UI. An event is published only if its append succeeded, while an append that failed may still have kept its records, so the records can hold more than the subscription announced.

## Progress: `ConsumerCursors`

A cursor is a named, durable position: the next sequence to process. `cursor(name)` returns it, or `None` if never stored. `advance_cursor(name, next)` stores the larger of the old and new values, so progress never goes backwards, and rejects a value beyond the committed head plus one.

A consumer processes each record in three steps:

1. Read from its cursor, or zero.
2. Write the derived result idempotently, keyed by the record's sequence, and commit it.
3. Advance the cursor past the record.

A crash between steps 2 and 3 replays the record, and the idempotent write absorbs it. Nothing makes the derived store and the cursor commit atomically, so this is at-least-once processing. A cursor is not a lease: two workers sharing a name must coordinate themselves.

## SQLite

`harness-journal-sqlite` implements `Journal`, `JournalRead` and `ConsumerCursors` over one file that several runtimes can append to. Its [crate docs](../crates/harness-journal-sqlite/src/lib.rs) say how it holds agents, what a failed commit leaves, and how it reads; `SqliteJournal::open` says how soon another process's commits reach `head`.

It can also remove records, on request: an agent's messages, interrupts and checkpoints its newest checkpoint supersedes, or a finished agent whole. A scan skips removed records, sequences are never reused, and `head` keeps its value. A consumer misses a record removed before it reads it, so to keep a consumer complete, remove an agent's records only once its cursor is past them.

## PostgreSQL

`harness-journal-postgres` implements `Journal` only. One agent's records can be followed with `load_from`, and read from the end with `load_back`. It has no ordered read across agents yet, so a consumer cannot follow all of them: appends for different agents commit in any order, whatever their sequences, and a reader that goes by sequence misses records.
