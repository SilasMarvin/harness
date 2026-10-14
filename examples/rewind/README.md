# rewind

A coding agent that rewinds its own dead ends. When an attempt fails the check, the agent writes
a one-line lesson, git puts the files back, and its context is cut back to the task plus the
lessons, so the context stays small while the lessons pile up.

## What makes it work

- `Rewind`, a custom `Policy`: it drives the `Session` with `build_request` / `step`, runs the
  check when the model ends its turn, and on a failure rewinds with
  `Session::checkpoint_context(task prefix + lessons note)`, finding the task by `Arc::ptr_eq`. An
  attempt that runs out of turns, or whose reply hits the output limit, is a dead end too.
- `Session::sample`: the lesson is drawn over the failed attempt's whole context with an extra
  question, and never appended.
- `Cx::record` with two `CustomEvent`s, `Lesson` and `Verdict`: durable, journaled by
  `JsonlJournal` in the agent's order, and read back from the event stream by the board.
- `ContextCheckpoint` and `ModelCallCompleted` events: the board's gauge of context size and
  tokens spent.
- `harness-tools` (`read_file`, `edit`, `write_file`, `bash`) scoped to the target, with
  credentials stripped from bash's environment; `showcase-term` prints the stream.

## Run

```sh
cargo run -p rewind -- --turns 8         # the reliable demo: a rewind in every attempt that wanders
cargo run -p rewind                      # TASKS.md item 4 on a fresh git copy of the fixture
cargo run -p rewind -- --no-rewind       # baseline: failures go back into the same context
cargo run -p rewind -- --target DIR --task "..." --check "make test"
```

With the defaults (`--attempts 4`, `--turns 30` model turns per attempt) MiMo pro rewound in 2
of 3 runs and passed its first attempt in the third. With a tight turn limit an attempt that
wanders runs out of turns, which is a dead end too: both runs at `--turns 6` and `--turns 8`
rewound after attempt 1. The default scenario's
check is the fixture's tests plus `accept/test_currency.py`, which the agent cannot see; the
check fails after five minutes. `--thinking` shows the model's thinking, hidden by default. A
`--target` must be a clean git repository: failed attempts are undone with `git reset --hard`
and `git clean -fd`. The exit status is non-zero when no attempt passes. The provider comes from
the environment (`HARNESS_MODEL`, `ANTHROPIC_API_KEY` or `ANTHROPIC_AUTH_TOKEN`,
`ANTHROPIC_BASE_URL`).

## A run

MiMo (`mimo-v2.6-pro`), `--turns 8 --attempts 3`, tool calls cut. "spent" counts every input
token sent, cache reads included. Context climbs to about 28k in each attempt and drops back to
1.4k at each rewind, while the lessons pile up.

```text
» attempt 1 │ context █ 1.3k tok, 3 msgs │ spent 1.3k tok
» attempt 1 │ context ████████████████████████ 24.4k tok, 14 msgs │ spent 31.6k tok
» attempt 1 │ context ████████████████████████████ 28.1k tok, 22 msgs │ spent 138.9k tok
» ✗ attempt 1 failed:
»     The attempt used all 8 of its model turns.
» lessons:
»   1. I over-engineered lenient loaders and extras instead of testing early; next time make
»      minimal edits to money/book/cli for currencies and rates, then immediately run the test suite.
» ⟲ rewind: context 25 → 3 messages, files reset
» attempt 2 │ context █ 1.4k tok, 4 msgs │ spent 168.8k tok
» attempt 2 │ context ██████████████████████ 23.0k tok, 21 msgs │ spent 297.2k tok
» ✗ attempt 2 failed:
»     The attempt used all 8 of its model turns.
» lessons:
»   1. I over-engineered lenient loaders and extras instead of testing early; …
»   2. I burned my last turns on extra edge-case sanity checks after all tests already passed;
»      next time run the suite once and immediately reply with the summary.
» ⟲ rewind: context 24 → 3 messages, files reset
» attempt 3 │ context █ 1.4k tok, 4 msgs │ spent 321.9k tok
» attempt 3 │ context ███████████████████ 19.7k tok, 18 msgs │ spent 398.8k tok
» ✗ attempt 3 failed:
»     ERROR: test_missing_rate_is_an_error_naming_the_currency (test_currency.CurrencyAcceptance)
»     ValueError: no conversion rate for GBP
»     FAILED (errors=1)
» ✗ policy error: no attempt passed the check in 3
» 3 attempt(s), 2 lesson(s), 398.8k tokens spent; the model's context ends at 18 messages while
  the journal keeps all 70 records
```

That run failed: attempt 3 finished in time but missed the hidden missing-rate test. In an
earlier default run (30 turns) the same test failed attempt 1, its lesson ("catch the
missing-rate `ValueError` in the CLI and exit non-zero naming the currency") went into attempt 3,
and attempt 3 passed. The `--no-rewind` baseline hit the output limit on its first reply and
carried that 32k-token reply in its context through every later turn (37.5k → 45.8k tokens).
