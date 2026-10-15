# navigator

Two agents pair on one change. The driver codes with file tools and nothing in its way; every
edit that lands goes to the navigator as a diff, and the navigator, who alone knows the house
rules, messages the driver when an edit needs changing. When the driver answers, the navigator
reviews that too, and its messages reopen the driver.

## What makes it work

- `Handoff`, a `Middleware<ToolCall>` on the driver: after an `edit` succeeds it forwards the
  diff `edit` returns, and after a `write_file` it diffs the file against what it held before
  (`WriteFileTool::resolve_path`, `similar`); `Cx::send` puts the diff in the navigator's inbox.
- The navigator is `Service::new(Chat).batch_deliveries()`: it takes every edit queued while it
  was busy and reviews them in one go. Its `tell_driver` tool is a `Cx::send` to the driver's
  inbox, reserved up front with `Harness::mailbox`.
- `Driver`, a short `Policy` stepping a `TurnLoop`: before each model call it drains its inbox
  into the history as user messages. When the model answers, it sends the answer to the
  navigator with `Cx::request`, which returns once the navigator has reviewed it and every edit
  queued before it; a message that arrived meanwhile reopens it.
- `harness-tools` (`ReadFileTool`, `EditFileTool`, `WriteFileTool`, `BashTool`) scoped to the
  repository, with credentials stripped from bash's environment; `showcase-term` prints both
  agents, and `AgentHandle::usage` gives each one's model calls and tokens at the end.

Writes made through `bash` reach the navigator only if it reads the files itself.

## Run it

```sh
set -a; . ./.env; set +a
ANTHROPIC_API_KEY="$MIMO_API_KEY" ANTHROPIC_AUTH_TOKEN= \
ANTHROPIC_BASE_URL=https://token-plan-sgp.xiaomimimo.com/anthropic \
HARNESS_MODEL=mimo-v2.6-pro HARNESS_FAST_MODEL=mimo-v2.6-flash \
cargo run -p navigator -- [--repo PATH] [--task TEXT] [--rules TEXT]
```

Without `--repo` the driver works on a fresh git copy of `examples/showcase-fixture/ledger`, on
TASKS.md item 2 (`report --csv`), under four house rules it is never shown.

The driver runs on `HARNESS_MODEL` and the navigator on `HARNESS_FAST_MODEL`. Flash is enough
for the navigator: in five runs it caught every broken rule (the copied formatting logic and the
new test file, each time) with no false alarm. It sometimes repeats a note the driver has not
read yet, and once in a while calls a tool that does not exist (`till_driver`) and recovers. The
run below took 11 model calls each: the driver 70k input tokens (61k cached) and 4k output, the
navigator 39k input (28k cached) and under 1k output, about a cent on MiMo.

## A run

Thinking, tool results and most diff lines are trimmed. The navigator's note on the new test file
reaches the driver after its summary, while it waits for the navigator's review of it, and
reopens it:

```
[driver] ✎ ledger/money.py → navigator
[driver] +    def decimal(self) -> str:
[driver] +        """Plain decimal amount, e.g. "-899.00"."""
[driver] +        sign = "-" if self.cents < 0 else ""
[driver] +        whole, frac = divmod(abs(self.cents), 100)
[driver] +        return f"{sign}{whole}.{frac:02d}"
[driver] ✎ ledger/book.py → navigator
[driver] ✎ ledger/cli.py → navigator
[driver] +    r.add_argument("--csv", action="store_true", help="emit CSV (category,amount)")
[navigator] → tell_driver {"message":"ledger/money.py duplicates the sign/divmod logic from `__str__` in `decimal`; restructure so `__str__` is bu…
[driver] ✎ tests/test_book.py → navigator
[driver] ✎ tests/test_cli.py → navigator
[driver] +import contextlib
[driver] … 29 more lines
[driver] ✉ navigator: ledger/money.py duplicates the sign/divmod logic from `__str__` in `decimal`; restructure so `__str__` is built on
         the new method (e.g. a shared `_parts()`/`decimal()` helper) rather than copying the logic.
[driver] ✎ ledger/money.py → navigator
[driver] +    def _parts(self) -> tuple:
[driver] +    def __str__(self) -> str:
[driver] +        sign, whole, frac = self._parts()
[driver] Refactored `Money` so `__str__` and `decimal()` share a `_parts()` helper instead of duplicating sign/divmod logic; all 10 tests pass.
[navigator] → tell_driver {"message":"tests/test_cli.py is a new test file, which house rules forbid; move its tests into the existing tests/test_…
[driver] ✉ navigator: tests/test_cli.py is a new test file, which house rules forbid; move its tests into the existing tests/test_book.py
         and delete tests/test_cli.py.
[driver] → bash {"command":"rm tests/test_cli.py && ls tests"}
[driver] ✎ tests/test_book.py → navigator
...
[driver] Moved the two CLI tests into `tests/test_book.py` (as a `CliTest` class) and deleted `tests/test_cli.py`; all 10 tests pass.
[navigator] ok
[driver] finished
[navigator] finished
» navigator: 7 edits reviewed, 3 messages to the driver
» driver: 11 model calls, 70194 input tokens (60544 cached), 4263 output
» navigator: 11 model calls, 38898 input tokens (27776 cached), 798 output
» tests: pass
```
