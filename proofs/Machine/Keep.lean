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
  uncut := uncut_act a k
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
  idles := idles_act a k
  roused := roused_act a k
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

end Machine.State
