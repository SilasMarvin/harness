import Machine.Journal
import Machine.Keep.Calls
import Machine.Keep.Chain
import Machine.Keep.Close
import Machine.Keep.Finish
import Machine.Keep.Ops
import Machine.Keep.Run
import Machine.Keep.Start

/-!
# `Sound` holds throughout
-/

namespace Machine.State

variable {i : Input} {n m : Nat} {s s' : State} {h h' : Option Held}

theorem Sound.act (k : Sound s) (a : Act i n m s h s' h') : Sound s' where
  phase := by
    cases hp : s.phase
    · exact phase_new a k hp
    · exact phase_starting a k hp
    · exact phase_running a k hp
    · exact phase_finishing a k hp
    · exact phase_closing a k hp
    · exact phase_over a k hp
  dropped := dropped_act a k
  samples := samples_act a k
  landed := landed_act a k
  calls := calls_act a k
  telling := telling_act a k
  kept := kept_act a k
  ends := ends_act a k
  done := done_act a k
  reported := reported_act a k
  callsDistinct := callsDistinct_act a k
  callWrites := callWrites_act a k
  writesCalled := writesCalled_act a k
  callEnded := callEnded_act a k
  chain := chain_act a k
  turn := turn_act a k
  rested := rested_act a k
  records := records_act a k
  recording := recording_act a k

theorem Sound.acts (k : Sound s) (a : Acts i n m s h s' h') : Sound s' := by
  induction a with
  | refl => exact k
  | snoc _ a ih => exact (ih k).act a
  | weaken _ _ _ ih => exact ih k

theorem Sound.new (keepParked : Bool) : Sound (.new keepParked) := by
  constructor <;> simp [State.new, InPhase, idle_iff, thens, ending]

/-- `Sound` reads neither the log nor the ticket. -/
theorem Sound.arrive (k : Sound s) (log : List Event) (ticket : Nat) :
    Sound { s with log := log, ticket := ticket } := by
  refine { k with phase := ?_ }
  have := k.phase
  cases h : s.phase <;> (rw [h] at this; simp only [InPhase, idle_iff] at this ⊢; exact this)

/-- What holds of a state between any two actions, once the answer to a write has been taken. -/
structure Good (s : State) : Prop where
  sound : Sound s
  counted : Counted s
  given : Given s.log
  journaled : ∃ base, Journaled base s

theorem Good.turns (k : Good s) : s.history.turns ≤ History.maxTurns :=
  k.journaled.elim fun _ j => j.history.turnsBound

theorem Good.distinct (k : Good s) : s.history.opened.Nodup :=
  k.journaled.elim fun _ j => j.history.openedDistinct

theorem Sound.new_writing (k : Sound s) (h : s.phase = .new) : s.writing = none := by
  have := k.phase
  rw [h] at this
  have := this.2.1
  simp [thens] at this
  exact this.1

theorem Given.act (g : Given s.log) (a : Act i n m s h s' h') (hn : s.phase = .new → s.writing =
    none) :
    Given s'.log := by
  have key : ∀ e, .input e ∈ s'.log → .input e ∈ s.log := by
    by_cases hw : s'.writing = s.writing
    · obtain ⟨⟨es, hl, hq⟩, -⟩ := a.quiet hw
      rw [hl]; intro e he
      rcases List.mem_append.mp he with h | h
      · exact h
      · exact absurd (hq _ h) (by simp [Event.quiet])
    · rcases a.moves hw hn with ⟨w, rest, after, -, -, -, -, -, -, hl⟩ | ⟨-, -, -, ⟨es, hl, hq⟩, -⟩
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
    (j.act k.counted k.given a k.sound.new_writing).imp fun _ h => h.1

theorem Good.acts (k : Good s) (a : Acts i n m s h s' h') : Good s' := by
  induction a with
  | refl => exact k
  | snoc _ a ih => exact (ih k).act a
  | weaken _ _ _ ih => exact ih k

end Machine.State
