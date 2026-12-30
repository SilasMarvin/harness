import Machine.Sound

/-!
# Every action keeps what holds in a phase
-/

namespace Machine.State

open History

variable {i : Input} {n m : Nat} {s s' : State} {h h' : Option Held}

theorem phase_running (a : Act i n m s h s' h') (k : Sound s) (hp : s.phase = .running) :
    s'.InPhase s'.phase := by
  have k1 := k.phase
  have k2 := k.ends
  have k3 := @Sound.dispatch_of _ k
  have k4 := k.landed
  have k5 := k.done
  have k6 := k.calls
  rw [hp] at k1
  simp only [InPhase, idle_iff, thens] at k1 k2 k3 k5
  acts a
  case returned =>
    simp only [InPhase]
    refine ⟨k1.1, k1.2, dropAll_dropped, trivial, trivial, trivial, trivial, trivial, ?_⟩
    cases s.op <;> simp
  all_goals (try simp only [hp, InPhase, idle_iff, thens])
  all_goals first
    | grind [Then.isRecord, Then.isStart, canBeInterrupted, Then.isEnd, ending,
        List.countP_eq_zero, closes_append, Closes]
    | (simp_all [Closes]; done)
    | (simp_all; grind [Then.isRecord, Then.isStart, Then.isEnd, ending, List.countP_eq_zero,
        closes_append, Closes])

end Machine.State
