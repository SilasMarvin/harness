# best-of-four

Every request you type is done four times, by four engineers with different models,
temperatures and working styles, each in its own git worktree of the target. When all four are
done, a lead agent reads the diffs, test results and summaries, and presents its top two with the
trade-off between them; the one you pick lands on the target and the next request builds on it.

## What makes it work

- `Harness::spawn` four times on one `Harness`: the engineers run in parallel, and
  `AgentHandle::join` collects each one's summary.
- `Agent::params`: `ModelParams` gives each engineer its own model, temperature and provider
  `extra` (thinking off, so the temperature applies); `Agent::instructions` its style.
- A `Middleware<ToolCall>` (`Confine`) refuses `read_file`/`write_file`/`edit` paths outside the
  engineer's worktree; `bash` runs with the worktree as its directory.
- `StructuredOutput<Ranking>` for the lead, with a `check` that it ranks exactly two variants that
  changed something.
- `TurnLimit::warn_within` tells an engineer to wrap up before it runs out of turns; `Retry` on the
  harness rides out rate limits from four engineers calling at once.
- `Harness::subscribe`: `showcase_term::Printer` streams the engineers (and hides the lead), and a
  tally of `ModelCallCompleted` and `AgentFinished` gives each one's turns, tokens and time.

The harness commits each worktree's changes on its own branch and runs the test command there.
Picking a variant fast-forwards the target to that branch. A round's worktrees and branches are
removed when it ends, on an error and on Ctrl-C.

## Run

```sh
cargo run -p best-of-four                                       # on a fresh copy of the ledger
cargo run -p best-of-four -- --target ~/src/app --test "cargo test"
echo 1 | cargo run -p best-of-four -- --task "Fix TASKS.md item 1."   # unattended
```

At `request>` type what you want done. At the pick prompt, `1` or `2` lands that variant, `none` or
an empty line drops them all, and anything else is the next request. `HARNESS_MODEL` drives the
lead and two engineers, `HARNESS_FAST_MODEL` the other two; the provider comes from the
environment as in `showcase-term`.

## A run (MiMo, trimmed)

Two rounds on the ledger: TASKS.md item 1, then item 2 on top of the pick. A bug fix round takes
1m30s to 3m30s and about 110k–140k tokens, set by the slowest engineer; a feature round took 6m
to 8m and 300k–450k tokens.

```
request> Fix TASKS.md item 1.
[eng-1] spawned
...
[eng-3] I found the bug: `book.month()` uses strict `start < e.day < end`, excluding entries on the 1st. Let me fix it.
[eng-3] → edit {"file_path":"/private/var/folders/.../best-of-four-s9WQ35/eng-3/ledger/book.py","edits"…
[eng-2] Tests fail as expected (5 failures, all first-of-month drops). Now fix `Book.month` to use a half-open interval `[start, end)`:
...
[eng-1] minimal    mimo-v2.6-flash  1m02s  7 turns  17.3k tok  tests pass  1 file changed, 1 insertion(+), 1 deletion(-)
[eng-2] test-first mimo-v2.6-pro    0m46s 10 turns  39.1k tok  tests pass  2 files changed, 51 insertions(+), 1 deletion(-)
[eng-3] refactor   mimo-v2.6-pro    0m47s  8 turns  36.1k tok  tests pass  2 files changed, 6 insertions(+), 1 deletion(-)
[eng-4] polish     mimo-v2.6-flash  3m07s 11 turns  43.6k tok  tests pass  1 file changed, 3 insertions(+), 2 deletions(-)
» round 3m29s, 140.1k tokens (lead 4.0k)
» #1  eng-3 (refactor, mimo-v2.6-pro)  2 files changed, 6 insertions(+), 1 deletion(-)
»     what: Fixes `Book.month` to a proper half-open range `start <= e.day < end` and adds one focused regression test in `tests/test_book.py` asserting a 2026-04-01 entry appears in April's month and report.
»     why:  It is the correct minimal fix paired with exactly one targeted regression test, with 8 tests passing and no unnecessary restructuring.
» #2  eng-2 (test-first, mimo-v2.6-pro)  2 files changed, 51 insertions(+), 1 deletion(-)
»     what: Applies the same one-line `start <= e.day < end` fix and adds `tests/test_month.py` with 6 tests covering first-of-month inclusion, isolation from 2026-03-31 and 2026-05-01, December→January rollover, and the monthly report output (13 tests, all passing).
»     why:  It is equally correct and gives the broadest boundary coverage of any variant, but the 51-line test file goes beyond what the one-line bug requires.
» trade-off: Picking variant 3 over variant 2 keeps the diff smallest and focused on the exact bug, but leaves the December rollover and adjacent-month exclusion behavior untested. Variant 2 buys fuller boundary regression coverage at the cost of a much larger test addition.
pick 1 or 2, none, or a new request> 1
» landed eng-3 (refactor): 2 files changed, 6 insertions(+), 1 deletion(-)
request> Do TASKS.md item 2: report --csv.
...
» #1  eng-1 (minimal, mimo-v2.6-flash)  5 files changed, 24 insertions(+), 1 deletion(-)
»     what: Adds Money.plain() for unformatted decimals, Book.report_csv() emitting sorted category,amount rows with balance,<total> last, and a --csv flag on report that composes with --month, plus two focused tests.
...
```
