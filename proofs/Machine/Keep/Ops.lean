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
    s'.samples ≠ [] → s'.op = .none ∨ ∃ x, s'.op = .reporting x := by
  have k2 := k.reported
  have k3 := k.done
  have k4 := k.kept
  have k5 := k.landed
  by_cases hs : s.samples = []
  · clear k2 k3 k4 k5
    acts a <;> grind
  · rcases k.samples hs with ho | ⟨x, ho⟩ <;> acts a <;> grind [isDispatch]

theorem uncut_act (a : Act i n m s h s' h') (k : Sound s) : s'.canBeInterrupted = true →
    ∀ x ∈ s'.samples, x.ended = false → x.by_ = none →
      x.cut = false ∧ s'.interrupt = none ∧ s'.op = .none := by
  have k1 := k.uncut
  have k2 := k.reported
  have k3 := k.done
  have k4 := k.kept
  have k5 := k.landed
  have k6 := k.samples
  acts a
  case abortSamples hh =>
    intro hc x hx he hb
    have hc : s.canBeInterrupted = true := hc
    obtain ⟨y, hy, rfl⟩ := List.mem_map.mp hx
    have hi : s.interrupt.isSome := by
      rcases hh with h | ⟨-, h | h⟩
      · simp [canBeInterrupted, h] at hc
      · simp [canBeInterrupted, h] at hc
      · exact h
    obtain ⟨z, hz⟩ := Option.isSome_iff_exists.mp hi
    have := k1 hc y hy
    cases hy1 : y.cut <;> cases hy2 : y.ended <;> simp_all
  case started after op next _ hn _ hw =>
    have := (k.idle_of (t := next) (by simp [thens, hw])
      (.inl (by rcases hn with h | h <;> rw [h] <;> rfl))).samples
    simp [this]
  all_goals grind [isDispatch, canBeInterrupted]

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
    s'.telling ≠ [] → ∃ x, s'.op = .reporting x := by
  have k2 := k.reported
  have k3 := k.done
  by_cases ht : s.telling = []
  · acts a <;> grind [St.without]
  · obtain ⟨x, ho⟩ := k.telling ht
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
  acts a
  case returned =>
    intro p hp _
    obtain ⟨q, -, h, rfl⟩ := mem_dropAll hp
    exact h
  all_goals grind [isDispatch, Pending.drop]

theorem done_act (a : Act i n m s h s' h') (k : Sound s) :
    ∀ op r l, .done op r l ∈ s'.thens → s'.op = .writing op := by
  have k1 := k.ends
  have k2 := k.reported
  have k3 := k.done
  acts a <;> grind [ending, Then.isEnd, List.countP_eq_zero]

theorem reported_act (a : Act i n m s h s' h') (k : Sound s) :
    ∀ op, .reported op ∈ s'.thens → s'.op = .reporting op := by
  have k1 := k.ends
  have k2 := k.reported
  have k3 := k.done
  acts a <;> grind [ending, Then.isEnd, List.countP_eq_zero]

end Machine.State
