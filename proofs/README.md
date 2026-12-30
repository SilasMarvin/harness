# Proofs about harness-kernel

[Aeneas](https://github.com/AeneasVerif/aeneas) translates `crates/harness-kernel` to Lean, and the
proofs here are about that translation. They cover the history rules, `rules.rs` and `ids.rs`: which
entries may follow which, and what a journal replays to. The state machine, `step`, is translated
but nothing is proved about it.

```sh
mise run prove            # check that the translation is current, and the proofs
mise run prove --update   # after a change to the kernel: rewrite the translation, then check
```

## What is proved

The rules are stated in [`History/Rules.lean`](History/Rules.lean), over plain lists and numbers and
without reference to the code. [`History/Theorems.lean`](History/Theorems.lean) relates them to the
translated functions, for every history that `new`, `restore` and `apply` can give and for inputs of
any size a `Vec` can hold.

| | Theorems |
|---|---|
| `check`, `apply`, `restore` and `replay` return: no panic, overflow or endless loop | `check_total`, `apply_total`, `restore_total`, `replay_total` |
| They accept exactly what the rules allow; a refused entry changes nothing | `check_exact`, `apply_exact`, `applyAll_exact`, `restore_exact`, `refused` |
| The fields of `History` are what their docs say | `open_means`, `parked_means`, `turns_means`, `is_empty_means`, `ends_in_reply_means`, `is_interrupted_means` |
| Replaying a legal journal, whole or from its newest checkpoint, gives the state that wrote it | `replay_legal`, `replay_legal_suffix` |
| What precedes the newest checkpoint does not affect a resume | `replay_ignores_before` |
| Which journals `replay` accepts, and which entry it names when it refuses | `replay_exact_without`, `replay_exact`, `replay_accepts_an_end`, `replay_refuses_at`, `replay_refuses_from` |
| A tool use has at most one result, and only tool messages come between | `one_result`, `result_has_use`, `only_tools_between` |
| A model reply never follows an open call | `reply_after_answers` |

The code has one size limit: a turn past `u32::MAX` is refused, which the rules state as `maxTurns`.

What the theorems do not say:

- `replay` reads nothing before the newest checkpoint, so it accepts a journal whose earlier entries
  are illegal, or whose newest checkpoint does not carry on the turn count, the reply or the
  interrupt that they imply.
- `restore` accepts an empty checkpoint that claims turns, which no agent writes
  (`empty_checkpoint_with_turns`).
- The rules do not look at an interrupt's `note`, nor at where `Spawned` and `Finished` come.
- Which `Rule` a refused entry is reported with is not related to that rule's docs.

## What is assumed

- Lean's kernel is sound, with its three standard axioms: `propext`, `Classical.choice` and
  `Quot.sound`. [`Check.lean`](Check.lean) fails if anything here uses another, `sorry` included.
- Charon and Aeneas translate the crate faithfully, and Aeneas's Lean library describes the parts of
  the Rust standard library the kernel uses, such as `Vec::push`. Allocation always succeeds.
- The compiler that builds the crate agrees with the nightly that Charon reads it with.
- Mathlib's prebuilt files match their sources. The proofs do not use Mathlib, but Aeneas's library
  does.
- The derived impls that [`charon-exclude`](charon-exclude) names, which Aeneas does not accept, are
  left out of the translation. The kernel's logic does not use them.
- The driver gives the kernel the messages that are really journaled, whole and in order, and equal
  ids for equal tool-use strings only.

## Layout

| | |
|---|---|
| `Generated/` | What Aeneas writes. Never edited by hand |
| `History/Rules.lean` | The rules |
| `History/View.lean` | How a value of the translated types reads as one of the rules' |
| `History/Theorems.lean`, `History/Consequences.lean` | The theorems about the code, and what the rules alone imply |
| `History/Examples.lean` | Small legal and illegal journals, to check the rules by |
| `History/Model.lean`, `History/Exact.lean` | The kernel's history over plain lists, and the proof that it keeps the rules |
| `History/Loops.lean`, `History/Refine.lean`, `History/Replay.lean` | The proof that each translated function returns what the model does |
| `Check.lean` | The exported theorems, and the check of what they rest on |

A change to the Rust code that keeps its behaviour needs changes in `Refine` and `Replay` only.
`Refine.append_step`, `replace_step` and `apply` say that a step keeps what a history means, and
`Loops.loop_iter` proves what a `for` loop over a slice returns; both are for proofs about more of
the kernel.

The tools' versions and checksums are in [`mise/tasks/prove`](../mise/tasks/prove). To move to a new
Aeneas release, change them there, take `lean-toolchain` and the Mathlib revision from the release's
`backends/lean`, and run `mise run prove --update`. After `prove` has run once, an editor with the
Lean extension works in this directory.
