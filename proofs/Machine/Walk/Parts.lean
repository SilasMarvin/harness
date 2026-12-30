import Machine.Good

/-!
# The parts of a step are sequences of actions
-/

namespace Machine.State

open History

variable {i : Input} {n m : Nat} {s s' : State} {h h' : Option Held}
  {q : Option Request}

/-! ### Facts the guards need -/

theorem Sound.working (k : Sound s) {op : Nat} {cut : Bool}
    (h : s.op = .context op cut ∨ s.op = .call op cut) : s.phase = .running ∧
      s.dropped = false := by
  have h1 := k.phase
  have h2 := k.dropped
  cases hp : s.phase <;> rw [hp] at h1 <;> simp only [InPhase, idle_iff] at h1 <;>
    rcases h with h | h <;> cases hd : s.dropped <;> simp_all

theorem Sound.sampling (k : Sound s) (h : s.samples ≠ []) : s.phase = .running := by
  have h1 := k.phase
  cases hp : s.phase <;> rw [hp] at h1 <;> simp only [InPhase, idle_iff] at h1 <;> simp_all

theorem Sound.undropped (k : Sound s) (h : s.op = .none) : s.dropped = false := by
  have := k.dropped
  cases hd : s.dropped <;> simp_all

/-- With no operation in progress, ending one is telling it. -/
theorem endOp_idle (h1 : s.op = .none) (h2 : s.dropped = false) (op : Nat) (r : Reply) :
    s.endOp op r = s.tell op r := by
  simp [endOp, tell, say, h2, ← h1]

theorem endOp_of (hd : s.dropped = false) (op : Nat) (r : Reply) :
    s.endOp op r = ({ s with op := .none } : State).tell op r := by
  simp [endOp, tell, say, hd]

/-! ### Stopping work -/

theorem walk_tell {op : Nat} {ms : List Msg} {r : Reply} (hr : r ≠ .ok .reported) :
    Acts i 0 0 s (some ⟨op, ms, q⟩) (s.tell op r) none := (Act.tell r hr).one

theorem walk_abort (cause : Cause) : Acts i 0 0 s none (s.abort cause) none :=
  ((Act.abortOp cause).one.then (Act.abortSamples cause).one).then (Act.abortCalls cause).one

theorem walk_interruptWork {op : Nat} {note : Option Msg}
    (hi : i = .interrupt op note ∨ ∃ delivery, i = .interruptDelivery op delivery note)
    (h1 : s.canBeInterrupted = true) (h2 : s.resting = false) (h3 : s.phase ≠ .new)
    (h4 : checkNote note = .ok ()) :
    Acts i 0 0 s (some ⟨op, note.toList, q⟩) (s.interruptWork ⟨op, note⟩) none := by
  unfold interruptWork
  split
  · exact walk_tell (by simp)
  · exact (Act.interrupt (h := ⟨op, _, q⟩) hi (by simp_all) h1 h2 h3 h4 rfl).one.then (walk_abort _)

theorem canBeInterrupted_new (h : s.taken ≠ 0) (k : Sound s) : s.phase ≠ .new := fun hp => by
  have := k.phase; rw [hp] at this; exact h this.2.2.2.2.2.2.1

theorem walk_interruptDelivery (k : Sound s) {op delivery : Nat} {note : Option Msg}
    (hi : i = .interruptDelivery op delivery note) :
    Acts i 0 0 s (some ⟨op, note.toList, q⟩) (s.interruptDelivery op delivery note) none := by
  unfold interruptDelivery
  split
  · exact walk_tell (by simp [invalid])
  split
  · exact walk_tell (by simp)
  split
  · exact walk_tell (by simp)
  rename_i h1 h2 h3
  simp only [not_or, Decidable.not_not, not_le, not_lt] at h2 h3
  have h4 := k.rested
  split
  · refine walk_interruptWork (.inr ⟨_, hi⟩) h3.1 ?_ (canBeInterrupted_new (by omega) k) h1
    cases hr : s.resting
    · rfl
    · have := h4 hr; omega
  · exact (Act.mark (h := ⟨op, _, q⟩) hi h3.1 (by omega) (by omega) (by simpa using h3.2.2) h1
      rfl).one

/-! ### The inbox -/

theorem walk_deliver : Acts i 1 0 s none s.deliver none := by
  unfold deliver
  split
  · exact (Act.refused _).one
  · rename_i h
    simp only [not_or, Bool.not_eq_true] at h
    exact (Act.deliver h.1 h.2).one

theorem abort_marks (cause : Cause) (marks : List Mark) :
    ({ s with marks := marks } : State).abort cause = { s.abort cause with marks := marks } := by
  simp only [abort, abortSamples, abortOp, abortCalls, sayAll]
  cases s.op <;> rfl

theorem abort_keeps (cause : Cause) : (s.abort cause).marks = s.marks ∧
    (s.abort cause).phase = s.phase ∧ (s.abort cause).taken = s.taken ∧
    (s.abort cause).resting = s.resting := by
  simp only [abort, abortSamples, abortOp, abortCalls, sayAll]
  cases s.op <;> simp

/-- The marks of the deliveries go one by one: `ms` are left to look at, and `kept` stay. -/
theorem walk_mark {m : Mark} {ms kept : List Mark} {t : State} (hm : t.marks = kept ++ m :: ms)
    (hp : t.phase = .running) (hr : t.resting = false) :
    ∃ u kept', Acts i 0 0 t none u none ∧ u.marks = kept' ++ ms ∧ u.phase = .running ∧
      u.resting = false ∧ takeMark { t with marks := kept } m = { u with marks := kept' } := by
  simp only [takeMark]
  split
  · rename_i hd
    simp only [interruptWork]
    split
    · rename_i hs
      exact ⟨_, kept, (Act.markMiss hm hp hs).one, rfl, hp, hr, rfl⟩
    · rename_i hs
      have a := (Act.markHit (i := i) hm hp hd hr (by simpa using hs)).one.then
        (walk_abort .cancelled)
      have hk := abort_keeps (s := { t with marks := kept ++ ms, interrupt := some m.interrupt })
        .cancelled
      refine ⟨_, kept, a, hk.1, hk.2.1.trans hp, hk.2.2.2.trans hr, ?_⟩
      rw [← abort_marks]
  · exact ⟨t, kept ++ [m], .refl, by simp [hm], hp, hr, rfl⟩

theorem walk_marks (ms kept : List Mark) {t : State} (hm : t.marks = kept ++ ms)
    (hp : t.phase = .running) (hr : t.resting = false) :
    Acts i 0 0 t none (ms.foldl takeMark { t with marks := kept }) none := by
  induction ms generalizing t kept with
  | nil =>
    simp only [List.append_nil] at hm
    simp only [List.foldl_nil, ← hm]
    exact .refl
  | cons m ms ih =>
    obtain ⟨u, kept', a, h1, h2, h3, h4⟩ := walk_mark (i := i) hm hp hr
    rw [List.foldl_cons, h4]
    exact a.then (ih kept' h1 h2 h3)

theorem walk_takeDelivery {op : Nat} {ms : List Msg} (hp : s.phase = .running)
    (ht : s.taken < s.queued) :
    Acts i 0 0 s (some ⟨op, ms, q⟩) (s.takeDelivery op) none :=
  (Act.takeDelivery (h := ⟨op, ms, q⟩) hp ht).one.then
    (walk_marks s.marks [] (t := ({ s with taken := s.taken + 1, resting := false } : State).tell op
      (.ok (.took (s.taken + 1)))) rfl hp rfl)

theorem walk_receiveQueued {op : Nat} {ms : List Msg} {how : Receive}
    (hi : i = .receive op how) (hp : s.phase = .running)
    (hf : how ≠ .take → s.failed = false ∧ s.stop = none) :
    Acts i 0 0 s (some ⟨op, ms, q⟩) (s.receiveQueued op how) none := by
  unfold receiveQueued
  split
  · split
    · exact walk_takeDelivery hp ‹_›
    · exact walk_tell (by simp)
  split
  · exact walk_tell (by simp)
  split
  · exact walk_tell (by simp)
  · rename_i h1 h2 h3
    exact (Act.wait (h := ⟨op, ms, q⟩) how hi hp (hf h3).1 (hf h3).2 h1 (by simpa using h2) h3).one

theorem walk_report (k : Sound s) {op : Nat} {ms : List Msg} {text : Bool}
    (hp : s.phase = .running) (hf : s.failed = false) (hs : s.stop = none) (ho : s.op = .none)
    (hi : s.interrupt.isSome) (ht : text = true → s.history.opened = [] ∧
        s.history.turns ≠ maxTurns) :
    Acts i 0 0 s (some ⟨op, ms, q⟩) (s.report op text) none := by
  obtain ⟨interrupt, hi⟩ := Option.isSome_iff_exists.mp hi
  rw [report_some hi]
  exact (Act.report (h := ⟨op, ms, q⟩) text hp hf hs ho (k.undropped ho) hi ht).one

theorem walk_receive (k : Sound s) {op : Nat} {ms : List Msg} {how : Receive}
    (hi : i = .receive op how) :
    Acts i 0 0 s (some ⟨op, ms, q⟩) (s.receive op how) none := by
  unfold receive
  have hr : s.refuses how = none →
      s.phase = .running ∧ (how ≠ .take → s.failed = false ∧ s.stop = none) := by
    unfold refuses
    split
    · simp
    split
    · simp_all
    split
    · simp
    · cases hs : s.stop <;> simp_all
  split
  · rename_i e he
    exact walk_tell (by simp)
  rename_i he
  obtain ⟨hp, hf⟩ := hr he
  split
  · rename_i hw
    have hf := hf (by simp [hw])
    unfold endWork
    by_cases h1 : s.isEngaged = true
    · simpa only [h1, ite_true, Bool.false_eq_true, ite_false] using
        walk_receiveQueued hi hp fun _ => hf
    by_cases h2 : ¬ s.inboxClosed = true ∨ s.interrupt.isNone = true
    · simp only [h1, h2, ite_true, Bool.false_eq_true, ite_false]
      exact (Act.rest hp (by simpa using h1)).one.then (walk_receiveQueued hi hp fun _ => hf)
    by_cases h3 : s.op = .none
    · simp only [h1, h2, h3, ite_true, Bool.false_eq_true, ite_false]
      simp only [not_or, Decidable.not_not] at h2
      exact walk_report k hp hf.1 hf.2 h3 (by cases hi : s.interrupt <;> simp_all) (by simp)
    · simpa only [h1, h2, h3, ite_true, Bool.false_eq_true, ite_false] using
        walk_receiveQueued hi hp fun _ => hf
  · exact walk_receiveQueued hi hp hf

end Machine.State
