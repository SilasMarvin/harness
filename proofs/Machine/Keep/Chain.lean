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
  acts a
  case returned => exact fun h => k1 (lastRest_resting h)
  all_goals grind

theorem idles_act (a : Act i n m s h s' h') (k : Sound s) :
    s'.resting = true → (s'.op.ticket = none ∨ s'.dropped = true) ∧ s'.samples = [] ∧
      (∀ p ∈ s'.pending, p.dropped = true) ∧ s'.interrupt = none := by
  have k1 := k.idles
  acts a
  case rest he _ =>
    intro _
    have h1 : s.dropped = true ∨ s.dropped = false := by cases s.dropped <;> simp
    cases ho : s.op <;> simp_all [isEngaged, Op.ticket, forgetInterrupt]
  case abortSamples => simpa using k1
  case returned =>
    intro h
    have h : s.resting = true := lastRest_resting h
    refine ⟨?_, trivial, dropAll_dropped, (k1 h).2.2.2⟩
    cases s.op <;> simp [Op.ticket]
  all_goals grind [Op.ticket, Pending.drop]

theorem roused_act (a : Act i n m s h s' h') (k : Sound s) :
    s'.roused ≠ [] → s'.resting = true := by
  have k1 := k.roused
  acts a
  case returned =>
    intro h
    have := lastRest_roused h
    exact this.2.trans (k1 this.1)
  all_goals grind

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
