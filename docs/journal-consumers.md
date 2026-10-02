# Durable journal consumers

Harness has two different read paths. `Harness::subscribe` is lossy live telemetry for UI and observers; it can skip events when a receiver lags. `JournalRead::tail` reads committed durable records, replaying anything a slow consumer has not read. It does not use the event bus.

## Placement and compatibility

`Journal` keeps its existing append, per-agent load, and agent enumeration contract. Two optional traits in `harness-core` add storage-neutral mechanisms:

- `JournalRead`: finite ordered `scan`, a committed `head` watch, and one reusable default `tail` implementation.
- `ConsumerCursors`: durable named progress, separate from both Journal and the runtime. Audit exports, materialized views and search indexes can use it without adding consumer workflows to agent execution.

Existing Memory, Noop, JSONL and third-party journals still implement Journal unchanged. They do not acquire a pretend tail or cursor capability. Implementations opt into each trait. Trait objects are supported. Core chooses no poll interval, database, retry policy, consumer name, or processing behavior.

`harness-journal-sqlite` implements all three traits. SQLite-specific durability, contention and cross-process detection belong in that reference crate. Camera/audio interpretation stays in application policy and examples.

## Positions and visibility

Scans and tails take an **inclusive** `from_seq`. Records are globally ordered by sequence within a journal; gaps are allowed. The watch holds `Ok(None)` for an empty journal, distinct from `Ok(Some(0))`. A head is only published after its records are committed and readable. Watch updates may coalesce; they are wakeups, not the record transport.

A scan is finite: when first polled it captures a committed upper bound, then yields records through that bound in ascending order. A tail subscribes before replay, scans, and rechecks the watch before waiting. A commit in the replay/wait transition is either scanned or triggers another scan. Slow consumers resume from the next sequence, with no in-memory event backlog or telemetry-loss dependency. Records must remain available; deletion/retention is outside this contract.

Tail cancellation yields one `Error::Cancelled` and ends. A backend error is explicit and terminates that tail. Dropping a tail ends its waits and drops its current page; backend work already in progress may finish. Reading never acknowledges processing.

## Consumer progress

A cursor stores the **next sequence to process**, not the last processed sequence. An absent name returns `None`; begin at zero. After processing record `n`, the normal next cursor is `n + 1`.

`advance_cursor(name, next)` atomically stores the maximum of the old and proposed values and returns the stored value. Equal or stale updates cannot rewind progress. Names are independent and journal-wide; empty names fail. Values beyond committed head plus one fail; zero is valid for an empty journal. This is not a lease or claim protocol: multiple workers sharing a name must coordinate their processing so one cannot acknowledge past another's unfinished work.

Consumer order is explicit:

1. Read from the persisted cursor (or zero).
2. Write the derived result idempotently, keyed by stable record identity, and commit the derived store.
3. Advance the cursor only after that commit succeeds.

A failure before step 3 leaves the old cursor. If the derived write committed before a crash, replay repeats it idempotently. The integration test uses two separate SQLite files to exercise that crash boundary. There is no cross-store transaction or exactly-once claim.

## SQLite reference behavior

- File-backed SQLite in WAL mode with `synchronous=FULL`; bundled SQLite comes from the locked rusqlite dependency. It requires the Tokio runtime used to open it to remain alive; reopen the backend after that runtime ends.
- An entire append batch is one `BEGIN IMMEDIATE` transaction. SQLite assigns sequences across connections/processes; successful batches remain contiguous internally and never interleave. Pre-commit statement failures roll back without exposing rows or advancing the head. Commit/I/O errors can leave the caller uncertain whether a whole batch persisted; reopen/reconcile before retrying when duplicate appends matter. A connection left in a transaction after failed cleanup is rejected rather than exposing its uncommitted rows. A dropped append future does not undo already-started blocking work; a commit may still complete, so cancellation is not evidence that nothing persisted.
- SQLite sequences begin at one. Records use positive signed 64-bit sequence values below `i64::MAX`, leaving room for the exclusive cursor after the final supported record. The core API uses `u64` to avoid prescribing this backend's representation.
- Reads use pages of at most 64 records and short queries, with no transaction held while a consumer is idle. Memory scales with a page's record payloads, not the complete journal; individual record size is not capped here. Agent enumeration also retains the set of distinct agent IDs.
- Local appends update the head after commit. Other processes are detected by querying the committed head at the caller-specified nonzero poll interval, without filesystem watching. Polling runs while the backend lives; the task holds only a weak reference between queries. A watch error fails existing tails; later polls may recover for newly started tails.
- Database operations run in Tokio's blocking pool and serialize per connection. Independent connections coordinate through SQLite locks; the backend uses a five-second busy timeout and then returns a journal error. Polling/cancellation responsiveness may include that query time. Dropping the last backend stops future polling; an already-started query may finish.
- Tables are namespaced `harness_records` and `harness_consumer_cursors`. External mutation/deletion of these tables and schema migration are unsupported. No retention or pruning is performed.

## Separate unresolved contracts

A consumer cursor is **not** an agent context checkpoint. `Session::checkpoint_context` now durably replaces model context, and `Journal::load_resume` selects the latest checkpoint plus its suffix. SQLite uses an indexed checkpoint lookup; other journals inherit a full-load fallback. Policy state reconstruction must continue using `Journal::load`, which keeps every custom event. See [context checkpoints](context-checkpoints.md) for validation, uncertain-write recovery and compaction limits. Retention eligibility/ownership remains undecided and is not implemented.

The contextual-service example still publishes transient notifications through bounded `mpsc`; its attempt checkpoint does not make notifications durable. Applications that choose durable outputs can record an explicit domain event and consume it through these APIs. That decision is independent of camera/audio policy and does not add an outbox or notification guarantee here.
