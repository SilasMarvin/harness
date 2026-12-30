import Machine.Sound

/-!
# Every action keeps what holds in a phase
-/

namespace Machine.State

open History

variable {i : Input} {n m : Nat} {s s' : State} {h h' : Option Held}

theorem phase_finishing (a : Act i n m s h s' h') (k : Sound s) (hp : s.phase = .finishing) :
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
  case finish =>
    simp only [InPhase, idle_iff, thens, List.map_append, ← List.append_assoc, List.map_cons,
      List.map_nil, closes_append]
    refine ⟨by grind, by grind, .inl fun t ht => ?_⟩
    cases t <;> grind [Then.isRecord, Then.isStart, Then.isEnd, ending, List.countP_eq_zero]
  case dropWaiting op _ _ _ =>
    have h1 : ∀ p ∈ (s.pending.map (Pending.drop op)).filter
        (fun p => !p.dropped || isDispatch p.request), p.dropped = true := by
      intro p hp
      obtain ⟨q, hq, rfl⟩ := List.mem_map.mp (List.mem_filter.mp hp).1
      unfold Pending.drop
      split
      · rfl
      · exact k1.2.2.1 q hq
    obtain ⟨p1, p2, -, p4, p5, p6, p7⟩ := k1
    simp only [hp, InPhase]
    exact ⟨p1, by simpa [thens] using p2, h1, p4, p5, by simp [p6], p7⟩
  all_goals (try simp only [hp, InPhase, idle_iff, thens])
  all_goals first
    | grind [Then.isRecord, Then.isStart, canBeInterrupted, Then.isEnd, ending,
        List.countP_eq_zero, closes_append, Closes]
    | (simp_all [Closes]; done)
    | (simp_all; grind [Then.isRecord, Then.isStart, Then.isEnd, ending, List.countP_eq_zero,
        closes_append, Closes])

end Machine.State
