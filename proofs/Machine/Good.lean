import Machine.Journal
import Machine.Apart
import Machine.Order

/-!
# What holds between any two actions, together
-/

namespace Machine.State

variable {i : Input} {n m : Nat} {s s' : State} {h h' : Option Held}

/-- What holds of a state between any two actions, once the answer to a write has been taken. -/
structure Fair (s : State) : Prop where
  sound : Sound s
  counted : Counted s
  given : Given s.log
  journaled : ∃ base, Journaled base s
  queued : Queued s
  inOrder : InOrder s
  apart : Apart s

theorem Fair.turns (k : Fair s) : s.history.turns ≤ History.maxTurns :=
  k.journaled.elim fun _ j => j.history.turnsBound

theorem Fair.distinct (k : Fair s) : s.history.opened.Nodup :=
  k.journaled.elim fun _ j => j.history.openedDistinct

theorem Fair.parkedOpen (k : Fair s) : ∀ c ∈ s.history.parked, c ∈ s.history.opened :=
  k.journaled.elim fun _ j => j.history.parkedOpen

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

theorem Fair.act (k : Fair s) (a : Act i n m s h s' h') : Fair s' where
  sound := k.sound.act a
  counted := k.counted.act a k.turns
  given := k.given.act a k.sound.new_writing
  journaled := k.journaled.elim fun _ j =>
    (j.act k.counted k.given a k.sound).imp fun _ h => h.1
  queued := k.queued.act k.sound k.distinct a
  inOrder := k.inOrder.act k.queued k.sound k.distinct k.parkedOpen a
  apart := k.apart.act k.sound a

theorem Fair.acts (k : Fair s) (a : Acts i n m s h s' h') : Fair s' := by
  induction a with
  | refl => exact k
  | snoc _ a ih => exact (ih k).act a
  | weaken _ _ _ ih => exact ih k

/-- No interrupt outlives a stop, a failed write or the end of the policy. -/
def Calm (s : State) : Prop := s.canBeInterrupted = false → s.interrupt = none ∧ s.marks = []

/-- What holds of a state between any two steps, and once the input of one has been taken. -/
structure Good (s : State) : Prop extends Fair s where
  calm : Calm s

/-- Nothing in the way of `i` stops the work. -/
def _root_.Machine.Input.gentle : Input → Bool
  | .stop _ | .returned | .deliver | .written .failed | .written .refused => false
  | _ => true

theorem Calm.act (k : Calm s) (hi : i.gentle = true) (a : Act i n m s h s' h') : Calm s' := by
  unfold Calm at *
  cases a <;> (try cases ‹Lost _ _ _ _›) <;> (try (simp_all [Input.gentle, Input.fails]; done)) <;>
    forms
  case markHit hm _ _ _ _ =>
    intro h
    have h : s.canBeInterrupted = false := h
    simp [hm] at k
    simp [k] at h
  case lost.journal h _ _ => rcases h with rfl | rfl <;> simp [Input.gentle] at hi
  all_goals grind [canBeInterrupted]

theorem Calm.acts (k : Calm s) (hi : i.gentle = true) (a : Acts i n m s h s' h') : Calm s' := by
  induction a with
  | refl => exact k
  | snoc _ a ih => exact (ih k).act hi a
  | weaken _ _ _ ih => exact ih k

theorem Good.acts (k : Good s) (hi : i.gentle = true) (a : Acts i n m s h s' h') : Good s' :=
  ⟨k.toFair.acts a, k.calm.acts hi a⟩

end Machine.State
