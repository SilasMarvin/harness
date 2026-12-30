import Machine.Journal
import Machine.Queued

/-!
# What holds between any two actions, together
-/

namespace Machine.State

variable {i : Input} {n m : Nat} {s s' : State} {h h' : Option Held}

/-- What holds of a state between any two actions, once the answer to a write has been taken. -/
structure Good (s : State) : Prop where
  sound : Sound s
  counted : Counted s
  given : Given s.log
  journaled : ∃ base, Journaled base s
  queued : Queued s

theorem Good.turns (k : Good s) : s.history.turns ≤ History.maxTurns :=
  k.journaled.elim fun _ j => j.history.turnsBound

theorem Good.distinct (k : Good s) : s.history.opened.Nodup :=
  k.journaled.elim fun _ j => j.history.openedDistinct

theorem Given.act (g : Given s.log) (a : Act i n m s h s' h')
    (hn : s.phase = .new → s.writing = none) : Given s'.log := by
  have key : ∀ e, .input e ∈ s'.log → .input e ∈ s.log := by
    by_cases hw : s'.writing = s.writing
    · obtain ⟨⟨es, hl, hq⟩, -⟩ := a.quiet hw
      rw [hl]; intro e he
      rcases List.mem_append.mp he with h | h
      · exact h
      · exact absurd (hq _ h) (by simp [Event.quiet])
    · rcases a.moves hw hn with ⟨w, rest, after, -, -, -, -, -, -, -, hl, -⟩ |
        ⟨-, -, -, ⟨es, hl, hq⟩, -⟩
      · rw [hl]; simp
      · rw [hl]; intro e he
        rcases List.mem_append.mp he with h | h
        · exact h
        · exact absurd (hq _ h) (by simp [Event.quiet])
  exact fun op journal seed h => g op journal seed (key _ h)

theorem Good.act (k : Good s) (a : Act i n m s h s' h') : Good s' where
  sound := k.sound.act a
  counted := k.counted.act a k.turns
  given := k.given.act a k.sound.new_writing
  journaled := k.journaled.elim fun _ j =>
    (j.act k.counted k.given a k.sound).imp fun _ h => h.1
  queued := k.queued.act k.sound k.distinct a

theorem Good.acts (k : Good s) (a : Acts i n m s h s' h') : Good s' := by
  induction a with
  | refl => exact k
  | snoc _ a ih => exact (ih k).act a
  | weaken _ _ _ ih => exact ih k

end Machine.State
