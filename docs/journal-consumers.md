# Journal consumers

`Harness::subscribe` is live telemetry: lossy, and gone once the process exits. A consumer that must see every durable record, such as a search index, a memory store or an audit export, reads the journal instead. Two optional traits in harness-core support that. A journal implements them only if it can.

## Reading: `JournalRead`

- `scan(from_seq)` yields every record with a sequence at least `from_seq`, in order, up to the newest record committed when the scan starts. It ends there.
- `head()` is a watch of the newest committed sequence, `None` for an empty journal. Updates may coalesce; it is a wakeup, not a way to receive records.
- `tail(from_seq, cancel)` scans, then waits on `head` and scans again, forever. It subscribes to `head` before its first scan, so no commit falls between replay and following. A slow consumer loses nothing: it simply scans from further back. Cancelling yields one `Error::Cancelled` and ends the stream.

Sequences are opaque: global across agents and increasing, but with no promised starting value, and possibly with gaps.

Each record's `event` is an `Arc<Event>`; match it by variant. An event whose tag this build does not know loads as `Event::Unknown`, holding its tag and fields, and serializes back to the JSON it was read from.

## Progress: `ConsumerCursors`

A cursor is a named, durable position: the next sequence to process. `cursor(name)` returns it, or `None` if never stored. `advance_cursor(name, next)` stores the larger of the old and new values, so progress never goes backwards, and rejects a value beyond the committed head plus one.

A consumer processes each record in three steps:

1. Read from its cursor, or zero.
2. Write the derived result idempotently, keyed by the record's sequence, and commit it.
3. Advance the cursor past the record.

A crash between steps 2 and 3 replays the record, and the idempotent write absorbs it. Nothing makes the derived store and the cursor commit atomically, so this is at-least-once processing. A cursor is not a lease: two workers sharing a name must coordinate themselves.

## SQLite

`harness-journal-sqlite` implements `Journal`, `JournalRead` and `ConsumerCursors` over one file:

- **Writes:** in WAL mode with `synchronous=FULL`. Each append batch is one transaction. A failed commit can leave it uncertain whether the batch landed; reopen the journal before retrying an append whose duplication matters.
- **Writers:** several journals, in one process or several, may append to the same file, but each agent runs in one runtime at a time. Appending an agent's `AgentSpawned` claims that agent for the journal until it appends the agent's `AgentFinished` or is dropped, so spawning, resuming or finishing (as `Harness::abandon` does) an agent another runtime is running fails, as does finishing an agent whose last record is already its `AgentFinished`, and a resume that read the agent's records before another runtime's last writes to it. Claims are rows in the database, each naming a journal that holds an advisory lock on one owner file in `<db>-owners/`, so a crashed process's claims lapse with its locks, and a journal that starts spawning removes the rows of owners that are gone. A journal keeps one file open however many agents it runs. On Unix its owner file is removed when it drops, or when a claim finds that it crashed; elsewhere the files accumulate, one empty file per journal that spawned. On a platform without file locks, no agent can be spawned.
- **Reads:** in pages of at most 64 records. No transaction is held while a consumer waits.
- **Head:** local appends publish it on commit. Commits from other processes appear after the `poll_interval` passed to `open`.
- **Resume:** `load_resume` uses an index on context checkpoints, so resuming an agent does not read records the newest checkpoint covers.
- **Retention:** nothing is ever deleted or pruned.
