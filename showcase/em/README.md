# em

You work with an engineering manager. The EM has no file tools: it sends read-only scouts to learn
the repository, settles scope with you, proposes a numbered plan with acceptance checks, and only
after you `/approve` it has engineers with edit tools build it step by step, reviewing each diff
against the plan and [Ponytail](https://github.com/DietrichGebert/ponytail).

## What makes it work

- Role separation by tool set: the `em` agent holds `scout`, `propose_plan` and `build`; scouts
  hold `ReadFileTool` and `grep` and `list` (typed tools that run `git grep` and `git ls-files`
  with fixed arguments, no shell); engineers hold `ReadFileTool`, `EditTool`, `WriteFileTool`
  and `BashTool`.
- Sub-agents as tools: `scout` and `build` are `Tool`s that `cx.spawn(agent, Lifetime::Call)`
  named `Chat` agents (`scout-1`, `engineer-2`) and return their reports; one `scout` call runs
  its questions in parallel. Each `Chat` caps its model calls with `Turns::max_turns`.
- The gate is in the harness, not the prompt: `propose_plan` writes the plan to a `Board` shared
  with `main`, `/approve` approves that version, and `build` refuses unless the current version is
  approved. A new plan withdraws the approval.
- `build` reports what the engineer cannot fake: the step's diff (`git write-tree` through a
  scratch index before and after, so your own index is left alone) and the test command's result.
  The EM sends a step back by calling `build` again with `feedback` (an `Option<String>`).
- The EM is `Service::new(Chat)`, which `main` talks to through an `Endpoint` request per line;
  `showcase-term` prints who is talking, and `Retry` on the runtime absorbs rate limits.

## Run

```sh
cargo run -p em                                   # a fresh git copy of the ledger fixture
cargo run -p em -- --repo DIR --test "cargo test" # your own git repository
cargo run -p em -- --task "Fix TASKS.md item 1" < answers.txt   # unattended
```

`/approve`, `/plan`, `/quit`. `--thinking` shows the models' thinking. The EM runs on
`HARNESS_MODEL`, and scouts and engineers on `HARNESS_FAST_MODEL`;
[`examples/README.md`](../../examples/README.md) lists the environment variables. Ponytail's rules
are embedded verbatim, as `src/ponytail.md`, from Ponytail's `skills/ponytail/SKILL.md`, under its
MIT license ([`PONYTAIL_LICENSE`](PONYTAIL_LICENSE)).

## Observed

Observed 2026-10-14 on Xiaomi MiMo v2.6. The approval gate shows often: when the user answers a
plan without `/approve`, the EM tends to call `build` anyway and gets `not approved`. A send-back
is rarer: in six recorded runs the EM sent a step back with `feedback` once, for a real defect (a
trailing blank CSV row), not gold-plating, and no run had an engineer add something the plan did
not ask for.

A run with pro as the EM and flash as scouts and engineers, on TASKS.md item 1, answers piped
(trimmed). The first answer was not `/approve`, and the EM's `build` was refused:

```
» you> TASKS.md item 1, the month filter bug.
[em] → scout {"questions":["What does TASKS.md item 1 say verbatim about the month filter bug?","Where is the month filter implemente…
[scout-2] → grep {"pattern":"month"}
[scout-2] **Filter logic:** `ledger/book.py:36-40` — `Book.month()` builds `start = date(year, month, 1)` and `end = next-month
          first`, returning `Book([e for e in self.entries if start < e.day < end])` (exclusive bounds, so day 1 is dropped — TASKS.md:3).
[scout-3] **Only one test covers the month filter:** `tests/test_book.py:20-21` …
[em] Scout found the root cause: `Book.month` (ledger/book.py:40) filters with `start < e.day < end`, strict on both ends, so an
     entry on the 1st is dropped. …
[em] Two steps: fix the comparison bounds, add the regression test. Approve and I'll build it.
» plan v1
» 1. In ledger/book.py `Book.month`, change the filter to the half-open interval `start <= e.day < end` …
» 2. Add one regression test in tests/test_book.py: an entry on the first of a month shows up in that month's filter and not in
»    the neighbouring ones …
/approve, or say what to change> Just the fix and one regression test. Nothing else.
[em] → build {"step":1}
[em] ✗ build not approved: the user has not approved the current plan. Propose it with propose_plan, end your turn, and wait for /app…
[em] → propose_plan {"goal":"Fix `report --month` dropping entries on the first of the month — fix plus one regression test, nothing else.",…
[em] Scope locked: one-line fix, one regression test. Waiting on /approve.
/approve, or say what to change> /approve
» plan v2 approved
[em] → build {"step":1}
[engineer-1] - Changed `ledger/book.py` `Book.month` filter from `start < e.day < end` to `start <= e.day < end` (one line, nothing else).
[engineer-1] - Skipped: the regression test in tests/test_book.py — that is step 2 of the plan, not this step.
[em] Step 1 is clean — one-line diff, tests pass. Building step 2.
[em] → build {"step":2}
[engineer-2] Test result: `python3 -m unittest discover -s tests` → 8 tests, OK; reverting the fix makes the new test fail (0 != 1),
             fix restored afterwards.
[em] Done. `Book.month` (ledger/book.py:40) now uses `start <= e.day < end`, so a 2026-04-01 rent payment lands in April's report
     and still stays out of March and May. …
```
