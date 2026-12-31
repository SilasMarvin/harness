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
theorem Sound.awake (k : Sound s) (h : s.op.ticket ≠ none) (hd : s.dropped = false) :
    s.resting = false := by
  cases hr : s.resting
  · rfl
  · rcases (k.idles hr).1 with h1 | h1
    · exact absurd h1 h
    · simp [hd] at h1

theorem Sound.awake_sampling (k : Sound s) (h : s.samples ≠ []) : s.resting = false := by
  cases hr : s.resting
  · rfl
  · exact absurd (k.idles hr).2.1 h

theorem endOp_idle (h1 : s.op = .none) (h2 : s.dropped = false) (op : Nat) (r : Reply) :
    s.endOp op r = s.tell op r := by
  simp [endOp, tell, say, h2, ← h1]

theorem endOp_of (hd : s.dropped = false) (op : Nat) (r : Reply) :
    s.endOp op r = ({ s with op := .none } : State).tell op r := by
  simp [endOp, tell, say, hd]

/-! ### Stopping work -/

theorem walk_tell {op : Nat} {ms : List Msg} {b : Option Nat} {r : Reply} (hr : r.bare = true)
    (hi : i.decides op = false := by simp only [*, Input.decides]) :
    Acts i 0 0 s (some ⟨op, ms, q, b⟩) (s.tell op r) none :=
  (Act.tell r (Reply.bare_plain hr) (.bare hr hi)).one

/-- The policy dropped the operation. -/
theorem walk_dropped {op : Nat} {ms : List Msg} {b : Option Nat} (hi : i.drops = true) :
    Acts i 0 0 s (some ⟨op, ms, q, b⟩) (s.tell op (.error .dropped)) none :=
  (Act.tell _ rfl (.dropping hi)).one

/-- The turn of the operation came, or it is over. -/
theorem walk_judged {op : Nat} {ms : List Msg} {b : Option Nat} {r : Reply} (hr : r.plain = true)
    (hi : i.goesOn = true ∨ i.ends op)
    (hp : r = .ok .completed → s.phase ≠ .new ∧ s.phase ≠ .starting)
    (ht : r = .ok .completed → s.Through i ⟨op, ms, q, b⟩) (hj : s.Judges q r) :
    Acts i 0 0 s (some ⟨op, ms, q, b⟩) (s.tell op r) none :=
  (Act.tell r hr (.judge hi hp ht hj)).one

/-- `Closed` answers what the input asks for, but no wait for input that would miss an interrupt. -/
theorem walk_closed {op : Nat} {ms : List Msg} {b : Option Nat} (hi : i.ticket = some op)
    (hc : ¬ s.Missed i op) :
    Acts i 0 0 s (some ⟨op, ms, q, b⟩) (s.tell op (.error .closed)) none :=
  (Act.tell _ rfl (.of (fun _ => ⟨hi, hc⟩) (by simp) (by simp) (by simp)
    (.inr ⟨rfl, by simp [hi]⟩))).one

/-- `Completed` is said of a start once the agent runs. -/
theorem walk_completed {op : Nat} {ms : List Msg} {b : Option Nat}
    (hp : s.phase ≠ .new ∧ s.phase ≠ .starting) (hi : i = .written .durable) :
    Acts i 0 0 s (some ⟨op, ms, none, b⟩) (s.tell op (.ok .completed)) none :=
  (Act.tell _ rfl (.of (by simp) (fun _ => hp) (fun _ => .started hi rfl) (by simp)
    (.inl (by rw [hi]; rfl)))).one

/-- `Ignored` answers the interrupt that the input brought. -/
theorem walk_ignored {op : Nat} {ms : List Msg} {b : Option Nat} (hi : i.isInterrupt = true)
    (ht : i.ticket = some op) :
    Acts i 0 0 s (some ⟨op, ms, q, b⟩) (s.tell op (.ok .ignored)) none :=
  (Act.tell _ rfl (.of (by simp) (by simp) (by simp) (fun _ => ⟨hi, ht⟩)
    (.inl (by cases i <;> simp [Input.isInterrupt] at hi; all_goals rfl)))).one

theorem walk_abort {cause : Cause} (hc : s.Halts cause) : Acts i 0 0 s none (s.abort cause) none :=
  ((Act.abortOp cause hc).one.then (Act.abortSamples (s := s.abortOp cause) cause hc).one).then
    (Act.abortCalls (s := (s.abortOp cause).abortSamples cause) cause (.inl hc)).one

theorem walk_interruptWork {op : Nat} {note : Option Msg} {b : Option Nat}
    (hi : i = .interrupt op note ∧ s.untold = [] ∨
      ∃ delivery, i = .interruptDelivery op delivery note ∧ s.served < delivery ∧
        delivery ≤ s.taken)
    (h1 : s.canBeInterrupted = true) (h2 : s.resting = false) (h3 : s.phase ≠ .new)
    (h4 : checkNote note = .ok ()) (h5 : s.Unnamed op) :
    Acts i 0 0 s (some ⟨op, note.toList, q, b⟩) (s.interruptWork ⟨op, note⟩) none := by
  unfold interruptWork
  split
  · have : i.isInterrupt = true ∧ i.ticket = some op := by
      rcases hi with ⟨rfl, -⟩ | ⟨_, rfl, -⟩ <;> exact ⟨rfl, rfl⟩
    exact walk_ignored this.1 this.2
  · exact (Act.interrupt (h := ⟨op, _, q, b⟩) hi (by simp_all) h1 h2 h3 h4 rfl
      h5).one.then
      (Act.abortCalls _ (.inl (.inr ⟨rfl, .inr (by cases s.op <;> rfl)⟩))).one

theorem canBeInterrupted_new (h : s.taken ≠ 0) (k : Sound s) : s.phase ≠ .new := fun hp => by
  have := k.phase; rw [hp] at this; exact h this.2.2.2.2.2.2.1

theorem walk_interruptDelivery (k : Sound s) {op delivery : Nat} {note : Option Msg}
    {b : Option Nat} (hi : i = .interruptDelivery op delivery note)
    (hn : s.Unnamed op) :
    Acts i 0 0 s (some ⟨op, note.toList, q, b⟩) (s.interruptDelivery op delivery note) none := by
  unfold interruptDelivery
  split
  · exact walk_tell rfl
  split
  · exact walk_tell rfl
  split
  · exact walk_ignored (by rw [hi]; rfl) (by rw [hi]; rfl)
  rename_i h1 h2 h3
  simp only [not_or, Decidable.not_not, not_le, not_lt] at h2 h3
  have h4 := k.rested
  split
  · refine walk_interruptWork (.inr ⟨_, hi, by omega, ‹_›⟩) h3.1 ?_
      (canBeInterrupted_new (by omega) k) h1 hn
    cases hr : s.resting
    · rfl
    · have := h4 hr; omega
  · exact (Act.mark (h := ⟨op, _, q, _⟩) hi h3.1 (by omega) (by omega) (by simpa using h3.2.2) h1
      rfl hn).one

/-! ### The inbox -/

theorem walk_deliver (hi : i = .deliver) : Acts i 1 0 s none s.deliver none := by
  by_cases h : s.inboxClosed ∨ s.queued = maxDelivery
  · simpa only [deliver, h, ite_true] using (Act.refused _).one
  · rw [deliver_eq s h]
    simp only [not_or, Bool.not_eq_true] at h
    exact (Act.deliver hi h.1 h.2).one

theorem walk_closeInbox (hi : i = .closeInbox) : Acts i 0 0 s none s.closeInbox none := by
  unfold closeInbox
  split
  · exact .refl
  · exact (Act.closeInbox hi (by simp_all)).one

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
theorem walk_mark (hi : ∃ op, i = .receive op .take) {m : Mark} {ms kept : List Mark}
    {t : State} (hm : t.marks = kept ++ m :: ms) (hp : t.phase = .running)
    (hr : t.resting = false) :
    ∃ u kept', Acts i 0 0 t none u none ∧ u.marks = kept' ++ ms ∧ u.phase = .running ∧
      u.resting = false ∧ takeMark { t with marks := kept } m = { u with marks := kept' } := by
  simp only [takeMark]
  split
  · rename_i hd
    simp only [interruptWork]
    split
    · rename_i hs
      exact ⟨_, kept, (Act.markMiss hi hm hp hs).one, rfl, hp, hr, rfl⟩
    · rename_i hs
      have a : Acts i 0 0 t none (({ t with marks := kept ++ ms, interrupt := some m.interrupt } :
          State).abort .cancelled) none :=
        (Act.markHit hi hm hp hd hr (by simpa using hs)).one.then
        (Act.abortCalls .cancelled (.inl (.inr ⟨rfl, .inr (by cases t.op <;> rfl)⟩))).one
      have hk := abort_keeps (s := { t with marks := kept ++ ms, interrupt := some m.interrupt })
        .cancelled
      refine ⟨_, kept, a, hk.1, hk.2.1.trans hp, hk.2.2.2.trans hr, ?_⟩
      rw [← abort_marks]
  · exact ⟨t, kept ++ [m], .refl, by simp [hm], hp, hr, rfl⟩

theorem walk_marks (hi : ∃ op, i = .receive op .take) (ms kept : List Mark) {t : State}
    (hm : t.marks = kept ++ ms) (hp : t.phase = .running) (hr : t.resting = false) :
    Acts i 0 0 t none (ms.foldl takeMark { t with marks := kept }) none := by
  induction ms generalizing t kept with
  | nil =>
    simp only [List.append_nil] at hm
    simp only [List.foldl_nil, ← hm]
    exact .refl
  | cons m ms ih =>
    obtain ⟨u, kept', a, h1, h2, h3, h4⟩ := walk_mark hi hm hp hr
    rw [List.foldl_cons, h4]
    exact a.then (ih kept' h1 h2 h3)

theorem walk_takeDelivery {op : Nat} {ms : List Msg} {b : Option Nat}
    (hi : i = .receive op .take) (hp : s.phase = .running) (ht : s.taken < s.queued) :
    Acts i 0 0 s (some ⟨op, ms, q, b⟩) (s.takeDelivery op) none :=
  (Act.takeDelivery (h := ⟨op, ms, q, b⟩) hi hp ht).one.then
    (walk_marks ⟨op, hi⟩ s.marks [] (t := ({ s.wake with taken := s.taken + 1 } : State).tell op
      (.ok (.took (s.taken + 1)))) rfl hp rfl)

theorem walk_receiveQueued {op : Nat} {ms : List Msg} {b : Option Nat} {how : Receive}
    (hi : i = .receive op how) (hp : s.phase = .running)
    (hf : how ≠ .take → s.failed = false ∧ s.stop = none) (hm : ¬ s.Missed i op) :
    Acts i 0 0 s (some ⟨op, ms, q, b⟩) (s.receiveQueued op how) none := by
  unfold receiveQueued
  split
  · split
    · rename_i hw
      exact walk_takeDelivery (hw ▸ hi) hp ‹_›
    · rename_i h1 h2
      have a := (Act.ready (h := ⟨op, ms, q, b⟩) how hi hp (hf h2).1 (hf h2).2 h1 h2 hm).one
      refine cast ?_ a
      congr 1
      simp only [rouse]
      split <;> rfl
  split
  · split
    · exact Act.wake.one.then (walk_closed (by rw [hi]; rfl) (by
        simp [Missed, wake, keepsInterrupt] at hm ⊢; exact hm))
    · exact walk_closed (by rw [hi]; rfl) hm
  split
  · exact walk_tell rfl
  · rename_i h1 h2 h3
    exact (Act.wait (h := ⟨op, ms, q, b⟩) how hi hp (hf h3).1 (hf h3).2
      (.inl ⟨h1, by simpa using h2, h3⟩)).one

theorem walk_report (k : Sound s) {op : Nat} {ms : List Msg} {b : Option Nat} {text : Bool}
    (hd : i.reports = true) (hp : s.phase = .running) (hf : s.failed = false)
    (hs : s.stop = none) (ho : s.op = .none)
    (hi : s.interrupt.isSome) (ht : text = true → s.history.opened = [] ∧
        s.history.turns ≠ maxTurns)
    (hb : b = none ∨ b = s.interrupt.map (·.op))
    (hq : q.any Request.isAside = false := by rfl) :
    Acts i 0 0 s (some ⟨op, ms, q, b⟩) (s.report op text) none := by
  obtain ⟨interrupt, hi⟩ := Option.isSome_iff_exists.mp hi
  rw [report_some hi]
  exact (Act.report (h := ⟨op, ms, q, b⟩) text hd hp hf hs ho (k.undropped ho) hi ht
    ⟨by simpa [hi] using hb, hq⟩).one

theorem walk_receive {op : Nat} {ms : List Msg} {how : Receive}
    (hi : i = .receive op how) :
    Acts i 0 0 s (some ⟨op, ms, q, none⟩) (s.receive op how) none := by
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
    unfold refuses at he
    split at he
    · cases he
      exact walk_closed (by rw [hi]; rfl) fun hm => ‹s.phase ≠ .running› hm.2.1
    split at he
    · simp at he
    split at he
    · cases he
      exact walk_tell rfl
    · cases hs : s.stop <;> simp only [hs, Option.map_none, Option.map_some, reduceCtorEq,
        Option.some.injEq] at he
      subst he
      exact walk_tell rfl
  rename_i he
  obtain ⟨hp, hf⟩ := hr he
  split
  · rename_i hw
    have hf := hf (by simp [hw])
    unfold endWork
    by_cases h1 : s.isEngaged = true
    · simpa only [h1, ite_true, Bool.false_eq_true, ite_false] using
        walk_receiveQueued hi hp (fun _ => hf) fun hm => by
          simp [hm.2.2.1] at h1
    by_cases h2 : s.keepsInterrupt = true
    · simp only [h1, h2, ite_true, Bool.false_eq_true, ite_false]
      exact (Act.wait (h := ⟨op, ms, q, none⟩) .ready (hw ▸ hi) hp hf.1 hf.2
        (.inr ⟨rfl, by simpa using h1, h2⟩)).one
    · simp only [h1, h2, ite_true, Bool.false_eq_true, ite_false]
      exact (Act.rest hp (by simpa using h1) (by simpa using h2)
        (by rintro x ⟨⟩; exact hw ▸ hi) (.inl rfl)).one.then
        (walk_receiveQueued hi hp (fun _ => hf) fun hm => by
          have := hm.2.2.2
          simp [rest, forgetInterrupt, keepsInterrupt] at this)
  · rename_i hw
    exact walk_receiveQueued hi hp hf fun hm => hw (by have := hi.symm.trans hm.1; simp_all)

end Machine.State
