# navigator

Two agents pair on one change. The driver codes with file tools and nothing in its way; every
edit that lands goes to the navigator as a diff, and the navigator, who alone knows the house
rules, messages the driver when an edit needs changing, even after the driver thinks it is done.

## What makes it work

- `Handoff`, a `Middleware<ToolCall>` on the driver: after an `edit` or `write_file` succeeds, it
  diffs the file against what it held before and `Cx::send`s the diff to the navigator.
- `Navigator`, a short `Policy`: `Session::recv` waits for an edit, `try_recv` takes the ones
  queued behind it, and `run_until_end_turn` reviews them in one go. Its `tell_driver` tool is a
  `Cx::send` to the driver's inbox, reserved up front with `Harness::mailbox`.
- `Driver`, a short `Policy`: before each model call it drains its inbox into the history as user
  messages. When the model answers, it waits on `Cx::wait_for_delivery` until every edit is
  reviewed, and a message that arrives then reopens it.
- `harness-tools` (`read_file`, `edit`, `write_file`, `bash`) scoped to the repository, with
  credentials stripped from bash's environment; `showcase-term` prints both agents.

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
for the navigator: in four runs it caught every broken rule (the copied formatting logic and
the new test file, each time) with no false alarm. Before edits were marked as made before the
driver read its last message, it repeated notes the driver was already acting on; once it
called a tool that does not exist and recovered. A run takes two to four minutes, 160k to 190k
input tokens, mostly cached, and about 10k output tokens: under two cents on MiMo.

## A run

Thinking, tool results and most diff lines are trimmed. The navigator's second note arrives after
the driver's final answer and reopens it:

```
[driver] ✎ ledger/money.py → navigator
[driver] +    def decimal(self) -> str:
[driver] +        """Plain decimal, e.g. "-899.00": no currency sign or separators."""
[driver] +        sign = "-" if self.cents < 0 else ""
[driver] +        whole, frac = divmod(abs(self.cents), 100)
[driver] +        return f"{sign}{whole}.{frac:02d}"
[navigator] reviewing 1 edit
[navigator] → read_file {"file_path":"ledger/money.py"}
[navigator] → tell_driver {"message":"In ledger/money.py, `decimal` copies the sign/divmod logic from `__str__` — refactor so that logic lives in …
[driver] ✉ navigator: In ledger/money.py, `decimal` copies the sign/divmod logic from `__str__` — refactor so that logic lives in one place: have `decimal` compute sign/whole/frac and build `__str__` on top of it (e.g. `__str__` returns `f"${...}"`-style wrapper around shared output), rather than duplicating the two lines.
[driver] Good catch — I'll consolidate the formatting logic in `decimal()` and build `__str__` on top of it.
[driver] ✎ ledger/money.py → navigator
[driver] -    def __str__(self) -> str:
[driver] -        sign = "-" if self.cents < 0 else ""
[driver] -        whole, frac = divmod(abs(self.cents), 100)
[driver] +    def __str__(self) -> str:
[driver] +        """decimal() with a currency sign and thousands separators, e.g. "-$1,234.50"."""
[driver] +        plain = self.decimal()
...
[navigator] ok
[navigator] reviewing 2 edits
[navigator] ok
[driver] → write_file {"file_path":"tests/test_cli.py","content":"import io\nimport json\nimport os\nimport tempfile\nimport unittest\nfrom co…
[driver] ✎ tests/test_cli.py → navigator
...
[navigator] reviewing 1 edit
[driver] `report --csv` now prints a `category,amount` CSV with plain-decimal amounts (`-899.00`) and the balance as the last row, via `Money.decimal()` (which `__str__` now builds on) and `Book.report_csv()`; the plain report is unchanged. Added `tests/test_cli.py` for the `--csv` flag and `test_report_csv` in `tests/test_book.py` — all 9 tests pass.
[navigator] → read_file {"file_path":"ledger/cli.py"}
[navigator] → tell_driver {"message":"Move the `report --csv` CLI test from tests/test_cli.py into the existing tests/test_book.py and delete test…
[driver] ✉ navigator: Move the `report --csv` CLI test from tests/test_cli.py into the existing tests/test_book.py and delete tests/test_cli.py — house rules require all tests to live in tests/test_book.py and tests/test_money.py, with no new files.
[driver] Understood — I'll fold the CLI test into `tests/test_book.py` (reusing the existing fixture) and remove `tests/test_cli.py`.
[driver] → bash {"command":"rm tests/test_cli.py"}
[driver] ✎ tests/test_book.py → navigator
...
[navigator] ok
[driver] finished
[navigator] finished
» navigator: 7 edits reviewed, 2 messages to the driver
» tests: pass
```
