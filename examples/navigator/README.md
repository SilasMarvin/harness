# navigator

A driver model codes while a second, cheaper model reads every `edit` and `write_file` call as
the driver types it. When what is typed breaks the house rules, which only the navigator knows,
the navigator either cuts the driver off mid-edit or refuses the finished call, with a one-line
correction either way.

## What makes it work

- `ToolInputDelta` events from `Harness::subscribe`: the watcher decodes the driver's half-written
  JSON and hands the navigator a draft every 400 characters and at the end of each hunk.
- `Endpoint::send` and `Endpoint::interrupt`: when the navigator objects while the call is still
  streaming, it sends the correction and interrupts the driver by id. The reply being streamed is
  dropped, so nothing half-typed reaches the history or runs.
- `Pair`, a short `Policy` over `run_until_end_turn`: on `Error::Interrupted` it reads the
  correction with `Session::recv`, pushes it as a user message, and goes on.
- `Approval` with the navigator as its `Approver`: a call that has finished streaming waits until
  the navigator has read all of it. A refused call gets the correction as its error result; the
  other calls in the same reply run as the navigator judged them.
- `StructuredOutput<Verdict { ok, correction }>` on the fast model with thinking off, one spawn
  per read, kept off the screen with `Printer::hide("navigator")`.

The navigator watches `edit` and `write_file` only. Writes through `bash` go unread.

## How often it cuts mid-stream

Rarely: almost every objection lands as a refusal at the gate. In ten live runs on MiMo with flash
as the navigator, three had a cut mid-stream. Flash took 2 to 20 s to answer a read (once 228 s),
and the driver types a 300 to 800 character edit in one to three seconds. In three more runs with
`mimo-v2.6-pro` as the navigator, thinking off, reads took 2 to 4 s and none of the eight
objections came mid-stream: each flagged call had finished streaming before its verdict arrived.
A cut mid-stream needs a call long enough to still be typing when the verdict comes back.

## Run it

The navigator needs tool input in small pieces. MiMo's Anthropic endpoint sends a tool call's
input in one piece, so this runs on its OpenAI-compatible endpoint:

```sh
set -a; . ./.env; set +a
HARNESS_PROVIDER=openai OPENAI_API_KEY="$MIMO_API_KEY" \
OPENAI_BASE_URL=https://token-plan-sgp.xiaomimimo.com/v1 \
HARNESS_MODEL=mimo-v2.6-pro HARNESS_FAST_MODEL=mimo-v2.6-flash \
cargo run -p navigator -- [--repo PATH] [--task TEXT] [--rules TEXT]
```

Without `--repo` the driver works on a fresh git copy of `examples/showcase-fixture/ledger`, on
TASKS.md item 2 (`report --csv`). Without `HARNESS_PROVIDER=openai` it uses the Anthropic
provider from `ANTHROPIC_*`. The navigator's requests carry `"thinking": {"type": "disabled"}`,
which MiMo and Anthropic accept.

## A run

Thinking lines and passing bash calls are trimmed. This run had two refusals at the gate and no
cut mid-stream. The driver sent two edits in one reply. The navigator approved book.py, which ran,
and refused money.py:

```
[driver] ✎ edit ledger/money.py
[driver] -         return f"{sign}${whole:,}.{frac:02d}"
[driver] +         return f"{sign}${whole:,}.{frac:02d}"
[driver] +
[driver] +     def decimal(self) -> str:
[driver] +         """Plain decimal, e.g. "-899.00" (no currency symbol or separators)."""
[driver] +         sign = "-" if self.cents < 0 else ""
[driver] +         whole, frac = divmod(abs(self.cents), 100)
[driver] +         return f"{sign}{whole}.{frac:02d}"
[driver] ✎ edit ledger/book.py
...
[navigator] ✓ all 481 chars, go ahead (6.6s)
[driver] ✓ edit Successfully replaced 1 block(s) in .../ledger/book.py
[navigator] ✂ REFUSED before it ran, 383 chars of edit ledger/money.py read (11.5s): Extract the sign and divmod logic into one shared helper method and have both `__str__` and `decimal` call it instead of duplicating it.
[driver] ✗ edit approval denied for tool `edit`: navigator: Extract the sign and divmod logic into one shared helper method and have bot…
[driver] The navigator wants the shared logic factored out. Let me refactor `money.py` accordingly:
...
[driver] ✎ write_file
[driver] ✎ tests/test_cli.py
[navigator] ✓ first 401 chars (9.3s)
[navigator] ✂ REFUSED before it ran, 1244 chars of write_file  read (2.9s): Put the CLI test in the existing tests/test_book.py (or another existing test module) instead of creating a new file, per house rule 2.
[driver] ✗ write_file approval denied for tool `write_file`: navigator: Put the CLI test in the existing tests/test_book.py (or another existi…
[driver] Understood — I'll put the CLI test in the existing `tests/test_book.py` instead:
...
» navigator: 18 reads, 0 cut mid-stream, 2 refused at the gate
» tests: pass
```

The book.py edit landed while money.py was refused, so for one turn book.py called a
`decimal()` that did not exist yet. The driver noticed and fixed both files.
