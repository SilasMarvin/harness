import Machine.Abandoned
import Machine.Dropped

/-!
# What each step does to the calls of a dispatch that was dropped
-/

namespace Machine

open History

/-- The input that brought a ticket for an operation asked for it. -/
theorem brought_asked {log : List Event} {op : Nat} {request : Request}
    (h : brought log op = some (.begin op request)) : asked log op = some request := by
  induction log with
  | nil => simp [brought] at h
  | cons e log ih =>
    unfold brought asked at *
    rw [List.findSome?_cons] at h ⊢
    cases e with
    | effect e => exact ih h
    | input i =>
      by_cases ht : i.ticket = some op
      · simp only [ht, ite_true, Option.some.injEq] at h
        simp [h]
      · simp only [ht, ite_false] at h
        cases i <;> simp only [Input.ticket, Option.some.injEq] at ht <;> simp [ht, ih h]

theorem asked_begins {log : List Event} {op : Nat} {request : Request}
    (h : brought log op = some (.begin op request)) (es : List Event) :
    asked (log ++ es) op = asked log op := by
  have := brought_asked h
  rw [this, asked_append es this]

namespace State

variable {i : Input} {n m c k op : Nat} {s s' t u : State} {h h' : Option Held} {D : Nat → Prop}
  {before : List Entry}

/-! ### The samples are no dispatches -/

/-- The ticket was brought for another operation than a dispatch. -/
def Other (log : List Event) (t : Nat) : Prop :=
  ∃ r, asked log t = some r ∧ isDispatch r = false

/-- What ended or runs as a sample is no dispatch. -/
def Aside (s : State) : Prop := ∀ x ∈ s.samples, Other s.log x.op

theorem Other.append {log : List Event} {t : Nat} (k : Other log t) (es : List Event) :
    Other (log ++ es) t := by
  obtain ⟨r, h1, h2⟩ := k
  exact ⟨r, asked_append es h1, h2⟩

theorem Aside.act (k : Aside s) (w : Kinds s h) (e : ∀ op, i.ends op → Other s.log op)
    (a : Act i n m s h s' h') : Aside s' := by
  obtain ⟨es, hl, -⟩ := a.returns
  have up : ∀ {t}, Other s.log t → Other s'.log t := fun h => hl ▸ h.append es
  have h1 : ∀ x ∈ s.samples, Other s'.log x.op := fun x hx => up (k x hx)
  have h2 : ∀ op, i.ends op → Other s'.log op := fun op h => up (e op h)
  have h3 : ∀ x, h = some x → x.request = some .sample → Other s'.log x.op := fun x hx hr =>
    up ⟨_, w.held x hx _ hr, rfl⟩
  clear up hl k w e
  unfold Aside
  generalize Other s'.log = O at *
  acts a
  all_goals first | exact h1 | try grind

/-- The end of what is no chain changes nothing. -/
theorem Aside.unended (k : Aside s) (w : Kinds s none) (hi : i.ends op) (ho : ¬ Other s.log op) :
    s.take i = s := by
  have h1 : ∀ x ∈ s.samples, x.op ≠ op := fun x hx h => ho (h ▸ k x hx)
  have h2 : ∀ cut, s.op ≠ .context op cut := fun cut h => ho ⟨_, w.context op cut h, rfl⟩
  have h3 : ∀ cut, s.op ≠ .call op cut := fun cut h =>
    ho ((w.call op cut h).elim (⟨_, ·, rfl⟩) (⟨_, ·, rfl⟩))
  have h4 : s.isSampling op = false := by
    have : s.samples.find? (·.op = op) = none := by
      rw [List.find?_eq_none]; simpa using h1
    simp [isSampling, this]
  unfold Input.ends at hi
  split at hi <;> try exact absurd hi id
  · cases hi
    simp only [take, contextEnded]
    split
    · split
      · rename_i h; subst h; exact absurd ‹s.op = _› (h2 _)
      · rfl
    · rfl
  · cases hi
    simp only [take, modelEnded, sampleEnded, h4]
    split
    · split
      · rename_i h; subst h; exact absurd ‹s.op = _› (h3 _)
      · simp
    · simp

theorem Aside.step (k : Aside s) (w : Chained s) (g : Good s) (c : i.Counted) :
    Aside (s.step i) := by
  rcases step_eq s i with ⟨-, h⟩ | ⟨hs, h⟩ <;> rw [h]
  · intro x hx
    simp only [say, List.append_assoc]
    exact (k x hx).append _
  have ka : Aside (s.arrive i) := fun x hx => (k x hx).append _
  have wa := w.kinds.arrive (i := i) w.dated hs
  have wt := w.kinds.take g c w.dated hs
  suffices ht : Aside ((s.arrive i).take i) from
    ((g.take c hs).settle_held (P := fun t h => Kinds t h ∧ Aside t) ⟨wt, ht⟩ fun _ p a =>
      ⟨p.1.act a, p.2.act p.1 (by simp [Input.ends]) a⟩).2
  by_cases he : ∀ op, i.ends op → Other (s.arrive i).log op
  · refine (g.take_ind (P := fun t h => Kinds t h ∧ Aside t ∧ ∀ op, i.ends op → Other t.log op)
      c hs (fun _ => ⟨wa, ka, he⟩) ?_ ?_).2.1
    · intro d w n m t h hi _ a _
      subst hi
      exact ⟨wa.act a, ka.act wa he a, by simp [Input.ends]⟩
    · intro n m t t' h h' _ _ p a
      obtain ⟨es, hl, -⟩ := a.returns
      exact ⟨p.1.act a, p.2.1.act p.1 p.2.2 a, fun op h => hl ▸ (p.2.2 op h).append es⟩
  · obtain ⟨op, h1⟩ := Classical.not_forall.mp he
    obtain ⟨h1, h2⟩ := Classical.not_imp.mp h1
    rw [ka.unended ⟨by simp, wa.pending, wa.context, wa.call, wa.samples⟩ h1 h2]
    exact ka

/-! ### Where a dispatch is that has no answer -/

theorem dispatch_slots (p : Placed (brought s.log) i s none) (w : Kinds s none) (k : Aside s)
    {max : Nat} (hb : brought s.log op = some (.begin op (.dispatch max))) (ho : op ∈ s.owed none) :
    (∃ max, s.op = .dispatch op max ∧ s.dropped = false) ∨ s.op = .writing op ∨ op ∈ s.telling ∨
      ∃ p ∈ s.pending, p.op = op ∧ p.dropped = false ∧ isDispatch p.request = true := by
  have no : ¬ Beside (brought s.log) op := by
    rintro ⟨j, h1, h2, -⟩
    exact h2 _ (Option.some.inj (h1.symm.trans hb))
  have ha := brought_asked hb
  unfold State.owed at ho
  simp only [List.mem_append] at ho
  rcases ho with ((((((((ho | ho) | ho) | ho) | ho) | ho) | ho) | ho) | ho) | ho
  · simp at ho
  · simp at ho; obtain ⟨x, hx, rfl⟩ := ho; exact absurd (p.resume x hx) no
  · obtain ⟨u, hu, ht⟩ := List.mem_flatMap.mp ho
    exact absurd (p.thens u hu op ht) no
  · unfold opOwed at ho
    split at ho <;> simp at ho
    cases hq : s.op <;> simp only [hq, Op.ticket, reduceCtorEq, Option.some.injEq] at ho
    · subst ho; exact absurd (ha.symm.trans (w.context _ _ hq)) (by simp)
    · subst ho; rcases w.call _ _ hq with h | h <;> exact absurd (ha.symm.trans h) (by simp)
    · subst ho; exact .inl ⟨_, rfl, by simpa using ‹¬ s.dropped = true›⟩
    · subst ho; exact .inr (.inl rfl)
  · simp only [pendingOwed, List.mem_map, List.mem_filter, Bool.not_eq_eq_eq_not,
      Bool.not_true] at ho
    obtain ⟨q, ⟨h1, h2⟩, h3⟩ := ho
    have := p.pending q h1
    simp only [h3, hb, Option.some.injEq, Input.begin.injEq, true_and] at this
    exact .inr (.inr (.inr ⟨q, h1, h3, h2, by rw [← this]; rfl⟩))
  · simp at ho
    obtain ⟨x, hx, rfl⟩ := ho
    obtain ⟨r, h1, h2⟩ := k x hx
    rw [ha] at h1
    cases h1
    simp [isDispatch] at h2
  · simp at ho
    obtain ⟨x, hx, rfl⟩ := ho
    exact absurd ((p.waits x hx).1.symm.trans hb) (by simp)
  · simp at ho; obtain ⟨x, hx, rfl⟩ := ho; exact absurd (p.interrupt x hx) no
  · simp at ho; obtain ⟨x, hx, rfl⟩ := ho; exact absurd (p.marks x hx) no
  · exact .inr (.inr (.inl ho))

/-- What is dropped goes on as such if it is a dispatch. -/
theorem dropOp_abandons (g : Sound s) (all : (s.owed none).count op ≤ 1)
    (k : (∃ max, s.op = .dispatch op max ∧ s.dropped = false) ∨
      ∃ p ∈ s.pending, p.op = op ∧ p.dropped = false ∧ isDispatch p.request = true) :
    Abandoning op (s.dropOp op) := by
  simp only [owed, List.count_append] at all
  have pos : 0 < (opOwed s.dropped s.op).count op + (pendingOwed s.pending).count op := by
    rcases k with ⟨max, h1, h2⟩ | ⟨p, h1, h2, h3, -⟩
    · simp [h1, h2, opOwed, Op.ticket]
    · refine Nat.lt_add_left _ (List.count_pos_iff.mpr ?_)
      exact List.mem_map.mpr ⟨p, List.mem_filter.mpr ⟨h1, by simp [h3]⟩, h2⟩
  have h1 : ∀ x ∈ s.samples, x.op ≠ op := fun x hx h => by
    have := List.count_pos_iff.mpr (List.mem_map.mpr ⟨x, hx, h⟩ : op ∈ s.samples.map Sample.op)
    omega
  have h2 : op ∉ s.telling := fun h => by
    have := List.count_pos_iff.mpr h
    omega
  have wake : ∀ u : State, Abandoning op u → Abandoning op u.wakeIfNoneWaits := fun u h => by
    unfold wakeIfNoneWaits; split <;> exact h
  simp only [dropOp, dropWaiting_eq h1 h2]
  rcases k with ⟨max, h3, h4⟩ | ⟨p, h3, h4, h5, h6⟩
  · have h5 : (s.waits.any (·.op = op) ||
        s.pending.any (fun p => p.op = op ∧ ¬ p.dropped)) = false := by
      refine Bool.eq_false_iff.mpr fun h => ?_
      have h5 := (count_waiting s op).mp h
      simp only [h3, h4, opOwed, Op.ticket] at all
      simp at all
      omega
    have h6 : op ∉ s.roused := by simp [g.unroused (by simp [h3, Op.ticket]) h4]
    simp only [h5, h6, h3, h4]
    exact .inl ⟨max, by simp [abortCalls_eq, tell, say, h3], by simp [abortCalls_eq, tell, say]⟩
  · have h7 : (s.waits.any (·.op = op) ||
        s.pending.any (fun p => p.op = op ∧ ¬ p.dropped)) = true := by
      rw [Bool.or_eq_true]
      exact .inr (List.any_eq_true.mpr ⟨p, h3, by simp [h4, h5]⟩)
    simp only [h7, ite_true]
    refine wake _ (.inr ⟨p.drop op, List.mem_filter.mpr ⟨List.mem_map_of_mem h3, ?_⟩, ?_, ?_⟩) <;>
      simp [Pending.drop, h4, h6]

theorem returned_abandons (g : Sound s)
    (k : (∃ max, s.op = .dispatch op max ∧ s.dropped = false) ∨
      ∃ p ∈ s.pending, p.op = op ∧ p.dropped = false ∧ isDispatch p.request = true) :
    Abandoning op s.returned := by
  have hp : s.phase = .running := by
    have := g.phase
    cases h : s.phase <;> rw [h] at this
    case finishing =>
      obtain ⟨-, -, h1, -, -, -, -, -, h2⟩ := this
      rcases k with ⟨max, h3, h4⟩ | ⟨p, h3, -, h4, -⟩
      · simp [h3, h4] at h2
      · simp [h1 p h3] at h4
    all_goals
      have h1 := this.1
      rcases k with ⟨max, h3, h4⟩ | ⟨p, h3, -⟩
      · simp [h1.op] at h3
      · simp [h1.pending] at h3
  rw [returned_eq g hp]
  rcases k with ⟨max, h3, h4⟩ | ⟨p, h3, h4, h5, h6⟩
  · exact .inl ⟨max, by simp [h3, h4, abortCalls_eq, forgetInterrupts, forgetInterrupt, sayAll,
      say, leave], by simp [h3, h4, abortCalls_eq, forgetInterrupts, forgetInterrupt, sayAll,
      say, leave]⟩
  · refine .inr ⟨{ p with dropped := true }, ?_, h4, rfl⟩
    have : ({ p with dropped := true } : Pending) ∈ dropAll s.pending :=
      List.mem_map_of_mem (f := fun p : Pending => { p with dropped := true })
        (List.mem_filter.mpr ⟨h3, h6⟩)
    repeat' split
    all_goals
      simpa [abortCalls_eq, forgetInterrupts, forgetInterrupt, sayAll, say, leave] using this

/-! ### What leaves the writes alone -/

/-- `u` is `s` but for what neither the journal nor the writes that wait depend on. -/
structure Still (s u : State) : Prop where
  queue : u.queue = s.queue
  writing : u.writing = s.writing
  history : u.history = s.history
  stop : u.stop = s.stop
  phase : u.phase = .new → s.phase = .new
  log : ∃ es, u.log = s.log ++ es ∧ ∀ e ∈ es, e.quiet

theorem Still.of (hq : u.queue = s.queue) (hw : u.writing = s.writing) (hh : u.history = s.history)
    (hs : u.stop = s.stop) (hp : u.phase = .new → s.phase = .new) {es : List Event}
    (hl : u.log = s.log ++ es) (he : ∀ e ∈ es, e.quiet) : Still s u :=
  ⟨hq, hw, hh, hs, hp, es, hl, he⟩

theorem Still.trans (a : Still s t) (b : Still t u) : Still s u := by
  obtain ⟨es, h1, h2⟩ := a.log
  obtain ⟨fs, h3, h4⟩ := b.log
  refine .of (b.queue.trans a.queue) (b.writing.trans a.writing) (b.history.trans a.history)
    (b.stop.trans a.stop) (a.phase ∘ b.phase) (es := es ++ fs)
    (by rw [h3, h1, List.append_assoc]) ?_
  exact fun e he => (List.mem_append.mp he).elim (h2 e) (h4 e)

theorem Still.same (hq : u.queue = s.queue) (hw : u.writing = s.writing)
    (hh : u.history = s.history) (hs : u.stop = s.stop) (hp : u.phase = s.phase)
    (hl : u.log = s.log) : Still s u :=
  .of hq hw hh hs (hp ▸ id) (es := []) (by simp [hl]) (by simp)

theorem still_waiting (s : State) (op : Nat) : Still s (s.dropWaiting op).2 := by
  cases h : s.samples.foldl (fun found x => if x.op = op then some x else found) none with
  | some x =>
    simp only [dropWaiting, removeSample, h, Option.isSome_some, ite_true]
    exact .same rfl rfl rfl rfl rfl rfl
  | none =>
    simp only [dropWaiting, removeSample, h, Option.isSome_none, Bool.false_eq_true, ite_false]
    split <;> exact .same rfl rfl rfl rfl rfl rfl

theorem still_wake (s : State) : Still s s.wakeIfNoneWaits := by
  unfold wakeIfNoneWaits
  split <;> exact .same rfl rfl rfl rfl rfl rfl

theorem still_tell (s : State) (op : Nat) (r : Reply) : Still s (s.tell op r) :=
  .of rfl rfl rfl rfl id rfl (by simp [Event.quiet])

theorem still_calls (s : State) (cause : Cause) : Still s (s.abortCalls cause) := by
  rw [abortCalls_eq]
  exact .of rfl rfl rfl rfl id rfl (by grind [Event.quiet])

theorem still_drop (s : State) (op : Nat) : Still s (s.dropOp op) := by
  have key := still_waiting s op
  have ends : ∀ t : State, Still t (t.endOp op (.error .dropped)) := fun t =>
    .of rfl rfl rfl rfl id rfl (by grind [Event.quiet])
  unfold dropOp
  generalize s.dropWaiting op = r at key ⊢
  obtain ⟨found, t⟩ := r
  refine key.trans ?_
  have mark : Still t { t with dropped := true } := .same rfl rfl rfl rfl rfl rfl
  simp only
  repeat' split
  all_goals first
    | exact .same rfl rfl rfl rfl rfl rfl
    | exact ends t
    | exact (still_tell t _ _).trans (still_wake _)
    | (refine Still.trans ?_ (still_wake _); exact .same rfl rfl rfl rfl rfl rfl)
    | exact mark.trans ((still_tell _ _ _).trans (still_calls _ _))
    | exact mark.trans (still_tell _ _ _)

theorem still_returned (g : Sound s) : Still s s.returned := by
  by_cases hp : s.phase = .running
  · have h1 : Still s s.leave := .of rfl rfl rfl rfl (by simp [leave]) rfl (by grind [Event.quiet])
    have h2 : ∀ (t : State) (cause : Cause),
        Still t (t.forgetInterrupts.say (.closeChildren cause)) := fun t cause => by
      simp only [forgetInterrupts, forgetInterrupt, sayAll, say, List.append_assoc]
      exact .of rfl rfl rfl rfl id rfl (by grind [Event.quiet])
    rw [returned_eq g hp]
    refine Still.trans (t := match s.op with
      | .dispatch _ _ => if s.dropped then s.leave else s.leave.abortCalls .cancelled
      | _ => s.leave) ?_ (h2 _ _)
    repeat' split
    all_goals first | exact h1 | exact h1.trans (still_calls _ _)
  · unfold returned
    rw [ite_eq_left hp]
    exact .same rfl rfl rfl rfl rfl rfl

theorem still_met (a : Met i s u) : Still s u := by
  cases a with
  | told => exact still_tell s _ _
  | noted => exact .same rfl rfl rfl rfl rfl rfl
  | accepted =>
    simp only [abort, abortSamples, abortOp, abortCalls_eq, sayAll, List.append_assoc]
    exact .of rfl rfl rfl rfl id rfl (by grind [Event.quiet])

/-! ### The calls of one dispatch -/

/-- What a write is to say that is made once `n` events happened. The entries `before` were durable
when the dispatch was dropped, and the call `c` was open. -/
def Answering (before : List Entry) (c n : Nat) (past : List Event) (items : List Item) : Prop :=
  n ≤ past.length → (∃ cause, .finished cause ∈ items.map (·.entry)) → ¬ Failed past →
    recorded past ≠ some .shutDown →
      AnsweredSince before c (Machine.durable past ++ items.map (·.entry))

/-- The call `c`, which the dispatch `op` left open that was dropped, is answered by the finish. -/
structure Followed (op : Nat) (before : List Entry) (c n : Nat) (s : State) : Prop where
  begun : s.phase ≠ .new
  owed : Owed op before c s
  writes : EachWrite (Answering before c n) s.log

theorem Still.coming (k : Still s u) : u.coming = s.coming ∧ u.now = s.now := by
  obtain ⟨es, hl, he⟩ := k.log
  simp only [State.coming, now, hl, book_quiet he, k.queue, k.writing, k.history, and_self]

theorem Watched.still (w : Watched before c s) (k : Still s u) : Watched before c u := by
  obtain ⟨h1, h2⟩ := k.coming
  obtain ⟨es, hl, -⟩ := k.log
  rw [Watched, h1, h2, k.queue]
  exact w.imp (fun h => hl ▸ failed_append h es) id

/-- An action that writes the finish writes all that waits. -/
theorem _root_.Machine.Act.finishAnswers (a : Act i n m s h s' h') (g : Sound s) (q : Queued s)
    (p : s.stop = recorded s.log) (hf : s.writing = none → (book s.log).flight = none)
    (o : Owed op before c s) (w : EachWrite (Answering before c k) s.log) :
    EachWrite (Answering before c k) s'.log := by
  by_cases hw : s'.writing = s.writing
  · obtain ⟨⟨es, hl, hq⟩, -⟩ := a.quiet hw
    exact hl ▸ w.quiet hq
  rcases a.moves hw g.new_writing with ⟨v, rest, after, h1, h2, -, -, -, -, -, h7, -⟩ |
    ⟨-, -, -, ⟨es, hl, hq⟩, -⟩
  · rw [h7]
    refine w.write fun _ ⟨cause, hc⟩ h8 h9 => ?_
    have hn := (q.shaped v (by simp [h2])).finished (c := cause) hc
    obtain ⟨hp, ht⟩ := g.finishing (by simp [thens, h2, hn])
    have hr : rest = [] := by
      simpa using ht v.next (rest.map (·.next)) (by simp [thens, h1, h2]) hn
    have idle := g.phase
    rw [hp] at idle
    have := ((o.2.resolve_left h8).resolve_left (p ▸ h9)).resolve_right (by
      rintro (⟨_, h, -⟩ | ⟨_, h, -⟩)
      · simp [idle.1.op] at h
      · simp [idle.1.pending] at h)
    simpa [coming, hf h1, h2, hr, Write.entries] using this
  · exact hl ▸ w.quiet hq

theorem _root_.Machine.Act.begun (a : Act i n m s h s' h') (hn : s.phase ≠ .new) :
    s'.phase ≠ .new := by
  acts a <;> first | exact hn | simp

theorem Followed.act (f : Followed op before c k s) (w : Within i s h) (w' : Within i s' h')
    (a : Act i n m s h s' h') : Followed op before c k s' :=
  ⟨a.begun f.begun, f.owed.act w.queued w.sound w'.failure w.failure w.fails f.begun w.idle a,
    a.finishAnswers w.sound w.queued w.placing.stop w.idle f.owed f.writes⟩

theorem coming_input (o : Disciplined s) (i : Input) :
    Failed (s.log ++ [.input i]) ∨ ((book (s.log ++ [.input i])).durable ++
      (book (s.log ++ [.input i])).flight.getD [] = (book s.log).durable ++
        (book s.log).flight.getD []) := by
  by_cases hi : ∃ d, i = .written d
  · obtain ⟨d, rfl⟩ := hi
    cases hw : s.writing with
    | none => right; have := o.idle hw; rw [book_snoc]; cases d <;> simp [Book.after, this]
    | some w =>
      obtain ⟨es, h1, -⟩ := o.aloft w hw
      cases d with
      | durable => right; rw [book_snoc]; simp [Book.after, h1]
      | failed => exact .inl ⟨es, .failed, ⟨s.log, [], rfl, h1⟩, by simp⟩
      | refused => exact .inl ⟨es, .refused, ⟨s.log, [], rfl, h1⟩, by simp⟩
  · right
    rw [book_snoc]
    cases i <;> first | rfl | exact absurd ⟨_, rfl⟩ hi

theorem Followed.input (f : Followed op before c k s) (o : Disciplined s) (i : Input)
    (ticket : Nat) :
    Followed op before c k { s with log := s.log ++ [.input i], ticket := ticket } := by
  refine ⟨f.begun, ?_, f.writes.append (by simp)⟩
  rcases coming_input o i with h | h
  · exact ⟨.inl h, .inl h⟩
  have hc : ({ s with log := s.log ++ [.input i], ticket := ticket } : State).coming =
      s.coming := by simp only [State.coming, h]
  unfold Owed Watched
  rw [hc]
  exact ⟨f.owed.1.imp (failed_append · _) id, f.owed.2.imp (failed_append · _) id⟩

theorem Followed.still (f : Followed op before c k s) (h : Still s u)
    (ha : Abandoning op s → Abandoning op u) : Followed op before c k u := by
  obtain ⟨es, hl, he⟩ := h.log
  refine ⟨fun hp => f.begun (h.phase hp), ⟨f.owed.1.still h, ?_⟩, hl ▸ f.writes.quiet he⟩
  rw [h.coming.1, h.stop]
  exact f.owed.2.imp (fun k => hl ▸ failed_append k es) (.imp id (.imp id ha))

theorem met_abandoning (a : Met i s u) (k : Abandoning op s) : Abandoning op u := by
  cases a with
  | told => exact k
  | noted => exact k
  | accepted =>
    refine k.imp ?_ fun ⟨p, h1, h2⟩ => ⟨p, ?_, h2⟩
    · rintro ⟨max, h1, h2⟩
      exact ⟨max, by simp [abort, abortSamples, abortOp, abortCalls_eq, sayAll, h1],
        by simp [abort, abortSamples, abortOp, abortCalls_eq, sayAll, h1, h2]⟩
    · simp only [abort, abortSamples, abortOp, abortCalls_eq, sayAll]
      exact h1

theorem Followed.settle (f : Followed op before c k s) (w : Within .deliver s none) (g : Good s)
    (o : Ordered s) : Followed op before c k s.settle :=
  (w.settle_ind (P := fun t _ => Followed op before c k t) g o f fun w w' p a => p.act w w' a).2

theorem Followed.take (f : Followed op before c k s) (o : Outside s) (g : Good s) (d : i.Counted)
    (hs : ¬ s.Stale i) : Followed op before c k ((s.arrive i).take i) := by
  have fa := f.input o.ordered.disciplined i
  cases hi : i.isInterrupt with
  | true =>
    have m := take_met (s.arrive i) hi
    exact Followed.still (fa _) (still_met m) (met_abandoning m)
  | false =>
    exact (o.take_ind (P := fun t _ => Followed op before c k t) g d hs hi (fa _)
      fun w w' _ p a => p.act w w' a).2

theorem Followed.step (f : Followed op before c k s) (o : Outside s) (g : Good s) (d : i.Counted) :
    Followed op before c k (s.step i) := by
  have fa := f.input o.ordered.disciplined i
  rcases step_eq s i with ⟨-, h⟩ | ⟨hs, h⟩ <;> rw [h]
  · exact (fa s.ticket).still (.of rfl rfl rfl rfl id rfl (by simp [Event.quiet])) id
  exact (f.take o g d hs).settle (o.take g d hs) (g.take d hs) (o.ordered.take g d hs)

/-! ### The step that drops it -/

/-- What was open when the entries were durable is so yet, or an entry since answers it. -/
theorem Journaled.watched {base : List Entry} (j : Journaled base s)
    (hc : c ∈ openCalls (origin base) (later base ++ Machine.durable s.log)) :
    Watched (Machine.durable s.log) c s := by
  have hc : c ∈ s.history.opened := j.history.opened ▸ hc
  refine .inr ⟨(book s.log).flight.getD [] ++ s.queue.flatMap Write.entries,
    List.append_assoc .., Classical.or_iff_not_imp_left.mpr fun hn last h => ?_⟩
  have h1 : c ∈ s.now.opened := by
    rcases j.flight with ⟨h1, -⟩ | ⟨w, es, h1, h2, h3, -⟩
    · simpa [now, h1] using hc
    · simp only [now, h1]
      refine (all_opens h3 hc).resolve_right fun ⟨e, he, h⟩ => hn ⟨e, ?_, h⟩
      simp [h2, he]
  exact (all_opens (chain_all h) h1).resolve_right fun ⟨e, he, h⟩ =>
    hn ⟨e, List.mem_append_right _ he, h⟩

/-- Once what waits leaves no call open, the call was answered. -/
theorem Watched.shut (w : Watched before c s) (q : Queued s) (hd : s.failed = true → Failed s.log)
    (k : s.failed = false → s.stop ≠ some .shutDown →
      ∀ last, Chain s.now s.queue last → last.opened = []) :
    Failed s.log ∨ s.stop = some .shutDown ∨ AnsweredSince before c s.coming := by
  rcases w with h | ⟨since, h1, h2⟩
  · exact .inl h
  by_cases hs : s.stop = some .shutDown
  · exact .inr (.inl hs)
  cases hf : s.failed with
  | true => exact .inl (hd hf)
  | false =>
    obtain ⟨last, h3, -⟩ := q.chained hf
    refine .inr (.inr ⟨since, h1, h2.resolve_right fun h => ?_⟩)
    have := h last h3
    simp [k hf hs last h3] at this

theorem _root_.Machine.Abandons.begun (d : Abandons s.log op i) (o : Outside s) (g : Good s)
    (w : Kinds s none) (a : Aside s) : s.phase ≠ .new := by
  intro hp
  obtain ⟨⟨max, h1⟩, h2, h3, -⟩ := d
  have := g.sound.phase
  rw [hp] at this
  have := this.1
  rcases dispatch_slots o.placed w a h1 (o.ledger.answers.waiting h2 h3) with
    ⟨_, h, -⟩ | h | h | ⟨p, h, -⟩
  · simp [this.op] at h
  · simp [this.op] at h
  · simp [this.telling] at h
  · simp [this.pending] at h

theorem _root_.Machine.Abandons.taking (d : Abandons s.log op i) (o : Outside s) (g : Good s)
    (w : Kinds s none) (a : Aside s) (sh : Shuts (Dispatches s.log) s none)
    (hw : Watched (Machine.durable s.log) c s) :
    Followed op (Machine.durable s.log) c (s.log.length + 1) ((s.arrive i).take i) := by
  obtain ⟨⟨max, h1⟩, h2, h3, h4⟩ := id d
  have ht : i.ticket = none := by rcases h4 with rfl | rfl <;> rfl
  have slots := dispatch_slots o.placed w a h1 (o.ledger.answers.waiting h2 h3)
  have hd := o.ordered.disciplined
  have hb : book (s.log ++ [.input i]) = book s.log := by
    rw [book_snoc]; rcases h4 with rfl | rfl <;> rfl
  have still : Still (s.arrive i) ((s.arrive i).take i) := by
    rcases h4 with rfl | rfl
    · exact still_drop _ _
    · exact still_returned (g.sound.arrive _ _)
  have hca : (s.arrive i).coming = s.coming := by simp only [State.coming, arrive, hb]
  have hwa : Watched (Machine.durable s.log) c (s.arrive i) := by
    unfold Watched
    rw [hca]
    exact hw.imp (failed_append · _) id
  refine ⟨fun h => ?_, ⟨hwa.still still, ?_⟩, ?_⟩
  · exact d.begun o g w a (still.phase h)
  · have shut : s.op = .writing op ∨ (∃ x, s.op = .reporting x) →
        Failed s.log ∨ s.stop = some .shutDown ∨ AnsweredSince (Machine.durable s.log) c s.coming :=
      fun h => hw.shut g.queued hd.failure fun h5 h6 => h.elim
        (fun h => sh.writing op h ⟨max, brought_asked h1⟩ h5 h6) fun ⟨x, h⟩ => sh.reporting x h h5
    obtain ⟨es, hl, -⟩ := still.log
    rw [still.coming.1, hca, still.stop]
    have up := fun h => (shut h).imp (fun h => hl ▸ failed_append (failed_append h [.input i]) es)
      (Or.imp id fun h => Or.inl (b := Abandoning op ((s.arrive i).take i)) h)
    have here : ((∃ max, s.op = .dispatch op max ∧ s.dropped = false) ∨
        ∃ p ∈ s.pending, p.op = op ∧ p.dropped = false ∧ isDispatch p.request = true) →
          Abandoning op ((s.arrive i).take i) := fun h => by
      rcases h4 with rfl | rfl
      · exact dropOp_abandons (s := s.arrive (.drop op)) (g.sound.arrive _ _)
          (o.ledger.answers.once op) h
      · exact returned_abandons (s := s.arrive .returned) (g.sound.arrive _ _) h
    rcases slots with h | h | h | h
    · exact .inr (.inr (.inr (here (.inl h))))
    · exact up (.inl h)
    · exact up (.inr (g.sound.telling (List.ne_nil_of_mem h)))
    · exact .inr (.inr (.inr (here (.inr h))))
  · obtain ⟨es, hl, he⟩ := still.log
    rw [hl]
    refine EachWrite.quiet (EachWrite.append (fun past items rest h hn => ?_) (by simp)) he
    have := congrArg List.length h
    simp at this
    omega

theorem _root_.Machine.Abandons.followed (d : Abandons s.log op i) (o : Outside s) (g : Good s)
    (w : Kinds s none) (a : Aside s) (sh : Shuts (Dispatches s.log) s none)
    (hw : Watched (Machine.durable s.log) c s) :
    Followed op (Machine.durable s.log) c (s.log.length + 1) (s.step i) := by
  have ht : i.ticket = none := by rcases d.drops with rfl | rfl <;> rfl
  have hc : i.Counted := by rcases d.drops with rfl | rfl <;> exact trivial
  have hs := fresh_of (s := s) ht
  rw [step_fresh ht]
  exact (d.taking o g w a sh hw).settle (o.take g hc hs) (g.take hc hs) (o.ordered.take g hc hs)

/-! ### Between two steps -/

theorem Dispatched.of {D' : Nat → Prop} (k : Dispatched D s) (hd : ∀ t, D' t → D t) :
    Dispatched D' s :=
  ⟨fun t cut h h1 => k.context t cut h (hd t h1), fun t cut h h1 => k.call t cut h (hd t h1),
    fun x hx he h1 => k.samples x hx he (hd _ h1), fun p hp h1 => k.pending p hp (hd _ h1)⟩

theorem Shuts.step (k : Shuts (Dispatches s.log) s none) (o : Outside s) (w : Chained s)
    (g : Good s) (c : i.Counted) : Shuts (Dispatches (s.step i).log) (s.step i) none := by
  have old : ∀ es d, s.op = .writing d → Dispatches (s.log ++ es) d → Dispatches s.log d :=
    fun es d h ⟨m, h1⟩ => by
      obtain ⟨r, hb⟩ := o.placed.op d (by simp [h, Op.ticket])
      exact ⟨m, (asked_begins hb es).symm.trans h1⟩
  rcases step_eq s i with ⟨-, h⟩ | ⟨hs, h⟩ <;> rw [h]
  · refine ⟨by simp, fun d h1 h2 => k.writing d h1
      (old [.input i, .effect (.refused .usedTicket)] d h1 ?_), k.reporting⟩
    simpa [say] using h2
  have wa := w.kinds.arrive (i := i) w.dated hs
  have ka : Shuts (Dispatches (s.arrive i).log) (s.arrive i) i.held := by
    refine ⟨fun x hx ⟨m, h1⟩ => ?_, fun d h1 h2 => k.writing d h1 (old _ d h1 h2), k.reporting⟩
    by_cases hi : ∃ op request, i = .begin op request
    · obtain ⟨op, request, rfl⟩ := hi
      cases hx
      cases (wa.held _ rfl _ rfl).symm.trans h1
      rfl
    · have ht : i.ticket = some x.op := by
        cases i <;> simp only [Input.held, Option.some.injEq, reduceCtorEq] at hx <;>
          (subst hx; rfl)
      obtain ⟨request, h2⟩ := asked_mem (h1 ▸ rfl : (asked (s.arrive i).log x.op).isSome)
      have := w.dated x.op request ((List.mem_append.mp h2).resolve_right fun h =>
        hi ⟨x.op, request, by simpa using List.mem_singleton.mp h |>.symm⟩)
      have := Stale.newer hs ht
      omega
  have key : ∀ {j : Input} {n m : Nat} {t t' : State} {h h' : Option Held}, Sound t → Queued t →
      t.history.opened.Nodup → (∃ es, t.log = (s.arrive i).log ++ es ∧ ∀ e ∈ es, e.isEffect) ∧
        Kinds t h ∧ Shuts (Dispatches (s.arrive i).log) t h → Act j n m t h t' h' →
      (∃ es, t'.log = (s.arrive i).log ++ es ∧ ∀ e ∈ es, e.isEffect) ∧
        Kinds t' h' ∧ Shuts (Dispatches (s.arrive i).log) t' h' := by
    intro j n m t t' h h' g q hn ⟨⟨es, hl, he⟩, p1, p2⟩ a
    obtain ⟨fs, hl', hf⟩ := a.returns
    refine ⟨⟨es ++ fs, by rw [hl', hl, List.append_assoc], fun e h =>
      (List.mem_append.mp h).elim (he e) (hf e)⟩, p1.act a, p2.act ?_ q g hn a⟩
    exact p1.dispatched.of fun t ⟨m, h⟩ => ⟨m, hl ▸ asked_append es h⟩
  have pa := (⟨⟨[], by simp, by simp⟩, wa, ka⟩ :
    (∃ es, (s.arrive i).log = (s.arrive i).log ++ es ∧ ∀ e ∈ es, e.isEffect) ∧
      Kinds (s.arrive i) i.held ∧ Shuts (Dispatches (s.arrive i).log) (s.arrive i) i.held)
  obtain ⟨⟨es, hl, he⟩, -, ks⟩ := (g.take c hs).settle_held (g.take_ind (P := fun t h =>
      (∃ es, t.log = (s.arrive i).log ++ es ∧ ∀ e ∈ es, e.isEffect) ∧
        Kinds t h ∧ Shuts (Dispatches (s.arrive i).log) t h) c hs (fun _ => pa) (by
      intro d v n m t h hi _ a _
      subst hi
      exact key (t := s.arrive (.written d)) (g.sound.arrive _ _) (g.queued.arrive _ _) g.distinct
        pa a)
    fun g _ p a => key g.sound g.queued g.distinct p a)
    fun g p a => key g.sound g.queued g.distinct p a
  have hd : ∀ t, Dispatches (((s.arrive i).take i).settle).log t →
      Dispatches (s.arrive i).log t := fun t ⟨m, h⟩ => ⟨m, by rwa [hl, asked_effects he] at h⟩
  exact ⟨by simp, fun d h1 h2 => ks.writing d h1 (hd d h2), ks.reporting⟩

/-- The agent goes on from the same journal once it has begun. -/
theorem Ordered.journal (o : Ordered s) (g : Good s) (c : i.Counted) {base : List Entry}
    (j : Journaled base s) : (s.phase ≠ .new → (s.step i).phase ≠ .new) ∧
      ∃ base', Journaled base' (s.step i) ∧ (base' = base ∨ s.phase = .new) := by
  refine (o.step_ind (P := fun t => (s.phase ≠ .new → t.phase ≠ .new) ∧
    ∃ base', Journaled base' t ∧ (base' = base ∨ s.phase = .new)) g c ?_ ?_ ?_).2
  · exact fun ticket hw => ⟨id, base, j.arrive i ticket hw, .inl rfl⟩
  · intro d v n m t h hi hw a ht
    subst hi
    exact ⟨a.begun, base, (j.answer hw d _).act a (g.sound.arrive _ _).new_writing ht, .inl rfl⟩
  · intro _ n m t t' h h' g _ _ ⟨p1, base', j', hb⟩ a
    refine ⟨fun h => a.begun (p1 h), ?_⟩
    obtain ⟨base'', j'', hb'⟩ := j'.act g.counted g.given a g.sound
    refine ⟨base'', j'', Classical.or_iff_not_imp_right.mpr fun hn => ?_⟩
    exact (hb'.resolve_right (p1 hn)).trans (hb.resolve_right hn)

/-- The calls of every dispatch that was dropped are answered or will be. -/
structure Clearing (s : State) : Prop where
  outside : Outside s
  chained : Chained s
  aside : Aside s
  shuts : Shuts (Dispatches s.log) s none
  drops : ∃ base, Journaled base s ∧ ∀ before j more op, s.log = before ++ .input j :: more →
    Abandons before op j → s.phase ≠ .new ∧
      ∀ call ∈ openCalls (origin base) (later base ++ Machine.durable before),
        Followed op (Machine.durable before) call (before.length + 1) s

theorem Clearing.new (keepParked : Bool) : Clearing (.new keepParked) := by
  refine ⟨.new _, .new _, by simp [Aside, State.new], ?_, [], .empty _, by simp [State.new]⟩
  constructor <;> simp [State.new]

/-- To prove `P` of each call that a dropped dispatch left open, prove that a step keeps it, and
that the step has it that drops the dispatch. -/
theorem Ordered.drops {P : List Event → Nat → Nat → State → Prop} (o : Ordered s) (g : Good s)
    (c : i.Counted) {base : List Entry} (j : Journaled base s)
    (d : ∀ before j more op, s.log = before ++ .input j :: more → Abandons before op j →
      s.phase ≠ .new ∧ ∀ call ∈ openCalls (origin base) (later base ++ Machine.durable before),
        P before op call s)
    (old : ∀ {before op call}, P before op call s → P before op call (s.step i))
    (new : ∀ {op}, Abandons s.log op i → s.phase ≠ .new ∧
      ∀ call ∈ openCalls (origin base) (later base ++ Machine.durable s.log),
        P s.log op call (s.step i)) :
    ∃ base', Journaled base' (s.step i) ∧ ∀ before j more op,
      (s.step i).log = before ++ .input j :: more → Abandons before op j →
        (s.step i).phase ≠ .new ∧
          ∀ call ∈ openCalls (origin base') (later base' ++ Machine.durable before),
            P before op call (s.step i) := by
  obtain ⟨hp, base', j', hb⟩ := o.journal g c j
  refine ⟨base', j', fun before i' more op e hd => ?_⟩
  obtain ⟨es, hl, he⟩ := g.logs c
  rcases split_append (hl ▸ e) with ⟨more', h1, -⟩ | ⟨mid, h1, h2⟩
  · obtain ⟨h3, h4⟩ := d before i' more' op h1 hd
    obtain rfl := hb.resolve_right h3
    exact ⟨hp h3, fun call hc => old (h4 call hc)⟩
  · cases mid with
    | cons x mid =>
      simp only [List.cons_append, List.cons.injEq] at h2
      exact absurd (he (.input i') (h2.2 ▸ by simp)) (by simp [Event.isEffect])
    | nil =>
      simp only [List.nil_append, List.cons.injEq, Event.input.injEq] at h2
      obtain ⟨rfl, -⟩ := h2
      obtain rfl : before = s.log := by simpa using h1
      obtain ⟨hn, h3⟩ := new hd
      obtain rfl := hb.resolve_right hn
      exact ⟨hp hn, h3⟩

theorem Clearing.step (k : Clearing s) (g : Good s) (c : i.Counted) : Clearing (s.step i) := by
  obtain ⟨o, w, a, sh, base, j, d⟩ := k
  exact ⟨o.step g c, w.step o.ledger.answers g c, a.step w g c, sh.step o w g c,
    o.ordered.drops g c j d (fun h => h.step o g c) fun hd => ⟨hd.begun o g w.kinds a,
      fun call hc => hd.followed o g w.kinds a sh (j.watched hc)⟩⟩

/-- Once nothing is outstanding, the call was answered. -/
theorem Followed.rests (f : Followed op before c k s) (r : Rests s) (o : Outside s)
    (hf : ¬ Failed s.log) (hs : recorded s.log ≠ some .shutDown) :
    AnsweredSince before c (Machine.durable s.log) := by
  have := ((f.owed.2.resolve_left hf).resolve_left (o.placing.stop ▸ hs)).resolve_right (by
    rintro (⟨_, h, -⟩ | ⟨_, h, -⟩)
    · simp [r.op] at h
    · simp [r.pending] at h)
  simpa [coming, o.ordered.disciplined.idle r.writing, r.queue] using this

end State
end Machine
