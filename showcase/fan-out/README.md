# fan-out

You chat with a lead agent that sends every request to N sub-agents at once, waits for all of
them, and answers from their N replies. Define one sub-agent, set N: the `ask` preset fans a
question out to read-only engineers and merges their answers; the `code` preset has each engineer
change the code in its own git worktree, and the variant you pick of the lead's top two lands.

## What makes it work

- `Service::new(Arc::new(FanOut))`: the lead is a `harness_policies::Service`, which reads its
  inbox, appends each delivery to the history as a message, runs the inner policy on it, and
  answers the `Endpoint::request` that sent it. `FanOut<P>` (about 60 lines in `src/lib.rs`) is that inner
  policy: it builds N `Agent`s from a template closure `Fn(index) -> Agent`, spawns them with
  `Cx::spawn(agent, Lifetime::Agent)` so they are its children (cancelling the lead cancels
  them), joins them with `AgentHandle::join`, appends their replies as one user message with
  `Session::push`, and runs its fan-in policy `P` on the session. No model decides to fan out,
  and no forced `tool_choice` is involved.
- The fan-in is any `Policy`: `Chat` for `ask`, `StructuredOutput<Ranking>` for `code`, whose
  `check` only accepts variants that changed something.
- The lead keeps one conversation; the sub-agents' prompt carries the lead's previous answer
  (`Session::last_reply`) so follow-ups work.
- `ask` engineers have `ReadFileTool` and a typed `Tool` (`search`, with `Option` fields) that
  lists files or finds lines; no shell, no edits.
- `code` engineers run under a policy that wraps `Chat` and, when it returns, commits the
  worktree, runs the tests there, and replies with summary, test result and diff. A
  `Middleware<ToolCall>` (`Confine`) refuses file paths outside the worktree, `BashTool` gets an
  environment without credentials, and a `Worktrees` guard removes every worktree and branch
  after each message, on errors and on Ctrl-C.
- Those commits run none of the user's hooks and are not signed. Landing a variant commits it again
  in its worktree with the user's hooks, signature and identity (the author stays `fan-out`), then
  fast-forwards the target to that. If either step fails nothing lands, and the message names the
  engineer's commit, to `git cherry-pick`.
- The template gives each of the N its own provider and `Agent::params`, which spread them across
  models and, with `--temperatures`, temperatures; `TurnWarning` tells each engineer when the turns
  of its `TurnLimit` run out; a runtime `Middleware<ModelCall>` meters calls and tokens per
  `Provider::model`; `Retry` rides out rate limits.

## Run

```sh
cargo run -p fan-out                                            # ask, 4 engineers, the ledger
cargo run -p fan-out -- --n 10 --target ~/src/app               # ask 10 about another repository
cargo run -p fan-out -- --preset code --test "cargo test" --target ~/src/app
echo 1 | cargo run -p fan-out -- --preset code --task "Fix TASKS.md item 1."   # unattended
```

Flags: `--n N` (default 4), `--instructions TEXT` replaces the engineers' role, `--lead TEXT` the
lead's instructions, `--models mix|pro|fast` puts the engineers on `HARNESS_MODEL`,
`HARNESS_FAST_MODEL`, or alternates (default). `--temperatures` spreads the engineers over
temperatures from 0.2 to 1.0, with `ModelParams::disable_thinking` so that they apply; newer Claude
models refuse both settings, and every engineer then fails. In `code`, engineers also cycle through
four styles (minimal, test-first, refactor, polish), and at the pick prompt `1` or `2` lands that
variant, `none` drops them all, and anything else is the next request.
[`examples/README.md`](../../examples/README.md) lists the environment variables.

## Observed

Observed 2026-10-14 on Xiaomi MiMo v2.6, with the spread of temperatures, trimmed. `ask` with `--n
3`, two requests: 1m31s and 27k tokens, then 38s and 20k tokens. The lead settled the engineers'
disagreements from the code they quoted, and on the follow-up, which reached the engineers with its
previous answer, it refused to invent a ranking the replies did not support.

```
» ask × 3 on /private/var/folders/.../fan-out-NmKhMy
you> Where does the ledger parse amounts, and what input does it reject?
[eng-1] spawned
...
[eng-2] → search {}
[eng-3] → search {"pattern":"parse","path":"/private/var/folders/.../fan-out-NmKhMy"}
...
[lead] **Where:** `parse_money()` in `ledger/money.py:25-36`, invoked by the CLI `add` command at `ledger/cli.py:48`. ...
[lead] **What it rejects:** nothing deliberately. All three confirm there is no validation or error path anywhere in the repo; malformed input is only rejected incidentally by `int()` at `money.py:35` raising a bare `ValueError` (uncaught by the CLI)
[lead] **Disagreements, settled by the agreed code shape:**
[lead] - Empty input: Reply 1 says `""` → `Money(0)`; Reply 3 says `""` raises; ... Reply 1 is right — the fraction is padded to two digits at money.py:30-34 *before* `int()` at line 35 ...
[lead] - `"1-2"` → 1200¢ (Reply 2): contradicts the sign handling the others quote — `lstrip("+-")` at money.py:29 strips from the left only, so a mid-string `-` stays and `int("1-2")` raises. ...
» 1m31s mimo-v2.6-flash: 5 calls, 9.1k in, 471 out; mimo-v2.6-pro: 9 calls, 13.6k in, 4.0k out
you> Which of those rejections is least tested?
...
[lead] **All three agree: there is no "least tested" rejection — rejection coverage is uniformly zero.** The only `parse_money` tests are three happy-path assertions in `tests/test_money.py:7-10` ...
[lead] The replies diverge only on how to break the tie, and that's speculation, not evidence ...
» 0m38s mimo-v2.6-flash: 3 calls, 4.6k in, 511 out; mimo-v2.6-pro: 7 calls, 13.6k in, 1.3k out
```

`code` with two engineers on TASKS.md item 1: 3m25s and about 115k tokens. Both made
the same one-line fix; the lead ranked the one with regression tests first, and it landed.

```
you> Fix TASKS.md item 1.
...
[eng-1] minimal    mimo-v2.6-pro t0.2  tests pass  1 file changed, 1 insertion(+), 1 deletion(-)
[eng-2] test-first mimo-v2.6-flash t1.0  tests pass  3 files changed, 58 insertions(+), 3 deletions(-)
» 3m25s mimo-v2.6-flash: 16 calls, 89.1k in, 2.3k out; mimo-v2.6-pro: 8 calls, 22.2k in, 1.3k out
» #1  eng-2  3 files changed, 58 insertions(+), 3 deletions(-)
»     what: Fixes `Book.month` to use `start <= e.day < end` so first-of-month entries land in the right month, adds six regression tests covering month boundaries, year rollover and the rent scenario, and marks TASKS.md item 1 fixed.
»     why:  It delivers the same one-line correct fix as variant 1 but proves it with regression tests that fail before and pass after, making the bug genuinely locked down.
» #2  eng-1  1 file changed, 1 insertion(+), 1 deletion(-)
»     what: Changes only the `Book.month` filter from `start < e.day < end` to `start <= e.day < end`, letting a 2026-04-01 rent entry appear in April's report.
»     why:  It is the identical, perfectly minimal core fix with all existing tests passing, but it adds no regression coverage for the boundary bug it repairs.
» trade-off: Picking variant 2 over variant 1 gets you regression tests that prevent the boundary bug from returning, at the cost of extra scope: ...
pick 1 or 2, none, or a new request> 1
» landed eng-2
```
