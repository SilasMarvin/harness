import Machine.Sound

/-!
# Every action keeps what `Sound` says about the operations
-/

namespace Machine.State

open History

variable {i : Input} {n m : Nat} {s s' : State} {h h' : Option Held}

theorem dropped_act (a : Act i n m s h s' h') (k : Sound s) :
    s'.dropped = true → (∃ op max, s'.op = .dispatch op max) ∨ ∃ op, s'.op = .writing op := by
  have k1 := k.dropped
  have k2 := k.reported
  acts a <;> grind

theorem samples_act (a : Act i n m s h s' h') (k : Sound s) :
    s'.samples ≠ [] → s'.op = .none ∨ s'.op = .reporting := by
  have k1 := k.samples
  have k2 := k.reported
  have k3 := k.done
  have k4 := k.kept
  have k5 := k.landed
  acts a <;> grind [isDispatch]

theorem landed_act (a : Act i n m s h s' h') (k : Sound s) :
    s'.landed.isSome → s'.op = .none ∧ s'.samples = [] := by
  have k1 := k.landed
  have k2 := k.reported
  have k3 := k.done
  have k4 := k.samples
  acts a <;> grind

theorem calls_act (a : Act i n m s h s' h') (k : Sound s) :
    s'.calls ≠ [] → ∃ op max, s'.op = .dispatch op max := by
  have k1 := k.calls
  have k2 := k.reported
  have k3 := k.done
  by_cases hc : s.calls = [] <;> acts a <;> grind [lessWrite_nil]

theorem telling_act (a : Act i n m s h s' h') (k : Sound s) :
    s'.telling ≠ [] → s'.op = .reporting := by
  have k1 := k.telling
  have k2 := k.reported
  have k3 := k.done
  acts a <;> grind

theorem ends_act (a : Act i n m s h s' h') (k : Sound s) :
    s'.thens.countP (·.isEnd) = if ending s'.op then 1 else 0 := by
  have k1 := k.ends
  have k2 := k.reported
  have k3 := k.done
  acts a <;> grind [ending, Then.isEnd, List.countP_eq_zero]

theorem kept_act (a : Act i n m s h s' h') (k : Sound s) :
    ∀ p ∈ s'.pending, p.dropped = true → isDispatch p.request := by
  have k1 := k.kept
  acts a <;> grind [isDispatch, Pending.drop]

theorem done_act (a : Act i n m s h s' h') (k : Sound s) :
    ∀ op r l, .done op r l ∈ s'.thens → s'.op = .writing op := by
  have k1 := k.ends
  have k2 := k.reported
  have k3 := k.done
  acts a <;> grind [ending, Then.isEnd, List.countP_eq_zero]

theorem reported_act (a : Act i n m s h s' h') (k : Sound s) :
    ∀ op, .reported op ∈ s'.thens → s'.op = .reporting := by
  have k1 := k.ends
  have k2 := k.reported
  have k3 := k.done
  acts a <;> grind [ending, Then.isEnd, List.countP_eq_zero]

end Machine.State
