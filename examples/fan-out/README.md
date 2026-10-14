# fan-out

You chat with a lead agent that sends every message to N sub-agents at once, waits for all of
them, and answers from their N replies. Define one sub-agent, set N: the `ask` preset fans a
question out to read-only engineers and merges their answers; the `code` preset has each engineer
change the code in its own git worktree, and the variant you pick of the lead's top two lands.

## What makes it work

- `FanOut<P>`, the lead's `Policy` (about 100 lines in `src/lib.rs`): for each message in its
  inbox it builds N `Agent`s from a template closure `Fn(index) -> Agent`, spawns them with
  `Cx::spawn` so they are its children (cancelling the lead cancels them), joins them with
  `AgentHandle::join`, appends the message and their replies as one user message with
  `Session::push`, and runs its fan-in policy `P` on the session. No model decides to fan out,
  and no forced `tool_choice` is involved.
- The fan-in is any `Policy`: `Chat` for `ask`, `StructuredOutput<Ranking>` for `code`, whose
  `check` only accepts variants that changed something.
- The lead keeps one conversation: `main` sends each message with `Endpoint::request` and gets the
  answer back; the sub-agents' prompt carries the lead's previous answer so follow-ups work.
- `ask` engineers have `ReadFileTool` and a typed `Tool` (`search`) that lists files or finds
  lines; no shell, no edits.
- `code` engineers run under a policy that wraps `Chat` and, when it returns, commits the
  worktree, runs the tests there, and replies with summary, test result and diff. A
  `Middleware<ToolCall>` (`Confine`) refuses file paths outside the worktree, and a `Worktrees`
  guard removes every worktree and branch after each message, on errors and on Ctrl-C.
- `Agent::params` spreads the N across models and temperatures; a runtime `Middleware<ModelCall>`
  meters calls and tokens per model; `Retry` rides out rate limits.

## Run

```sh
cargo run -p fan-out                                            # ask, 4 engineers, the ledger
cargo run -p fan-out -- --n 10 --target ~/src/app               # ask 10 about another repository
cargo run -p fan-out -- --preset code --test "cargo test" --target ~/src/app
echo 1 | cargo run -p fan-out -- --preset code --task "Fix TASKS.md item 1."   # unattended
```

Flags: `--n N` (default 4), `--instructions TEXT` replaces the engineers' role, `--lead TEXT`
the lead's instructions, `--models mix|pro|fast` puts the engineers on `HARNESS_MODEL`,
`HARNESS_FAST_MODEL`, or alternates (default); temperatures spread from 0.2 to 1.0. In `code`,
engineers also cycle through four styles (minimal, test-first, refactor, polish), and at the pick
prompt `1` or `2` lands that variant, `none` drops them all, and anything else is the next
request. The provider comes from the environment as in `showcase-term`.

## Runs (MiMo, trimmed)

`ask` with `--n 10`, two messages. Each took 1–2 minutes and about 80k–100k tokens (2–3 cents).
The ten split on the follow-up exactly along the model mix: the five on `mimo-v2.6-pro` (odd
numbers) against the five on `mimo-v2.6-flash`.

```
» ask × 10 on /private/var/folders/.../fan-out-UDINR6
[eng-1] spawned
...
[eng-10] spawned
[eng-3] → search {"pattern":"currency"}
[eng-3] ✓ search TASKS.md:9: 4. Feature: multiple currencies. Entries may carry a currency (`EUR 12.50`); a conversion table
...
[lead] **Agreed by all 10:** add `currency: str = "USD"` to `Money` (money.py:5) and guard `__add__`/`__sub__` (money.py:10-14) against mismatched currencies; ...
[lead] **Disagreements:**
[lead] - **Where the currency lives on an entry:** Replies 1, 3, 4, 7, 8 add a currency field to `Entry` (book.py:8); Replies 2, 5, 6, 9, 10 keep it on `Money` only. The second is right — `Entry.amount` is already a `Money`, so a separate field duplicates state.
...
» 1m47s mimo-v2.6-flash: 23 calls, 39.6k in, 3.0k out; mimo-v2.6-pro: 21 calls, 32.7k in, 3.5k out
you> And which of those is the riskiest to change?
...
[lead] **Split 5–5.** Replies 1, 3, 5, 7, 9 say the `Money` dataclass change (money.py:4-14); Replies 2, 4, 6, 8, 10 say the `load`/`save` JSON format change (cli.py:11-29). Both sides' code facts check out, but the file-format change is the riskiest, for the reasons Replies 2/4/8/10 establish:
[lead] - **It can destroy data silently.** `save` (cli.py:23-29) rewrites the whole file on every `add` (cli.py:49). If the new `load` mis-detects the old plain-list shape — `for r in rows` (cli.py:18) iterates a dict's *keys* — the book loads empty and the next save overwrites the user's entries with no error.
...
» 0m47s mimo-v2.6-flash: 18 calls, 49.6k in, 2.7k out; mimo-v2.6-pro: 19 calls, 45.3k in, 3.5k out
```

`code` with four engineers on TASKS.md item 1: 2m38s and about 240k tokens (8 cents). The lead
left out the one-line fix with no test.

```
you> Fix TASKS.md item 1.
...
[eng-1] minimal    mimo-v2.6-pro t0.2  tests pass  1 file changed, 1 insertion(+), 1 deletion(-)
[eng-4] polish     mimo-v2.6-flash t1  tests pass  2 files changed, 24 insertions(+), 1 deletion(-)
[eng-3] refactor   mimo-v2.6-pro t0.7  tests pass  2 files changed, 22 insertions(+), 3 deletions(-)
[eng-2] test-first mimo-v2.6-flash t0.5  tests pass  3 files changed, 85 insertions(+), 3 deletions(-)
» 2m38s mimo-v2.6-flash: 21 calls, 93.7k in, 3.2k out; mimo-v2.6-pro: 25 calls, 138.1k in, 6.2k out
» #1  eng-4  2 files changed, 24 insertions(+), 1 deletion(-)
»     what: Makes `Book.month()` half-open (`start <= e.day < end`) so first-of-month entries appear in their month, and adds regression tests in `tests/test_book.py` for first-day inclusion, adjacent-month leakage, Dec→Jan rollover, and leap day.
»     why:  It is the minimal correct one-character-class fix paired with focused regression tests that cover every boundary the bug touches, with no unrelated changes.
» #2  eng-3  2 files changed, 22 insertions(+), 3 deletions(-)
»     what: Applies the same `start <= e.day < end` fix and adds three regression tests for first-day inclusion, next-month exclusion, and year rollover, while extracting the next-month date computation into a `_next_month()` helper.
»     why:  Correct and well-tested, but the helper extraction is a pure refactor the bug did not require, making the diff slightly larger than needed.
» trade-off: Picking variant 4 keeps the diff to the actual fix plus tight regression tests; variant 3 gains a slightly more readable month-boundary helper and a docstring clarification at the cost of touching code the bug didn't require.
pick 1 or 2, none, or a new request> 1
» landed eng-4
```
