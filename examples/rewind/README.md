# rewind

A coding agent that rewinds its own dead ends. When an attempt fails the check, the agent writes
a one-line lesson, git puts the files back, and its context is cut back to the task plus the
lessons, so the context stays small while the lessons pile up.

## What makes it work

- `Rewind`, a custom `Policy`: each attempt is `harness_policies::run_until_end_turn` under a
  `Turns` whose `max_turns` is `--turns` and whose `on_max_tokens` is `Fail`, so an attempt that
  runs out of turns (`Error::BudgetExceeded` on `turns`) or whose reply hits the output limit
  (`Error::UnexpectedStop(MaxTokens)`) is a dead end too. When the model ends its turn the check
  runs, and on a failure the policy rewinds with
  `Session::checkpoint_context(task prefix + lessons note)`, finding the task by `Arc::ptr_eq`.
- `Session::sample`: the lesson is drawn over the failed attempt's whole context with an extra
  question, and never appended.
- `Cx::record` with two `CustomEvent`s, `Lesson` and `Verdict`: durable, journaled by
  `JsonlJournal` in the agent's order, and read back from the event stream by the board.
- `ContextCheckpoint` and `ModelCallCompleted` events: the board's gauge of context size and
  tokens spent.
- `harness-tools` (`read_file`, `edit`, `write_file`, `bash`) scoped to the target, with
  credentials stripped from bash's environment (`BashOptions::remove_env`); `showcase-term`
  prints the stream.

## Run

```sh
cargo run -p rewind -- --turns 8         # the reliable demo: a rewind in every attempt that wanders
cargo run -p rewind                      # TASKS.md item 4 on a fresh git copy of the fixture
cargo run -p rewind -- --no-rewind       # baseline: failures go back into the same context
cargo run -p rewind -- --target DIR --task "..." --check "make test"
```

The defaults are `--attempts 4` and `--turns 30` model turns per attempt. With a tight turn
limit an attempt that wanders runs out of turns, which is a dead end too. The default scenario's
check is the fixture's tests plus `accept/test_currency.py`, which the agent cannot see; the
check fails after five minutes. `--thinking` shows the model's thinking, hidden by default. A
`--target` must be a clean git repository: failed attempts are undone with `git reset --hard`
and `git clean -fd`. The exit status is non-zero when no attempt passes. The provider comes from
the environment (`HARNESS_MODEL`, `ANTHROPIC_API_KEY` or `ANTHROPIC_AUTH_TOKEN`,
`ANTHROPIC_BASE_URL`), with `showcase-term`'s 16k output limit.

## A run

MiMo (`mimo-v2.6-pro`), `--turns 6 --attempts 2`, tool calls cut; 96k tokens. "spent" counts
every input token sent, cache reads included. Attempt 1 ran out of turns at 17k tokens of context;
the rewind cut it back to the task and one lesson, and attempt 2 restarted at 1.4k.

```text
» attempt 1 │ context █ 1.3k tok, 3 msgs │ spent 1.3k tok
» attempt 1 │ context ███ 3.5k tok, 9 msgs │ spent 6.4k tok
» attempt 1 │ context ███████████████ 15.3k tok, 13 msgs │ spent 21.6k tok
» attempt 1 │ context █████████████████ 17.2k tok, 17 msgs │ spent 54.7k tok
» ✗ attempt 1 failed:
»     The attempt used all 6 of its model turns.
» lessons:
»   1. I burned all turns polishing `money.py` and never updated `book.py`, `cli.py`, or tests;
»      next time implement rate storage, conversion, and CLI in one pass and run tests immediately.
» ⟲ rewind: context 19 → 3 messages, files reset
» attempt 2 │ context █ 1.4k tok, 4 msgs │ spent 73.9k tok
» attempt 2 │ context ██ 2.0k tok, 7 msgs │ spent 75.9k tok
» attempt 2 │ context ████████████████████ 20.3k tok, 9 msgs │ spent 96.2k tok
» ✗ attempt 2 failed:
»     A reply hit its output token limit before finishing.
» ✗ policy error: no attempt passed the check in 2
» 2 attempt(s), 1 lesson(s), 96.2k tokens spent; the model's context ends at 11 messages while
  the journal keeps all 33 records
```

That run failed: attempt 2 took its lesson ("implement the feature across `money.py`, `book.py`,
`cli.py`, and tests in one pass"), rewrote `money.py` in one reply, and was cut off at the 16k
output limit while writing the next file, the other dead end. With more attempts that cut-off
would have been rewound like the first.
