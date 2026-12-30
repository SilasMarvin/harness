import Machine.Interrupts

/-!
# What it is to drop a dispatch
-/

namespace Machine

open History

/-- After `before`, the input `i` drops the dispatch `op`: that was asked for and has no answer, and
the driver drops it or the policy returned. -/
structure Abandons (before : List Event) (op : Nat) (i : Input) : Prop where
  dispatch : ∃ max, brought before op = some (.begin op (.dispatch max))
  taken : op ∈ admitted before
  unanswered : op ∉ replies before
  drops : i = .drop op ∨ i = .returned

/-- The entries `es` go on from `before`, and one that they add answers `call`. -/
def AnsweredSince (before : List Entry) (call : Nat) (es : List Entry) : Prop :=
  ∃ since, es = before ++ since ∧ ∃ e ∈ since, e.answers call

end Machine
