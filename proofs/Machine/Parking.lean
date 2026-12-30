import Machine.Paying

/-!
# Calls that were parked when they started
-/

namespace Machine

open History

namespace State

variable {i : Input} {n m : Nat} {s s' u : State} {h h' : Option Held}

/-- A call that is parked and that nobody waits with was parked before it started: nothing is to be
written for it. -/
def Parking (s : State) : Prop := ∀ c ∈ s.calls, c.parked = true → c.waiting = false →
  c.ended = false → c.id ∈ s.history.parked ∧ c.writes = 0

theorem Parking.calls_act (k : Parking s) (a : Act i n m s h s' h') :
    ∀ c ∈ s'.calls, c.parked = true → c.waiting = false → c.ended = false →
      c.writes = 0 ∧ (c.id ∈ s.history.parked ∧ (∃ d ∈ s.calls, d.id = c.id ∧ d.writes = 0) ∨
        s'.history = s.history ∧ c.id ∈ s.history.parked) := by
  have key : ∀ c ∈ s.calls, c.parked = true → c.waiting = false → c.ended = false →
      c.writes = 0 ∧ (c.id ∈ s.history.parked ∧ (∃ d ∈ s.calls, d.id = c.id ∧ d.writes = 0) ∨
        s'.history = s.history ∧ c.id ∈ s.history.parked) := fun c hc h1 h2 h3 => by
    obtain ⟨h4, h5⟩ := k c hc h1 h2 h3
    exact ⟨h5, .inl ⟨h4, c, hc, rfl, h5⟩⟩
  have less : ∀ id, ∀ c ∈ lessWrite s.calls id, c.parked = true → c.waiting = false →
      c.ended = false → c.writes = 0 ∧ (c.id ∈ s.history.parked ∧
        (∃ d ∈ s.calls, d.id = c.id ∧ d.writes = 0) ∨
          s'.history = s.history ∧ c.id ∈ s.history.parked) := fun id c hc h1 h2 h3 => by
    obtain ⟨d, hd, rfl, -⟩ := mem_lessWrite.mp hc
    by_cases he : d.id = id
    · simp only [he, ite_true] at h1 h2 h3 ⊢
      obtain ⟨h4, h5⟩ := k d hd h1 h2 h3
      exact ⟨by simp [h5], .inl ⟨he ▸ h4, d, hd, he, h5⟩⟩
    · simp only [he, ite_false] at h1 h2 h3 ⊢
      exact key d hd h1 h2 h3
  acts a
  all_goals first
    | exact key
    | exact less _
    | (clear less; grind)
    | (split <;> first | exact less _ | exact key)

theorem Parking.act (k : Parking s) (g : Sound s) (q : Queued s) (a : Act i n m s h s' h') :
    Parking s' := by
  intro c hc h1 h2 h3
  obtain ⟨h4, h5⟩ := k.calls_act a c hc h1 h2 h3
  refine ⟨?_, h4⟩
  rcases h5 with ⟨h5, d, h6, h7, h8⟩ | ⟨h5, h6⟩
  swap
  · rw [h5]; exact h6
  by_cases hs : s'.history = s.history
  · rw [hs]; exact h5
  have hn : ∀ t ∈ s.thens, t.isFor c.id = false := fun t ht => by
    have := g.callWrites d h6
    rw [h8] at this
    have := List.countP_eq_zero.mp this.symm t ht
    simpa [← h7] using this
  obtain ⟨op, max, ho⟩ := g.calls (List.ne_nil_of_mem h6)
  have hd := g.in_dispatch (g.phase_of (by simp [ho])) (by simp [ho, ending])
  have landed : ∀ w, s.writing = some w → s'.history = w.after → c.id ∈ s'.history.parked :=
    fun w hw he => by
      have ht : w.next ∈ s.thens := by simp [thens, hw]
      obtain ⟨es, h9, h10⟩ := q.flying w hw
      rw [he]
      exact (h9.same (hd _ ht) (hn _ ht) h10).2.mpr h5
  by_cases hw : s'.writing = s.writing
  · rcases (a.quiet hw).2 with ⟨h9, -⟩ | ⟨_, _, _, _, -, h9, -⟩
    · exact absurd h9 hs
    · rcases g.phase_of (by simp [ho]) with h10 | h10 <;> simp [h10] at h9
  · rcases a.moves hw g.new_writing with ⟨_, _, _, -, -, -, -, h9, -⟩ |
      ⟨-, -, -, -, -, w, h9, ⟨-, h10⟩ | ⟨-, h10⟩⟩
    · exact absurd h9 hs
    · exact landed w h9 h10
    · exact absurd h10 hs

end State
end Machine
