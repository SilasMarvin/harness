# tournament

N engineers race on the same task, each in its own git worktree of the target, with a mix of
models, temperatures and working styles. The first one whose `submit` comes back green wins: the
referee cancels every other engineer on the spot, wherever it is (mid model call, mid command,
mid edit) and shows the winning diff.

## What makes it work

- `Harness::endpoint`: the referee is an `Endpoint`, an inbox with an id and no agent. `submit` is
  a typed `Tool` whose call is `Cx::request` to it; the referee answers with `Endpoint::reply`
  (green) or `Endpoint::reply_error` (red, carrying the failures the engineer reads as its tool
  result).
- `Endpoint::cancel(id)`: on the first green the referee cancels each loser by id. Their model
  streams and tool calls (a running `bash`, say) stop at once, and any sub-agents with them.
- `Agent::params`: `ModelParams` gives each engineer its own model, temperature and provider
  `extra` (thinking off); `Agent::instructions` its style.
- A `Middleware<ToolCall>` (`Confine`) refuses `read_file`/`write_file`/`edit` paths outside the
  engineer's worktree; `bash` runs with the worktree as its directory.
- `TurnLimit::warn_within` tells an engineer to submit before it runs out of turns; `Retry` on the
  runtime rides out rate limits from four engineers calling at once.
- `Harness::subscribe`: the scoreboard is built from `ModelCallCompleted` (turns, tokens),
  `ToolCallRequested`/`ToolCallCompleted` and `ToolInputDelta` (what each engineer is doing, down
  to how many characters of an edit it had typed when it was cancelled). `showcase_term::print`
  streams everything else.

The referee judges a copy of the worktree without its `.git`, adds its hidden acceptance tests
(`referee/test_referee_budget.py` for the default task) and runs the test command there, so an
engineer never sees or edits them. An engineer that ends its turn without submitting is judged
too.

## Run

```sh
cargo run -p tournament                       # TASKS.md item 3 on a fresh copy of the ledger
cargo run -p tournament -- --n 3 --apply      # three engineers; fast-forward the target to the winner
cargo run -p tournament -- --target ~/src/app --test "cargo test" --hidden accept.rs "<task>"
```

`HARNESS_MODEL` drives two of every four engineers and `HARNESS_FAST_MODEL` the other two; the
provider comes from the environment as in `showcase-term`. Worktrees go to a temporary
directory and are removed at the end, on an error and on Ctrl-C; only the winner's branch is
kept in the target.

## A run (MiMo, trimmed)

In five MiMo runs of the default task, four had a winner, between 0m56s and 1m26s, always on its
first submit; in the fifth, two engineers died on rate limits (before `Retry`) and one looped into
the turn limit. Losers are usually cancelled mid model call, as below; once in the four the cut
caught one typing a tool call: `✗ eng-4 cancelled mid typing bash: 67 chars (turn 5)`.

```
» judge: `python3 -m unittest discover -s tests` + hidden tests
[eng-1] spawned
...
[eng-2] → bash {"command":"cd /private/var/folders/.../tournament-PLCC7O/eng-2 && python3 -m unittest d…
[eng-2] ✓ bash {"exit_code":0,"timed_out":false,"stdout":"........F...EEEEEEE....\n=====================…
[eng-3] All tests pass and CLI behavior is verified end-to-end (including legacy file format loading and the first-of-month entry
[eng-3]  now appearing in `--month` reports). Submitting.
[eng-3] → submit {}
» referee: eng-3 is GREEN
» eng-3 wins at 0m56s. Cancelling 3 engineer(s):
»   ✗ eng-1 cancelled mid model call (turn 3)
»   ✗ eng-2 cancelled mid model call (turn 12)
»   ✗ eng-4 cancelled mid model call (turn 6)
[eng-2] ✗ model call failed: cancelled
[eng-1] ✗ model call failed: cancelled
[eng-4] ✗ model call failed: cancelled
[eng-2] ✗ cancelled
[eng-4] ✗ cancelled
[eng-1] ✗ cancelled
» scoreboard at 0m56s
»   eng-1    minimal     mimo-v2.6-flash  t0.2   2 turns    3.7k tok  0 submits  -       cancelled
»   eng-2    test-first  mimo-v2.6-pro    t0.5  11 turns   66.0k tok  0 submits  -       cancelled
»   eng-3    refactor    mimo-v2.6-pro    t0.9  11 turns   59.1k tok  1 submits  green   WON
»   eng-4    speedrun    mimo-v2.6-flash  t1.0   5 turns   14.7k tok  0 submits  -       cancelled
[eng-3] ✓ submit GREEN: you won. The other engineers have been stopped. Reply with one line on what you did, and stop.
» winning diff (eng-3, branch tournament-PLCC7O/eng-3):
 ledger/book.py       | 31 ++++++++++++++++++++++++++++---
 ledger/cli.py        | 22 +++++++++++++++++++---
 tests/test_budget.py | 46 ++++++++++++++++++++++++++++++++++++++++++++++
 3 files changed, 93 insertions(+), 6 deletions(-)
...
» applied: /private/var/folders/.../tournament-Cesr38 is now at tournament-PLCC7O/eng-3
```
