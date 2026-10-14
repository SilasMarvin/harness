# em

You work with an engineering manager. The EM has no file tools: it sends read-only scouts to learn
the repository, settles scope with you, proposes a numbered plan with acceptance checks, and only
after you `/approve` it has engineers with edit tools build it step by step, reviewing each diff
against the plan and [Ponytail](https://github.com/DietrichGebert/ponytail).

## What makes it work

- Role separation by tool set: the `em` agent holds `scout`, `propose_plan` and `build`; scouts
  hold `read_file`, `grep` and `list` (typed tools that run `git grep` and `git ls-files` with
  fixed arguments, no shell); engineers hold `read_file`, `edit`, `write_file` and `bash`.
- Sub-agents as tools: `scout` and `build` are `Tool`s that `Cx::spawn` named `Chat` agents
  (`scout-1`, `engineer-2`) and return their reports; one `scout` call runs its questions in
  parallel.
- The gate is in the harness, not the prompt: `propose_plan` writes the plan to a `Board` shared
  with `main`, `/approve` approves that version, and `build` refuses unless the current version is
  approved. A new plan withdraws the approval.
- `build` reports what the engineer cannot fake: the step's diff (`git write-tree` through a
  scratch index before and after, so your own index is left alone) and the test command's result.
  The EM sends a step back by calling `build` again with `feedback`.
- The EM is a `Service` agent that `main` talks to through an `Endpoint` request per line;
  `showcase-term` prints who is talking, and `Retry` on the runtime absorbs rate limits.

## Run

```sh
cargo run -p em                                   # a fresh git copy of the ledger fixture
cargo run -p em -- --repo DIR --test "cargo test" # your own git repository
cargo run -p em -- --task "Fix TASKS.md item 1" < answers.txt   # unattended
```

`/approve`, `/plan`, `/quit`. `--thinking` shows the models' thinking. The EM uses
`HARNESS_MODEL`, scouts and engineers `HARNESS_FAST_MODEL` (or `HARNESS_MODEL`), on the
Anthropic-compatible API at `ANTHROPIC_BASE_URL` with `ANTHROPIC_API_KEY` or
`ANTHROPIC_AUTH_TOKEN`. Ponytail's rules are embedded verbatim from `skills/ponytail/SKILL.md`
under its MIT license ([`PONYTAIL_LICENSE`](PONYTAIL_LICENSE)).

## A run

MiMo v2.6 pro as the EM, flash as scouts and engineers, on TASKS.md item 2 (trimmed):

```
you> TASKS.md item 2, the CSV report.
[em] → scout {"questions":["What does TASKS.md say exactly, especially item 2? Quote the full item …
[scout-1] → grep {"pattern":"TASKS.md"}
[scout-3] → grep {"pattern":"csv|CSV|export|report|Report|Export"}
[scout-3] → read_file {"file_path":"ledger/cli.py"}
[scout-3] **No CSV generation or export code exists in the repo.** …
[em] Scout findings: `report` is `Book.report()` (ledger/book.py:42) plus a `--month` flag
     (ledger/cli.py:42-43); amounts are integer cents in `Money`, tests are stdlib `unittest`. Nothing CSV exists yet.
[em] Calls I'm making unless you object: the output includes the `category,amount` header, the balance
     row is labeled `balance`, and `--csv` composes with `--month`. …
[em] Plan's up — two steps: `Book.report_csv()` + exact-output test, then the `--csv` flag + one CLI
     test. Approve and I'll build it.
» plan v1
» 1. Add `Book.report_csv() -> str` in ledger/book.py: header row, then one row per `by_category()` entry, …
» 2. In ledger/cli.py add `--csv` to the `report` subparser … No other changes.
/approve, or say what to change> /approve
» plan v1 approved
[em] → build {"step":1}
[engineer-1] Added `Book.report_csv()` … All 8 tests pass.
[em] Step 1 accepted: `report_csv()` with sign-aware integer formatting, exact-output test, 8 tests green.
[em] → build {"step":2}
[engineer-2] Changed `ledger/cli.py`: added `--csv` … Note: output ends with a blank line because
     `report_csv()` already ends in `\n` and `print` adds another (per plan); the test rstrips newlines …
[em] Step 2 has one wart: `print(book.report_csv())` adds a blank trailing line after the final CSV row,
     and the test papered over it with a comment. A trailing empty row is wrong for CSV. Sending it back.
[em] → build {"step":2,"feedback":"Fix the trailing blank line: `print(book.report_csv(), end=\"\")` …
[engineer-3] Changed `ledger/cli.py` report dispatch to `print(book.report_csv(), end="")` … Tightened
     `tests/test_cli.py` to assert full stdout equality with the expected CSV.
[em] Step 2 accepted. Done. …
[em] Rejected along the way: a double trailing newline from `print()` plus a comment explaining it.
```

A send-back is not the usual run: in five recorded runs the EM sent a step back with `feedback`
once, this one (one earlier attempt failed on a nullable `feedback` schema MiMo cannot call). It caught a real defect, not gold-plating; no run so far has had an engineer add
something the plan did not ask for. The approval gate shows more often: when the user answers a
plan without `/approve`, the EM tends to call `build` anyway and gets `not approved`.
