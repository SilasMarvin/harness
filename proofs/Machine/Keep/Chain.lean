import Machine.Sound

/-!
# Every action keeps what `Sound` says about chains and records
-/

namespace Machine.State

open History

variable {i : Input} {n m : Nat} {s s' : State} {h h' : Option Held}

theorem chain_act (a : Act i n m s h s' h') (k : Sound s) :
    ∀ op cut, s'.op = .context op cut ∨ s'.op = .call op cut → s'.history.opened = [] := by
  have k1 := k.chain
  have k2 := k.done
  have k3 := k.reported
  have k4 := k.recording
  have k5 := k.idle_writing
  have k6 := @Sound.dispatch_of _ k
  have k7 : s.phase = .new → s.Idle := fun h => by have := k.phase; rw [h] at this; exact this.1
  acts a <;> grind [Then.isRecord, Then.isStart, idle_iff]

theorem turn_act (a : Act i n m s h s' h') (k : Sound s) :
    ∀ op cut, s'.op = .call op cut → s'.history.turns ≠ maxTurns := by
  have k1 := k.turn
  have k2 := k.done
  have k3 := k.reported
  have k4 := k.recording
  have k5 := k.idle_writing
  have k6 := @Sound.dispatch_of _ k
  have k7 : s.phase = .new → s.Idle := fun h => by have := k.phase; rw [h] at this; exact this.1
  acts a <;> grind [Then.isRecord, Then.isStart, idle_iff]

theorem rested_act (a : Act i n m s h s' h') (k : Sound s) :
    s'.resting = true → s'.served = s'.taken := by
  have k1 := k.rested
  acts a <;> grind

theorem records_act (a : Act i n m s h s' h') (k : Sound s) :
    ∀ w ∈ s'.queue, w.next.isRecord → ∃ source, w.items = [⟨.record, source⟩] := by
  have k1 := k.records
  acts a <;> grind [Then.isRecord]

theorem recording_act (a : Act i n m s h s' h') (k : Sound s) :
    ∀ w, s'.writing = some w → w.next.isRecord → w.after = s'.history := by
  have k1 := k.records
  have k2 := k.recording
  have k7 : s.phase = .new → s.thens = [] := fun h => by
    have := k.phase; rw [h] at this; exact this.2.1
  acts a <;> grind [Then.isRecord, afterAll, St.all, St.next]

end Machine.State
