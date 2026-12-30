import Machine.Drained

/-!
# What runs is told to stop
-/

namespace Machine

open History

namespace State

variable {i : Input} {n m : Nat} {s s' : State} {h h' : Option Held}

/-- Something ends the work that is in progress: a stop, a failed write, or an interrupt that is
pending or is being reported. -/
def Halting (s : State) : Prop :=
  s.stop.isSome ∨ s.failed = true ∨ s.interrupt.isSome ∨ ∃ x, s.op = .reporting x

/-- Every chain that runs was told to stop. -/
structure ChainsCut (s : State) : Prop where
  op : ∀ op, s.op ≠ .context op false ∧ s.op ≠ .call op false
  samples : ∀ x ∈ s.samples, x.ended = false → x.cut = true

/-- Every call that runs was told to stop. -/
def CallsCut (s : State) : Prop := ∀ c ∈ s.calls, c.ended = false → c.cut = true

/-- What ends the work tells all that runs to stop, and so does a dropped dispatch to its calls. -/
structure Told (s : State) : Prop where
  chains : s.Halting → ChainsCut s
  calls : s.Halting ∨ s.dropped = true → CallsCut s

/-- The input may end the work, or a dispatch, whose calls go on. -/
def _root_.Machine.Input.halts : Input → Bool
  | .stop _ | .written .failed | .written .refused | .interrupt _ _ | .interruptDelivery _ _ _
  | .receive _ .take | .drop _ | .returned => true
  | _ => false

theorem halting_act (d : Drained s) (q : Queued s) (a : Act i n m s h s' h')
    (hi : i.halts = false) : s'.Halting → s.Halting := by
  have legal := fun {items next rest r} => d.legal (items := items) (next := next) (rest := rest)
    (r := r) q
  unfold Halting
  acts a
  case markHit hr _ _ _ _ _ => obtain ⟨_, rfl⟩ := hr; simp [Input.halts] at hi
  case refusedStart => rw [‹i = .written .refused›] at hi; simp [Input.halts] at hi
  case interrupt =>
    rcases ‹_ ∨ _› with ⟨h, -⟩ | ⟨_, h, -⟩ <;> simp [h, Input.halts] at hi
  case stop hi' _ _ _ _ => subst hi'; simp [Input.halts] at hi
  case lost.journal hj _ _ => rcases hj with hj | hj <;> simp [hj, Input.halts] at hi
  case spawnLost.journal hj _ _ => rcases hj with hj | hj <;> simp [hj, Input.halts] at hi
  case resumeLost.journal hj _ _ => rcases hj with hj | hj <;> simp [hj, Input.halts] at hi
  case finishLost.journal hj _ _ => rcases hj with hj | hj <;> simp [hj, Input.halts] at hi
  all_goals first
    | exact id
    | exact (legal ‹_› ‹_› ‹_›).elim
    | grind

theorem ChainsCut.act (k : ChainsCut s) (hh : s.Halting) (a : Act i n m s h s' h') :
    ChainsCut s' := by
  obtain ⟨k1, k2⟩ := k
  unfold Halting at hh
  constructor
  · clear k2
    acts a <;> grind
  · clear k1
    acts a <;> grind

/-- What is dropped after the action was before. -/
theorem drops_act (g : Sound s) (a : Act i n m s h s' h') (hi : i.halts = false) :
    s'.dropped = true → s.dropped = true ∨ s'.calls = [] := by
  have k := g.calls
  acts a
  case returned hr _ => subst hr; simp [Input.halts] at hi
  case dropRunning hr _ _ => subst hr; simp [Input.halts] at hi
  case dropLanded hr _ _ => subst hr; simp [Input.halts] at hi
  all_goals grind

theorem CallsCut.act (k : CallsCut s) (hh : s.Halting ∨ s.dropped = true)
    (a : Act i n m s h s' h') : CallsCut s' := by
  unfold Halting at hh
  unfold CallsCut at *
  acts a
  case startOne hh' _ _ _ => simp only [halted] at hh'; grind
  all_goals grind [mem_lessWrite]

theorem Told.act (k : Told s) (d : Drained s) (q : Queued s) (g : Sound s)
    (a : Act i n m s h s' h') (hi : i.halts = false) : Told s' := by
  refine ⟨fun h => (k.chains (halting_act d q a hi h)).act (halting_act d q a hi h) a, ?_⟩
  rintro (h | h)
  · exact (k.calls (.inl (halting_act d q a hi h))).act (.inl (halting_act d q a hi h)) a
  · rcases drops_act g a hi h with h | h
    · exact (k.calls (.inr h)).act (.inr h) a
    · intro c hc; simp [h] at hc

end State
end Machine
