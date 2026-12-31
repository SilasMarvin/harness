import Machine.Learns

/-!
# What every step keeps of what the log says of interrupts
-/

namespace Machine

open History

namespace State

variable {i j : Input} {n m : Nat} {s s' u : State} {h h' : Option Held}

/-- `u` is `s` with more in the log, which starts nothing, stops nothing and tells nobody of an
interrupt, and maybe with other calls, marks and a newer ticket. -/
structure Alike (s u : State) : Prop where
  log : ∃ es, u.log = s.log ++ es ∧ ∀ e ∈ es, e.isTold = false ∧
    ∀ op, e ≠ .effect (.run op) ∧ ∀ cause, e ≠ .effect (.abort op cause)
  ticket : s.ticket ≤ u.ticket
  phase : u.phase = s.phase
  stop : u.stop = s.stop
  failed : u.failed = s.failed
  op : u.op = s.op
  dropped : u.dropped = s.dropped
  pending : u.pending = s.pending
  samples : u.samples = s.samples
  waits : u.waits = s.waits
  telling : u.telling = s.telling
  interrupt : u.interrupt = s.interrupt
  untold : u.untold = s.untold

theorem Alike.cut (e : Alike s u) {a t : Nat} : Cut u.log a t ↔ Cut s.log a t := by
  obtain ⟨es, hl, he⟩ := e.log
  rw [hl]
  exact cut_other fun op cause hm => ((he _ hm).2 op).2 cause rfl

theorem Alike.run (e : Alike s u) {t : Nat} :
    .effect (.run t) ∈ u.log ↔ .effect (.run t) ∈ s.log := by
  obtain ⟨es, hl, he⟩ := e.log
  rw [hl, List.mem_append]
  exact or_iff_left fun hm => ((he _ hm).2 t).1 rfl

theorem Alike.toldOf (e : Alike s u) {a : Nat} : ToldOf u.log a ↔ ToldOf s.log a := by
  obtain ⟨es, hl, he⟩ := e.log
  rw [hl]
  exact ⟨(told_other fun e hm => (he e hm).1).2 a, fun h => h.append es⟩

theorem Alike.goes (e : Alike s u) : u.Goes ↔ s.Goes := by
  unfold Goes; rw [e.stop, e.failed]

theorem Ran.alike (k : Ran i s none) (e : Alike s u)
    (hj : ∀ t, j.ticket = some t → s.ticket < t) : Ran j u none := by
  refine ⟨fun t ht => ?_, fun t ht => ?_, fun t ht => ?_, ?_, by simp, ?_, fun t ht hr => ?_,
    ?_, ?_⟩
  · refine e.run.mpr (k.chains t ?_)
    simpa only [Chains, e.op, e.samples] using ht
  · obtain ⟨cause, ht⟩ := mem_aborted.mp ht
    obtain ⟨es, hl, he⟩ := e.log
    rw [hl] at ht
    refine e.run.mpr (k.aborted t (mem_aborted.mpr ⟨cause, ?_⟩))
    exact (List.mem_append.mp ht).resolve_right fun hm => ((he _ hm).2 t).2 cause rfl
  · exact Nat.le_trans (k.dated t (e.run.mp ht)) e.ticket
  · simpa only [e.pending, e.run] using k.pending
  · simpa only [e.waits, e.run] using k.waits
  · have := k.dated t (e.run.mp hr)
    have := hj t ht
    omega
  · simpa only [e.op, e.dropped, e.run] using k.dispatch
  · simpa only [e.phase, e.run] using k.starts

theorem Linked.alike (k : Linked i s none) (e : Alike s u) : Linked j u none := by
  refine ⟨?_, ?_, ?_, by simp, ?_⟩
  · simpa only [e.goes, e.samples, e.cut] using k.samples
  · simpa only [e.goes, e.op, e.interrupt, e.cut] using k.op
  · simpa only [e.goes, e.op, e.interrupt] using k.uncut
  · simpa only [e.telling, e.op, e.cut] using k.telling

theorem Spread.alike (k : Spread s none) (e : Alike s u) : Spread u none := by
  refine ⟨?_, fun hg a h => ?_, ?_⟩
  · obtain ⟨es, hl, he⟩ := e.log
    exact hl ▸ (told_other fun e hm => (he e hm).1).1 k.learnt
  · rw [e.interrupt, e.op]
    refine (k.seen (e.goes.mp hg) a (by simpa only [e.samples] using h)).imp id (.imp id ?_)
    obtain ⟨es, hl, -⟩ := e.log
    exact fun h => hl ▸ List.mem_append_left _ h
  · simpa only [e.goes, Waited, e.samples, e.op, e.telling, e.untold, e.interrupt, e.toldOf]
      using k.untold

/-- What the state and the log say of interrupts, together. -/
structure Ledger (i : Input) (s : State) (h : Option Held) : Prop where
  answers : Answers s h
  numbered : Numbered s
  posted : Posted i s h
  ran : Ran i s h
  linked : Linked i s h
  spread : Spread s h

theorem Ledger.new (keepParked : Bool) : Ledger .deliver (.new keepParked) none := by
  refine ⟨.new _, .new _, .new _, ?_, ?_, ?_⟩
  · constructor <;> simp [State.new, Chains, Machine.aborted, Input.ticket]
  · constructor <;> simp [State.new]
  · constructor <;> simp [State.new, Learnt, Waited]

theorem Ledger.act (k : Ledger i s h) (g : Sound s) (p : Apart s) (hi : i.isInterrupt = false)
    (a : Act i n m s h s' h') : Ledger i s' h' where
  answers := k.answers.act g a
  numbered := k.numbered.act a
  posted := k.posted.act k.answers a hi
  ran := k.ran.act k.answers p a
  linked := k.linked.act k.ran g p k.answers k.posted k.numbered.taken a hi
  spread := ⟨k.spread.learnt_act k.linked (a.tellings g k.numbered.due),
    k.spread.seen_act k.ran k.linked g a,
    k.spread.untold_act k.ran k.linked g k.numbered.due a⟩

theorem alike_arrive (hs : ¬ s.Stale i) : Alike s (s.arrive i) :=
  ⟨⟨_, rfl, by simp [Event.isTold]⟩, Stale.grows hs, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl,
    rfl, rfl⟩

/-- The input comes with a ticket that nothing is known of. -/
theorem Ledger.arrive (k : Ledger .deliver s none) (g : Good s) (hs : ¬ s.Stale i)
    (hi : i.isInterrupt = false) : Ledger i (s.arrive i) i.held := by
  have e := alike_arrive hs
  have r : Ran i (s.arrive i) none := k.ran.alike e fun t => Stale.newer hs
  have l : Linked i (s.arrive i) none := k.linked.alike e
  have p := k.spread.alike e
  have hh : ∀ x, i.held = some x → i.ticket = some x.op ∧ x.by_ = none := by
    intro x hx
    cases i <;> cases hx <;> exact ⟨rfl, rfl⟩
  refine ⟨k.answers.arrive hs, ?_, k.posted.arrive hs hi, ?_, ?_, ?_⟩
  · exact k.numbered.silent rfl rfl rfl (by simp [Event.silent]) k.numbered.due
  · refine { r with held := fun x hx hr => ?_ }
    have ht := (hh x hx).1
    have hn := Stale.newer hs ht
    refine ⟨r.brings _ ht, by simp [State.arrive, ht], fun q hq => ?_⟩
    have := (g.apart.pending q hq).1
    omega
  · refine { l with held := fun _ x hx => ?_ }
    obtain ⟨ht, hb⟩ := hh x hx
    refine ⟨fun a ha => by simp [hb] at ha, fun _ a hc => ?_⟩
    exact absurd (r.aborted _ hc.aborted) (r.brings _ ht)
  · refine ⟨p.learnt, fun hg a h => p.seen hg a (h.imp id ?_), fun hg a h =>
      p.untold hg a (h.imp id (.imp id ?_))⟩
    all_goals
      rintro ⟨x, hx, hb⟩
      simp [(hh x hx).2] at hb

theorem abort_alike (cause : Cause) :
    Alike ((s.abortOp cause).abortSamples cause) (s.abort cause) := by
  simp only [abort]
  generalize (s.abortOp cause).abortSamples cause = u
  rw [abortCalls_eq]
  refine ⟨⟨_, rfl, fun e he => ?_⟩, Nat.le_refl _, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl,
    rfl⟩
  split at he <;> simp only [List.mem_map, List.not_mem_nil] at he
  obtain ⟨_, -, rfl⟩ := he
  simp [Event.isTold]

/-- What the log has more once an interrupt cut what runs. -/
theorem hit_log (s : State) : ∃ es, ((s.abortOp .cancelled).abortSamples .cancelled).log =
    s.log ++ es ∧ ∀ e ∈ es, ∃ op ∈ s.uncut, e = .effect (.abort op .cancelled) := by
  refine ⟨_, by simp only [abortSamples, abortOp, sayAll, List.append_assoc]; rfl, ?_⟩
  intro e he
  rcases List.mem_append.mp he with he | he
  · split at he <;> simp at he <;> subst he <;> exact ⟨_, mem_uncut.mpr (.inl (by simp [*])), rfl⟩
  · simp only [List.map_map, List.mem_map, List.mem_filter, Bool.and_eq_true,
      Bool.not_eq_eq_eq_not, Bool.not_true] at he
    obtain ⟨x, ⟨hx, h1, h2⟩, rfl⟩ := he
    exact ⟨x.op, mem_uncut.mpr (.inr ⟨x, hx, h1, h2, rfl⟩), rfl⟩

theorem uncut_chains {t : Nat} (h : t ∈ s.uncut) : s.Chains t := by
  rcases mem_uncut.mp h with (h | h) | ⟨x, h1, -, h2, h3⟩
  · exact .inl ⟨_, h⟩
  · exact .inr (.inl ⟨_, h⟩)
  · exact .inr (.inr ⟨x, h1, h3, h2⟩)

theorem Ran.hit (k : Ran i s none) (x : Interrupt) (hj : j.ticket = none) :
    Ran j ((({ s with interrupt := some x } : State).abortOp .cancelled).abortSamples .cancelled)
      none := by
  obtain ⟨es, hl, he⟩ := hit_log { s with interrupt := some x }
  have run : ∀ {t}, .effect (.run t) ∈ ((({ s with interrupt := some x } : State).abortOp
      .cancelled).abortSamples .cancelled).log ↔ .effect (.run t) ∈ s.log := by
    intro t
    rw [hl, List.mem_append]
    refine or_iff_left fun hm => ?_
    obtain ⟨_, -, h⟩ := he _ hm
    cases h
  refine ⟨fun t ht => ?_, fun t ht => ?_, fun t ht => k.dated t (run.mp ht), fun p hp hr =>
    k.pending p hp (run.mp hr), by simp, fun w hw hr => k.waits w hw (run.mp hr), by simp [hj],
    fun t max ho hd hr => k.dispatch t max ?_ hd (run.mp hr), fun hp t hr => k.starts hp t
      (run.mp hr)⟩
  · refine run.mpr (k.chains t ?_)
    unfold Chains at ht ⊢
    simp only [abortSamples, abortOp, sayAll] at ht
    rcases ht with ⟨c, h⟩ | ⟨c, h⟩ | ⟨y, hy, h1, h2⟩
    · left; cases ho : s.op <;> simp_all
    · right; left; cases ho : s.op <;> simp_all
    · right; right
      obtain ⟨z, hz, rfl⟩ := List.mem_map.mp hy
      refine ⟨z, hz, ?_, ?_⟩
      · split at h1 <;> exact h1
      · split at h2 <;> exact h2
  · refine run.mpr ?_
    obtain ⟨cause, ht⟩ := mem_aborted.mp ht
    rw [hl] at ht
    rcases List.mem_append.mp ht with ht | ht
    · exact k.aborted t (mem_aborted.mpr ⟨cause, ht⟩)
    · obtain ⟨op, h1, h2⟩ := he _ ht
      cases h2
      exact k.chains t (uncut_chains (s := s) h1)
  · simp only [abortSamples, abortOp, sayAll] at ho
    cases h : s.op <;> simp_all

theorem Spread.hit (k : Spread s none) {x : Interrupt} (h0 : s.interrupt = none) (hg : s.Goes) :
    Spread ((({ s with interrupt := some x } : State).abortOp .cancelled).abortSamples .cancelled)
      none := by
  obtain ⟨es, hl, he⟩ := hit_log { s with interrupt := some x }
  have ht : ∀ e ∈ es, e.isTold = false := fun e hm => by
    obtain ⟨_, -, rfl⟩ := he e hm; rfl
  have old : ∀ a, (∃ y ∈ ((({ s with interrupt := some x } : State).abortOp
      .cancelled).abortSamples .cancelled).samples, y.ended = false ∧ y.by_ = some a) →
      a = x.op ∨ ∃ y ∈ s.samples, y.ended = false ∧ y.by_ = some a := by
    rintro a ⟨y, hy, h1, h2⟩
    simp only [abortSamples, abortOp, sayAll] at hy
    obtain ⟨z, hz, rfl⟩ := List.mem_map.mp hy
    split at h2
    · simp at h2; exact .inl h2.symm
    · rw [ite_eq_right ‹_›] at h1; exact .inr ⟨z, hz, h1, h2⟩
  have hop : ∀ a, s.op = .reporting a ↔ ((({ s with interrupt := some x } : State).abortOp
      .cancelled).abortSamples .cancelled).op = .reporting a := by
    intro a
    simp only [abortSamples, abortOp, sayAll]
    cases s.op <;> simp
  refine ⟨hl ▸ (told_other ht).1 k.learnt, fun _ a h => ?_, fun _ a h => ?_⟩
  · rcases h with h | ⟨_, ⟨⟩, _⟩
    rcases old a h with rfl | h
    · exact .inl rfl
    · rcases k.seen hg a (.inl h) with h | h | h
      · simp [h0] at h
      · exact .inr (.inl ((hop a).mp h))
      · exact .inr (.inr (hl ▸ List.mem_append_left _ h))
  · have h : a = x.op ∨ s.Waited none a := by
      rcases h with h | ⟨h, h1⟩ | ⟨_, ⟨⟩, _⟩
      · exact (old a h).imp id .inl
      · exact .inr (.inr (.inl ⟨(hop a).mpr h, h1⟩))
    rcases h with rfl | h
    · exact .inr (.inl rfl)
    · rcases k.untold hg a h with h | h | h
      · exact .inl h
      · simp [h0] at h
      · exact .inr (.inr (hl ▸ h.append es))

/-- The input leaves the interrupts that were accepted before as they were. -/
theorem accepted_arrive (w : Answers s none) (hs : ¬ s.Stale i) {a : Nat}
    (hi : i.ticket ≠ some a) (h : Accepted (s.arrive i).log a) : Accepted s.log a := by
  obtain ⟨h1, h2, h3⟩ := h
  have ha : admitted (s.arrive i).log = admitted s.log ++ i.ticket.toList := by
    show admitted (s.log ++ [.input i]) = _
    rw [admitted_snoc]
    cases ht : i.ticket with
    | none => simp [ht]
    | some op =>
      simp only [ht]
      rw [ite_eq_left (by rw [← w.ticket]; exact Stale.newer hs ht)]
      rfl
  have hr : replies (s.arrive i).log = replies s.log := by simp [State.arrive, replies]
  have ht : Machine.taken (s.arrive i).log = Machine.taken s.log := by
    simp [State.arrive, Machine.taken]
  have hb : brought (s.arrive i).log a = brought s.log a := by
    show brought (s.log ++ [.input i]) a = _
    rw [brought_append]
    have : brought [.input i] a = none := by simp [brought, hi]
    rw [this, Option.or_none]
  rw [ha, List.mem_append] at h1
  rw [hr] at h2
  rw [ht, hb] at h3
  refine ⟨h1.resolve_right fun h => ?_, h2, h3⟩
  cases ht : i.ticket <;> simp [ht] at h hi
  exact hi h.symm

/-- Every answer to an interrupt, but for that of its report, is one of an interrupt that is not
accepted. -/
theorem Ledger.meet (k : Ledger .deliver s none) (g : Good s) (c : i.Counted) (hs : ¬ s.Stale i)
    (hi : i.isInterrupt = true) : Ledger .deliver ((s.arrive i).take i) none := by
  have e := alike_arrive hs
  have wa := k.answers.arrive hs
  have w := k.answers.take g c hs
  have n : Numbered ((s.arrive i).take i) := by
    refine g.take_ind (P := fun t _ => Numbered t) c hs (fun _ => ?_) ?_ fun _ _ p a => p.act a
    · exact k.numbered.silent rfl rfl rfl (by simp [Event.silent]) k.numbered.due
    · intro d _ n m t h hd _ a _
      subst hd
      simp [Input.isInterrupt] at hi
  have z := k.posted.meet hs (take_met (s.arrive i) hi)
  have z0 := fun t => k.posted.brings (i := i) hs (t := t)
  have hm := take_met (s.arrive i) hi
  have nt : ∀ t, Input.deliver.ticket = some t → s.ticket < t := by simp [Input.ticket]
  generalize (s.arrive i).take i = u at w n z hm
  cases hm with
  | @told op r ht hr =>
    have e' : Alike s ((s.arrive i).tell op r) := by
      refine ⟨⟨[.input i, .effect (.reply op r)], by simp [State.arrive, tell, say], ?_⟩,
        e.ticket, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl⟩
      rcases hr with rfl | ⟨_, rfl⟩ | rfl <;> simp [invalid, Event.isTold]
    exact ⟨w, n, z, k.ran.alike e' nt, k.linked.alike e', k.spread.alike e'⟩
  | @noted op d note =>
    have e' : Alike s { s.arrive i with marks := (s.arrive i).marks ++ [⟨d, ⟨op, note⟩⟩] } :=
      ⟨e.log, e.ticket, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl⟩
    exact ⟨w, n, z, k.ran.alike e' nt, k.linked.alike e', k.spread.alike e'⟩
  | @accepted op note hi' h0 hc =>
    have ht : i.ticket = some op := by
      rcases hi' with ⟨rfl, -⟩ | ⟨_, rfl, -⟩ <;> rfl
    have hg : (s.arrive i).Goes := by
      unfold canBeInterrupted at hc; constructor <;> simp_all
    have acc : Accepted (s.arrive i).log op := by
      have hh : ∃ x, i.held = some x ∧ x.op = op := by
        rcases hi' with ⟨rfl, -⟩ | ⟨_, rfl, -⟩ <;> exact ⟨_, rfl, rfl⟩
      obtain ⟨x, hx, rfl⟩ := hh
      obtain ⟨h1, h2⟩ := wa.held hx
      refine ⟨h1, h2, ?_⟩
      have hb := z0 _ ht
      rcases hi' with ⟨rfl, -⟩ | ⟨d, rfl, h3, -⟩
      · exact .inl ⟨_, hb⟩
      · refine .inr ⟨_, _, hb, ?_⟩
        have : Machine.taken (s.arrive (.interruptDelivery x.op d note)).log =
            Machine.taken s.log := by simp [State.arrive, Machine.taken]
        rw [this, ← k.numbered.taken]
        exact h3
    have ea := abort_alike (s := { s.arrive i with interrupt := some ⟨op, note⟩ }) .cancelled
    refine ⟨w, n, z, ?_, ?_, ?_⟩
    · exact ((k.ran.alike e fun t => Stale.newer hs).hit ⟨op, note⟩ (j := .deliver) rfl).alike ea
        (by simp [Input.ticket])
    · refine (Linked.hit (j := .deliver) (k.linked.alike e : Linked i (s.arrive i) none)
        (g.sound.arrive _ _) (g.apart.arrive _ (Stale.grows hs)) wa s.marks hc h0 acc ?_).alike ea
      intro a ha
      by_cases h : a = op
      · exact .inl h
      · have ha := accepted_arrive k.answers hs (by rw [ht]; simpa using Ne.symm h) ha
        refine .inr ((k.posted.accepted k.answers k.numbered.taken ha).resolve_left ?_)
        have h0 : s.interrupt = none := h0
        simp [h0]
    · exact ((k.spread.alike e).hit h0 hg).alike ea

theorem Ledger.take (k : Ledger .deliver s none) (g : Good s) (c : i.Counted)
    (hs : ¬ s.Stale i) : Ledger .deliver ((s.arrive i).take i) none := by
  by_cases hi : i.isInterrupt = true
  · exact k.meet g c hs hi
  simp only [Bool.not_eq_true] at hi
  have ka := k.arrive g hs hi
  have r : Ledger i ((s.arrive i).take i) none := by
    refine g.take_ind (P := Ledger i) c hs (fun _ => ka) ?_ fun g _ p a =>
      p.act g.sound g.apart hi a
    intro d w' n m t h hd _ a _
    subst hd
    exact ka.act (g.sound.arrive _ _) (g.apart.arrive _ (Stale.grows hs)) hi a
  refine ⟨r.answers, r.numbered, k.posted.take k.answers g c hs, ?_, ?_, r.spread⟩
  · exact { r.ran with brings := by simp [Input.ticket], held := by simp }
  · exact { r.linked with held := by simp }

/-- A refused input changes nothing of this. -/
theorem alike_refused : Alike s
    (({ s with log := s.log ++ [.input i] } : State).say (.refused .usedTicket)) :=
  ⟨⟨[.input i, .effect (.refused .usedTicket)], by simp [say], by simp [Event.isTold]⟩,
    Nat.le_refl _, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl⟩

theorem Ledger.settle (k : Ledger .deliver s none) (g : Good s) :
    Ledger .deliver s.settle none :=
  g.settle_held k fun g p a => p.act g.sound g.apart rfl a

theorem Ledger.step (k : Ledger .deliver s none) (g : Good s) (c : i.Counted) :
    Ledger .deliver (s.step i) none := by
  have w := k.answers.step g c
  have n := k.numbered.step g c
  have p := k.posted.step k.answers g c
  rcases step_eq s i with ⟨-, h⟩ | ⟨hs, h⟩ <;> rw [h] at w n p ⊢
  · exact ⟨w, n, p, k.ran.alike alike_refused (by simp [Input.ticket]),
      k.linked.alike alike_refused, k.spread.alike alike_refused⟩
  · exact (k.take g c hs).settle (g.take c hs)

end State
end Machine
