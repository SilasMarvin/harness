# harness-data-duckdb

Optional native access to one local DuckDB instance with a DuckLake SQLite catalog,
Parquet data, and a Lance namespace. `harness-core` has no dependency on this crate.
Composition can register `DataAccess` using `HarnessBuilder::extension` and obtain
the same shared handle through `Cx::get::<DataAccess>()`.

The API is deliberately small: explicit generation initialization/opening, trusted
connection closures, ordered SQL migrations, and drained shutdown. It does not
define application schemas, a remote query API, projectors, replay receipts, or an
application SQLite store. Keep those with their owning application.

## Pinned runtime

The Rust dependency is `duckdb = "=1.10505.0"`. Link the official DuckDB **v1.5.5**
library and preinstall signed, compatible extension binaries. Runtime startup uses
only `LOAD` of explicit local files; autoload and autoinstall are disabled. Startup
rejects a different engine or extension revision.

| Extension file / loaded name | Required revision |
| --- | --- |
| `sqlite_scanner.duckdb_extension` / `sqlite_scanner` | `f79b1db` |
| `ducklake.duckdb_extension` / `ducklake` | `d8a1881e` |
| `lance.duckdb_extension` / `lance` | `2f167ea` |

Place them under `<extension_directory>/v1.5.5/<DuckDB platform>/` (for example
`osx_arm64` or `linux_arm64`). Packaging and downloading are deployment tasks;
neither the factory nor operations install or update extensions. Build-time
`libduckdb-sys` behavior is separate: supply `DUCKDB_LIB_DIR` to link your packaged
engine. Deploy its dynamic library and configure the platform loader as needed.

## Explicit generations

The caller supplies an **existing absolute directory**, an expected generation
identity, and an existing absolute extension directory. No storage-root default or
implicit storage-root creation exists. Identities are 1–128 ASCII letters, digits,
`-`, or `_`. Use a new unique identity for every generation.

```text
configured-existing-generation-root/
  harness-data-generation          # completed generation identity
  catalog.sqlite                  # DuckLake metadata
  parquet/                        # DuckLake-managed files
  lance/                          # Lance namespace
  scratch/                        # bounded disposable DuckDB spill
```

`initialize` is the only new-generation path. It requires its owned paths to be
absent, loads/checks extensions before creating storage, creates the local
attachments, commits the identity and migrations in DuckLake, then writes and
syncs the completion marker. `.harness-data-initializing` reserves initialization
and remains after a storage-stage failure. Failed or interrupted initialization
can leave an incomplete generation: inspect or explicitly discard it; the factory
never erases it or guesses that it is safe to recreate.

`open` and `open_current` require the root, completion marker, catalog, Parquet directory, and Lance
directory to exist. It checks the expected identity against both the marker and a
catalog table. DuckLake is attached with `CREATE_IF_NOT_EXISTS false`,
`AUTOMATIC_MIGRATION false`, and `OVERRIDE_DATA_PATH false`. A missing mount,
incomplete generation, mismatched identity, or different data path fails startup.
Do not retarget a generation by copying only its catalog. Back up and restore its
catalog plus referenced Parquet and Lance files consistently.

Use `open_current` for application and read-service startup. It requires the ledger
to match the complete supplied history exactly and fails if any migration remains
unapplied. It never applies migrations. Use `open` only for an explicit schema
migration operation under the logical writer's coordination. This distinction
controls startup schema changes; native connection closures in both modes retain
their trusted SQL authority.

Engine defaults are two threads, 256 MiB memory, and 512 MiB scratch spill under
`<root>/scratch`. Configure `threads`, `memory_limit_bytes`, `scratch_directory`, and
`max_temp_directory_bytes` before opening. Scratch requires an absolute writable
path; each engine owns a separate temporary subdirectory until shutdown. This
avoids collisions between independent engines and confines teardown to their own
spill files. Startup failure may leave the empty scratch parent. Scratch contains
disposable engine files, never authoritative records. DuckDB
limits do not account for every allocation in loaded extensions.

All factories require Tokio and perform initialization in `spawn_blocking`.
Await the factory result: dropping a factory future does not cancel its native
initialization work.

## Usage

```rust,no_run
use harness_data_duckdb::{Config, DataAccess, Migration, Result};

# async fn example() -> Result<()> {
let config = Config::new(
    "/mounted/data/generation-001",
    "generation-001",
    "/packaged/duckdb-extensions",
)?;
let migrations = [Migration {
    version: 1,
    sql: "CREATE TABLE history.main.facts (id BIGINT, text VARCHAR);",
}];
// For an explicitly provisioned fresh generation, call initialize instead.
let data = DataAccess::open_current(config, &migrations).await?;
let count: i64 = data.with_connection(|connection| {
    Ok(connection.query_row(
        "SELECT count(*) FROM history.main.facts", [], |row| row.get(0),
    )?)
}).await?;
data.shutdown().await;
# Ok(())
# }
```

Each admitted closure receives a fresh `try_clone()` connection to the same owned
instance. Attachments are shared; connection-local state must be configured inside
the operation. Use qualified names: `history.<schema>.<table>` and
`search.main.<table>`. The owner mutex is used only to clone or release the owner,
never while running SQL. Do not clone, retain, return, or leak native connections
or handles outside the closure. Shutdown can drain only accessor-owned work.

All clones of a handle share one semaphore. Exactly one operation runs at a time,
including reads, which supplies a simple single logical writer. Waiting tasks are
owned by the caller; bound them at the application/service boundary. Separate
factory calls/processes do not share this semaphore. Assign one logical mutation
owner and coordinate any other clients and startup migrations externally.

Closures are trusted, synchronous, and unconfined: they have ordinary native
DuckDB SQL and filesystem/network authority. The crate does not classify SQL or
make native access safe for an untrusted remote endpoint. Do not retain a
transaction across an async or network operation. An unfinished transaction is
rolled back. An operation error is preserved after successful cleanup; an otherwise
successful closure reports `UnfinishedTransaction`. If cleanup also fails, both
errors are retained in `Cleanup`. The pinned Rust driver's
`is_autocommit()` is a constant, so cleanup probes transaction state with `BEGIN`
and then executes `ROLLBACK` before releasing the operation connection.

## Migrations and durability

Supply the complete ordered migration history on every factory call. Versions must be
contiguous from one, SQL must be nonempty, and the ledger stores a SHA-256 checksum
of the exact SQL bytes. The catalog's applied history must be an exact prefix of
the supplied history. Missing versions, duplicate ledger rows, modified SQL, or a
newer catalog fail loudly. `open_current` also rejects an older catalog without
applying migrations. Explicit `open` applies pending migrations and ledger rows
together in one DuckLake transaction; any failure explicitly rolls back the transaction.

Migration SQL is trusted and must affect only `history`. It must not control
transactions, modify `history.harness_data`, or write Lance, external files, or
another attached database. Such effects are outside the migration contract and
cannot be made atomic by the ledger. The reserved `history.harness_data` schema
contains the generation identity and migration ledger.

Use explicit DuckLake transactions for multi-statement application mutations.
The semaphore provides ordering, not an automatic transaction, uniqueness,
deduplication, or cross-engine atomicity. DuckLake and Lance writes do not form a
single proven transaction. Application-owned receipts and publication/replay
boundaries must account for that distinction.

## Cancellation and shutdown

Dropping a `with_connection` future requests interruption through the connection's
DuckDB interrupt handle. It does not release admission early: the blocking job
retains its permit and the instance until native work finishes. SQL interruption
is best effort and cannot stop arbitrary Rust code, file writes, or an already
committed mutation. Cancellation or a lost response does not prove a write failed;
use application-owned durable operation identities before deciding to retry.

`shutdown` closes admission, rejects queued/future operations, drains admitted
native work, and releases the owner. It is idempotent across clones. It does not
cancel active work, and must be called outside an operation closure. Applications
must stop/cancel their producers first, then await shutdown before releasing
storage or ending the Tokio runtime. Dropping a handle alone is not a shutdown
barrier.

## Validation

Ordinary tests check configuration, migration order, missing roots, and missing
extensions. Native integration tests require preinstalled compatible extensions
and are explicitly ignored in the default test run. Run them with:

```sh
DUCKDB_LIB_DIR=/packaged/duckdb/lib \
DYLD_LIBRARY_PATH=/packaged/duckdb/lib \
HARNESS_DUCKDB_EXTENSION_DIR=/packaged/duckdb-extensions \
  cargo test -p harness-data-duckdb -- --include-ignored --test-threads=1
```

Use `LD_LIBRARY_PATH` instead of `DYLD_LIBRARY_PATH` on Linux. The tests use only
temporary synthetic generations. They cover shared cloned attachments, DuckLake
and Lance writes, restart, migration rollback, version/checksum/catalog identity
drift, missing storage, extension failure, transaction cleanup, SQL interruption,
and shutdown drain after a caller cancels.

DuckLake's [connection parameters](https://ducklake.select/docs/stable/duckdb/usage/connecting)
and DuckDB's [extension versioning](https://duckdb.org/docs/stable/extensions/versioning_of_extensions)
describe the storage and engine compatibility boundaries used here.
