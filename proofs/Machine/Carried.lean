import Machine.Replied

/-!
# The calls that a reply opened, from step to step
-/

namespace Machine

open History

/-- What a list of writes says in all. -/
def said (l : List (List Item)) : List Entry := l.flatMap (·.map (·.entry))

/-- As long as no write failed, all that was given to the journal is durable or in flight. -/
theorem written_book {log : List Event} (o : EachWrite Orderly log) (hf : ¬ Failed log) :
    (book log).durable ++ (book log).flight.getD [] = said (written log) := by
  induction log using snoc_induction with
  | nil => rfl
  | snoc log e ih =>
    have k := ih (fun past items rest h => o past items (rest ++ [e]) (by simp [h]))
      fun h => hf (failed_append h _)
    rw [book_snoc]
    by_cases hw : (∃ items, e = .effect (.write items)) ∨ ∃ how, e = .input (.written how)
    · rcases hw with ⟨items, rfl⟩ | ⟨how, rfl⟩
      · have h1 : (book log).flight = none := (o log items [] rfl).alone
        simp only [h1, Option.getD_none, List.append_nil] at k
        simp [Book.after, written_write, said, k]
      · rw [written_input, ← k]
        cases hd : (book log).flight with
        | none => cases how <;> simp [Book.after, hd]
        | some es =>
          have h1 : Answered (log ++ [.input (.written how)]) es how := ⟨log, [], rfl, hd⟩
          cases how with
          | durable => simp [Book.after, hd]
          | failed => exact absurd ⟨es, _, h1, by simp⟩ hf
          | refused => exact absurd ⟨es, _, h1, by simp⟩ hf
    · have h1 : (book log).after e = book log := by
        unfold Book.after
        split
        · exact absurd (.inl ⟨_, rfl⟩) hw
        · exact absurd (.inr ⟨_, rfl⟩) hw
        · exact absurd (.inr ⟨_, rfl⟩) hw
        · rfl
      have h2 : written (log ++ [e]) = written log := by
        simp only [written, List.filterMap_append, List.append_right_eq_self]
        cases e with
        | input => rfl
        | effect e => cases e <;> first | rfl | exact absurd (.inl ⟨_, rfl⟩) hw
      rw [h1, h2, k]

/-- What is durable when a write is made is all that was given before. -/
theorem written_durable {past rest : List Event} {items : List Item}
    (o : EachWrite Orderly (past ++ .effect (.write items) :: rest)) (hf : ¬ Failed past) :
    durable past = said (written past) := by
  have h1 := (o past items rest rfl).alone
  have := written_book (fun p i r h => o p i (r ++ .effect (.write items) :: rest)
    (by simp [h])) hf
  simpa [h1, durable] using this

/-- The operation `op` was answered, and it is over what became of its reply: it was dropped by
then, or did not end well, or another operation was asked for. -/
def Past (op : Nat) (log : List Event) : Prop := op ∈ replies log ∧ ¬ JustEnded log op

namespace State

variable {i : Input} {n m op c : Nat} {s s' t u : State} {h h' : Option Held}

theorem Answers.single (k : Answers s h) (t : Nat) : (replies s.log).count t ≤ 1 := by
  have h1 := k.all t
  have h2 := List.nodup_iff_count.mp (admitted_distinct s.log).1 t
  rw [List.count_append] at h1
  omega

theorem _root_.Machine.Past.append {log es : List Event} (k : Past op log)
    (hs : (replies (log ++ es)).count op ≤ 1) : Past op (log ++ es) := by
  refine ⟨by simp [k.1], fun ⟨past, after, h1, h2, h3⟩ => k.2 ?_⟩
  rcases split_append h1 with ⟨more, h4, rfl⟩ | ⟨mid, -, h5⟩
  · refine ⟨past, more, h4, fun h => h2 (List.mem_append_left _ h), fun other request h5 h6 => ?_⟩
    exact h3 other request (by rw [brought_append, h5]; rfl) (admitted_append h6 es)
  · have h6 := List.count_pos_iff.mpr k.1
    have h7 : 0 < (replies es).count op := List.count_pos_iff.mpr (by
      rw [h5]; simp [replies])
    rw [replies_append, List.count_append] at hs
    omega

/-- Another operation that waits to begin was asked for after the reply. -/
theorem Within.past (w : Within i s h) (hr : op ∈ replies s.log)
    (hp : ∃ p ∈ s.pending, p.dropped = false) : Past op s.log := by
  refine ⟨hr, fun ⟨past, after, h1, _, h2⟩ => ?_⟩
  obtain ⟨p, h3, h4⟩ := hp
  have h5 : p.op ∈ s.owed h := by
    simp only [owed, pendingOwed, List.mem_append, List.mem_map, List.mem_filter]
    simp only [or_assoc]
    exact .inr (.inr (.inr (.inr (.inl ⟨p, ⟨h3, by simp [h4]⟩, rfl⟩))))
  obtain ⟨h6, h7⟩ := w.ledger.answers.owes h5
  rcases h2 p.op p.request (w.placed.pending p h3) h6 with h8 | h8
  · exact h7 (h8 ▸ hr)
  · exact h7 (by rw [h1, replies_append]; exact List.mem_append_left _ h8)

/-- What landed was answered. -/
def Spoken (s : State) : Prop := ∀ op, s.landed = some op → op ∈ replies s.log

theorem _root_.Machine.Act.landed_told (a : Act i n m s h s' h') (g : Sound s) (k : Spoken s) :
    Spoken s' := by
  obtain ⟨es, hl, -⟩ := a.returns
  intro op ho
  rcases a.landing g with h1 | ⟨h1, -⟩ | ⟨t, r, -, h1, -, h2⟩
  · simp [h1] at ho
  · rw [hl, replies_append]
    exact List.mem_append_left _ (k op (h1 ▸ ho))
  · obtain rfl := Option.some.inj (h1.symm.trans ho)
    rw [h2]; simp [replies]

/-! ### Before it is dropped -/

/-- What is kept for the reply of each operation. -/
structure Keeping (s : State) : Prop where
  told : Spoken s
  upheld : ∀ op, Upheld (Past op s.log) op s

theorem Keeping.act (k : Keeping s) (w : Within i s h) (w' : Within i s' h')
    (a : Act i n m s h s' h') : Keeping s' := by
  obtain ⟨es, hl, -⟩ := a.returns
  have ht := a.landed_told w.sound k.told
  refine ⟨ht, fun op => (k.upheld op).act w w' a (fun hp => ?_) fun h1 _ h2 h3 => ?_⟩
  · have := w'.ledger.answers.single op
    rw [hl] at this ⊢
    exact hp.append this
  · rw [h3]; exact w.past (k.told op h1) h2

/-- What leaves the writes alone, and the place of the reply too. -/
theorem Upheld.still {Q Q' : Prop} (k : Upheld Q op s) (h : Still s u) (hq : Q → Q')
    (hs : Stage op s → Stage op u) : Upheld Q' op u := by
  obtain ⟨es, hl, he⟩ := h.log
  have hw : u.writes = s.writes := by simp only [State.writes, hl, written_quiet he, h.queue]
  refine k.imp (fun h => hl ▸ failed_append h es) (.imp hq fun k before items after c h1 h2 => ?_)
  rw [hw] at h1
  rw [h.coming.2, h.queue]
  exact (k before items after c h1 h2).imp id (.imp hs id)

theorem Upheld.input {Q Q' : Prop} (k : Upheld Q op s) (hq : Q → Q') (i : Input) (ticket : Nat) :
    Upheld Q' op { s with log := s.log ++ [.input i], ticket := ticket } := by
  refine k.imp (failed_append · _) (.imp hq fun k before items after c h1 h2 => ?_)
  exact k before items after c (by simpa [State.writes, written_input] using h1) h2

theorem met_stage (a : Met i s u) (k : Stage op s) : Stage op u := by
  cases a with
  | told => exact k
  | noted => exact k
  | accepted =>
    rcases k with ⟨h1, h2⟩ | h1 | ⟨d, max, h1, h2, h3⟩ | ⟨h1, h2⟩
    · exact .inl
        (by simpa [abort, abortSamples, abortOp, abortCalls_eq, sayAll, thens, h1] using h2)
    · exact .inr (.inl (by simp [abort, abortSamples, abortOp, abortCalls_eq, sayAll, h1]))
    · exact .inr (.inr (.inl ⟨d, max,
        by simp [abort, abortSamples, abortOp, abortCalls_eq, sayAll, h1, h2, h3]⟩))
    · exact .inr (.inr (.inr
        (by simp [abort, abortSamples, abortOp, abortCalls_eq, sayAll, h1, h2])))

theorem met_landed (a : Met i s u) : u.landed = s.landed := by
  cases a <;> simp [abort, abortSamples, abortOp, abortCalls_eq, sayAll, tell, say]

theorem Keeping.arrive (k : Keeping s) (a : Answers s none) (i : Input) (ticket : Nat) :
    Keeping { s with log := s.log ++ [.input i], ticket := ticket } := by
  refine ⟨fun op h => ?_, fun op => (k.upheld op).input (fun h => h.append ?_) i ticket⟩
  · simp only [replies_append]; exact List.mem_append_left _ (k.told op h)
  · simpa [replies] using a.single op

theorem Keeping.step (k : Keeping s) (o : Outside s) (g : Good s) (c : i.Counted) :
    Keeping (s.step i) := by
  have a := o.ledger.answers
  rcases step_eq s i with ⟨-, h⟩ | ⟨hs, h⟩
  · have ka := k.arrive a i s.ticket
    have h1 := (o.step g c).ledger.answers
    rw [h] at h1 ⊢
    refine ⟨fun op h => ?_, fun op => (ka.upheld op).still
      (.of rfl rfl rfl rfl id rfl (by simp [Event.quiet])) (fun h => h.append (h1.single op)) id⟩
    simp only [say, replies_append]
    exact List.mem_append_left _ (List.mem_append_left _ (k.told op h))
  rw [h]
  have ka : Keeping (s.arrive i) := k.arrive a i _
  refine ((o.take g c hs).settle_ind (P := fun t _ => Keeping t) (g.take c hs)
    (o.ordered.take g c hs) ?_ fun w w' p a => p.act w w' a).2
  cases hi : i.isInterrupt with
  | false =>
    exact (o.take_ind (P := fun t _ => Keeping t) g c hs hi ka fun w w' _ p a => p.act w w' a).2
  | true =>
    have m := take_met (s.arrive i) hi
    have h1 := (o.take g c hs).ledger.answers
    generalize (s.arrive i).take i = u at m h1
    obtain ⟨es, hl, -⟩ := (still_met m).log
    refine ⟨fun op h => ?_, fun op => (ka.upheld op).still (still_met m) (fun h => ?_)
      (met_stage m)⟩
    · rw [hl, replies_append]
      exact List.mem_append_left _ (ka.told op (met_landed m ▸ h))
    · rw [hl]; exact h.append (hl ▸ h1.single op)

/-! ### The step that drops it -/

/-- Where an operation of the policy is that has no answer. -/
theorem begin_slots {request : Request} (p : Placed (brought s.log) i s none)
    (hb : brought s.log op = some (.begin op request)) (ho : op ∈ s.owed none) :
    s.op.ticket = some op ∧ s.dropped = false ∨ (∃ x ∈ s.samples, x.op = op) ∨ op ∈ s.telling ∨
      ∃ p ∈ s.pending, p.op = op ∧ p.dropped = false := by
  have no : ¬ Beside (brought s.log) op := by
    rintro ⟨j, h1, h2, -⟩
    exact h2 _ (Option.some.inj (h1.symm.trans hb))
  unfold State.owed at ho
  simp only [List.mem_append] at ho
  rcases ho with ((((((((ho | ho) | ho) | ho) | ho) | ho) | ho) | ho) | ho) | ho
  · simp at ho
  · simp at ho; obtain ⟨x, hx, rfl⟩ := ho; exact absurd (p.resume x hx) no
  · obtain ⟨u, hu, ht⟩ := List.mem_flatMap.mp ho
    exact absurd (p.thens u hu op ht) no
  · unfold opOwed at ho
    split at ho <;> simp at ho
    exact .inl ⟨ho, by simpa using ‹¬ s.dropped = true›⟩
  · simp only [pendingOwed, List.mem_map, List.mem_filter, Bool.not_eq_eq_eq_not,
      Bool.not_true] at ho
    obtain ⟨q, ⟨h1, h2⟩, h3⟩ := ho
    exact .inr (.inr (.inr ⟨q, h1, h3, h2⟩))
  · exact .inr (.inl (by simpa using ho))
  · simp at ho
    obtain ⟨x, hx, rfl⟩ := ho
    exact absurd ((p.waits x hx).1.symm.trans hb) (by simp)
  · simp at ho; obtain ⟨x, hx, rfl⟩ := ho; exact absurd (p.interrupt x hx) no
  · simp at ho; obtain ⟨x, hx, rfl⟩ := ho; exact absurd (p.marks x hx) no
  · exact .inr (.inr (.inl ho))

/-- What the driver drops is answered at once. -/
theorem dropOp_answers {request : Request} (p : Placed (brought s.log) i s none)
    (hb : brought s.log op = some (.begin op request)) (ho : op ∈ s.owed none) :
    op ∈ replies (s.dropOp op).log := by
  have wake : ∀ u : State, u.wakeIfNoneWaits.log = u.log := fun u => by
    unfold wakeIfNoneWaits; split <;> rfl
  have told : ∀ (u : State) (r : Reply), op ∈ replies (u.tell op r).log := fun u r => by
    simp [tell, say, replies]
  have hr : op ∉ s.roused := fun h => by
    obtain ⟨how, h⟩ := p.roused op h
    simp [h] at hb
  have slots := begin_slots p hb ho
  by_cases hx : s.samples.any (·.op = op) = true
  · simp only [dropOp, dropWaiting, removeSample, found_isSome, hx, Option.isSome_none,
      Bool.false_or, ite_true, wake]
    exact told _ _
  by_cases ht : op ∈ s.telling
  · simp only [dropOp, dropWaiting, removeSample, found_isSome, hx, ht, Option.isSome_none,
      Bool.false_or, ite_true, wake, Bool.false_eq_true, ite_false]
    exact told _ _
  have h1 : ∀ x ∈ s.samples, x.op ≠ op := by simpa using hx
  simp only [dropOp, dropWaiting_eq h1 ht]
  split
  · rw [wake]; exact told _ _
  rename_i hf
  rcases slots with ⟨h2, h3⟩ | ⟨x, h2, h3⟩ | h | ⟨q, h2, h3, h4⟩
  · cases h4 : s.op <;> simp only [h4, Op.ticket, Option.some.injEq, reduceCtorEq] at h2 <;>
      subst h2 <;> simp [h3, endOp, abortCalls_eq, tell, say, replies, h4]
  · exact absurd h3 (h1 x h2)
  · exact absurd h ht
  · refine absurd ?_ hf
    rw [Bool.or_eq_true]
    exact .inr (List.any_eq_true.mpr ⟨q, h2, by simp [h3, h4]⟩)

/-- So is what the policy leaves. -/
theorem returned_answers {request : Request} (g : Sound s) (p : Placed (brought s.log) i s none)
    (hb : brought s.log op = some (.begin op request)) (ho : op ∈ s.owed none) :
    op ∈ replies s.returned.log := by
  have slots := begin_slots p hb ho
  have hp : s.phase = .running := by
    have := g.phase
    cases h : s.phase <;> rw [h] at this <;> simp only [InPhase] at this
    case finishing =>
      exfalso
      obtain ⟨-, -, h1, h2, h3, -, -, -, h4⟩ := this
      rcases slots with ⟨h5, h6⟩ | ⟨x, h5, h6⟩ | h | ⟨q, h5, h6, h7⟩
      · rcases h4 with h4 | ⟨_, h4⟩ | h4
        · simp [h4, Op.ticket] at h5
        · simp [h4, Op.ticket] at h5
        · simp [h6] at h4
      · simp [h2] at h5
      · simp [h3] at h
      · simp [h1 q h5] at h7
    all_goals
      exfalso
      have := this.1
      rcases slots with ⟨h5, h6⟩ | ⟨x, h5, h6⟩ | h | ⟨q, h5, h6, h7⟩
      · simp [this.op, Op.ticket] at h5
      · simp [this.samples] at h5
      · simp [this.telling] at h
      · simp [this.pending] at h5
  have hl : op ∈ replies s.leave.log := by
    simp only [leave, replies_append, List.mem_append]
    simp only [replies, List.mem_filterMap, List.mem_map, List.mem_filter]
    rcases slots with ⟨h5, h6⟩ | ⟨x, h5, h6⟩ | h | ⟨q, h5, h6, h7⟩
    · exact .inr (.inr ⟨_, by simp [h5, h6]; rfl, rfl⟩)
    · exact .inr (.inl (.inl (.inr ⟨_, ⟨x, h5, rfl⟩, by simp [h6]⟩)))
    · exact .inr (.inl (.inr ⟨_, ⟨op, h, rfl⟩, rfl⟩))
    · exact .inr (.inl (.inl (.inl (.inr ⟨_, ⟨q, ⟨h5, by simp [h7]⟩, rfl⟩, by simp [h6]⟩))))
  rw [returned_eq g hp]
  repeat' split
  all_goals
    simp only [abortCalls_eq, forgetInterrupts, forgetInterrupt, sayAll, say, replies_append,
      List.mem_append]
    simp [hl]

theorem returned_landed (g : Sound s) : s.returned.landed = none := by
  by_cases hp : s.phase = .running
  · rw [returned_eq g hp]
    repeat' split
    all_goals simp [abortCalls_eq, forgetInterrupts, forgetInterrupt, sayAll, say, leave]
  · unfold returned
    rw [ite_eq_left hp]
    have := g.phase
    cases h : s.phase <;> rw [h] at this <;> simp only [InPhase] at this
    case running => exact absurd h hp
    case finishing => exact this.2.2.2.2.2.2.1
    all_goals exact this.1.landed

/-! ### After it was dropped -/

/-- What a write is to say that is made once `n` events happened and finishes the agent: an answer
to each call that an earlier reply of `op` asks for, unless one was given since. -/
def Redeems (op n : Nat) (past : List Event) (items : List Item) : Prop :=
  n ≤ past.length → (∃ cause, .finished cause ∈ items.map (·.entry)) → ¬ Failed past →
    ∀ before its after c, written past = before ++ its :: after → Replies op c its →
      ∃ e ∈ said (after ++ [items]), e.answers c

/-- The call to the model `op` was dropped, or the policy returned from it. -/
structure Dismissed (op n : Nat) (s : State) : Prop where
  replied : op ∈ replies s.log
  landed : s.landed ≠ some op
  upheld : Upheld False op s
  closing : EachWrite (Redeems op n) s.log

/-- An action that writes the finish writes all that waits. -/
theorem _root_.Machine.Act.redeems {k : Nat} (a : Act i n m s h s' h') (g : Sound s) (q : Queued s)
    (u : Upheld False op s) (w : EachWrite (Redeems op k) s.log) :
    EachWrite (Redeems op k) s'.log := by
  by_cases hw : s'.writing = s.writing
  · obtain ⟨⟨es, hl, hq⟩, -⟩ := a.quiet hw
    exact hl ▸ w.quiet hq
  rcases a.moves hw g.new_writing with ⟨v, rest, after, h1, h2, -, -, -, -, -, h7, -⟩ |
    ⟨-, -, -, ⟨es, hl, hq⟩, -⟩
  · rw [h7]
    refine w.write fun _ ⟨cause, hc⟩ h8 before its after c hs hr => ?_
    have hn := (q.shaped v (by simp [h2])).finished (c := cause) hc
    obtain ⟨hp, ht⟩ := g.finishing (by simp [thens, h2, hn])
    have hr' : rest = [] := by
      simpa using ht v.next (rest.map (·.next)) (by simp [thens, h1, h2]) hn
    refine (((u.resolve_left h8).resolve_left id) before its (after ++ [v.items]) c
      (by simp [State.writes, hs, h2, hr']) hr).resolve_right fun h => ?_
    rcases h.1.phase g with h | h <;> simp [hp] at h
  · exact hl ▸ w.quiet hq

theorem Dismissed.act {k : Nat} (d : Dismissed op k s) (w : Within i s h) (w' : Within i s' h')
    (a : Act i n m s h s' h') : Dismissed op k s' := by
  obtain ⟨es, hl, -⟩ := a.returns
  refine ⟨?_, ?_, ?_, a.redeems w.sound w.queued d.upheld d.closing⟩
  · rw [hl, replies_append]; exact List.mem_append_left _ d.replied
  · intro ho
    rcases a.landing w.sound with h1 | ⟨h1, -⟩ | ⟨t, r, -, h1, -, h2⟩
    · simp [h1] at ho
    · exact d.landed (h1 ▸ ho)
    · obtain rfl := Option.some.inj (h1.symm.trans ho)
      have h3 := w'.ledger.answers.single t
      have h4 := List.count_pos_iff.mpr d.replied
      have h5 : replies [.effect (.reply t r)] = [t] := rfl
      rw [h2, replies_append, List.count_append, h5, List.count_singleton_self] at h3
      omega
  · exact d.upheld.act w w' a id fun h => absurd h d.landed

theorem Dismissed.settle {k : Nat} (d : Dismissed op k s) (w : Within .deliver s none) (g : Good s)
    (o : Ordered s) : Dismissed op k s.settle :=
  (w.settle_ind (P := fun t _ => Dismissed op k t) g o d fun w w' p a => p.act w w' a).2

theorem Dismissed.still {k : Nat} (d : Dismissed op k s) (h : Still s u)
    (hl : u.landed = s.landed) (hs : Stage op s → Stage op u) : Dismissed op k u := by
  obtain ⟨es, h1, he⟩ := h.log
  refine ⟨?_, hl ▸ d.landed, d.upheld.still h id hs, h1 ▸ d.closing.quiet he⟩
  rw [h1, replies_append]; exact List.mem_append_left _ d.replied

theorem Dismissed.input {k : Nat} (d : Dismissed op k s) (i : Input) (ticket : Nat) :
    Dismissed op k { s with log := s.log ++ [.input i], ticket := ticket } :=
  ⟨by simp only [replies_append]; exact List.mem_append_left _ d.replied, d.landed,
    d.upheld.input id i ticket, d.closing.append (by simp)⟩

theorem Dismissed.take {k : Nat} (d : Dismissed op k s) (o : Outside s) (g : Good s)
    (c : i.Counted) (hs : ¬ s.Stale i) : Dismissed op k ((s.arrive i).take i) := by
  cases hi : i.isInterrupt with
  | true =>
    have m := take_met (s.arrive i) hi
    exact Dismissed.still (d.input i _) (still_met m) (met_landed m) (met_stage m)
  | false =>
    exact (o.take_ind (P := fun t _ => Dismissed op k t) g c hs hi (d.input i _)
      fun w w' _ p a => p.act w w' a).2

theorem Dismissed.step {k : Nat} (d : Dismissed op k s) (o : Outside s) (g : Good s)
    (c : i.Counted) : Dismissed op k (s.step i) := by
  rcases step_eq s i with ⟨-, h⟩ | ⟨hs, h⟩ <;> rw [h]
  · exact (d.input i s.ticket).still (.of rfl rfl rfl rfl id rfl (by simp [Event.quiet])) rfl id
  exact (d.take o g c hs).settle (o.take g c hs) (g.take c hs) (o.ordered.take g c hs)

theorem _root_.Machine.AbandonsCall.taking (d : AbandonsCall s.log op i) (k : Keeping s)
    (o : Outside s) (g : Good s) (st : Settled s) :
    Dismissed op (s.log.length + 1) ((s.arrive i).take i) := by
  obtain ⟨h1, h2, h3, h4⟩ := d
  obtain ⟨request, hb⟩ : ∃ request, brought s.log op = some (.begin op request) :=
    h1.elim (⟨_, ·⟩) (⟨_, ·⟩)
  have ht : i.ticket = none := by rcases h4 with rfl | rfl <;> rfl
  have hc : i.Counted := by rcases h4 with rfl | rfl <;> exact trivial
  have hn : i.isInterrupt = false := by rcases h4 with rfl | rfl <;> rfl
  have hg : i.goesOn = false := by rcases h4 with rfl | rfl <;> rfl
  have hs := fresh_of (s := s) ht
  have hb' : brought (s.arrive i).log = brought s.log := funext fun t => by
    simp only [State.arrive, brought_append]
    cases brought s.log t <;> simp [brought, ht]
  have ga : Sound (s.arrive i) := g.sound.arrive _ _
  have pa : Placed (brought (s.arrive i).log) i (s.arrive i) none := by
    have := o.placed.arrive o.ledger.posted hs
    rw [show i.held = none by rcases h4 with rfl | rfl <;> rfl] at this
    exact this
  have still : Still (s.arrive i) ((s.arrive i).take i) := by
    rcases h4 with rfl | rfl
    · exact still_drop _ _
    · exact still_returned ga
  obtain ⟨es, hl, he⟩ := still.log
  refine ⟨?_, ?_, ?_, ?_⟩
  · by_cases hr : op ∈ replies s.log
    · rw [hl, replies_append, State.arrive, replies_append]
      exact List.mem_append_left _ (List.mem_append_left _ hr)
    · have ho : op ∈ (s.arrive i).owed none := o.ledger.answers.waiting h2 hr
      rcases h4 with rfl | rfl
      · exact dropOp_answers pa (hb' ▸ hb) ho
      · exact returned_answers ga pa (hb' ▸ hb) ho
  · rcases h4 with rfl | rfl
    · exact dropOp_landed ga pa (fun h => st.landed g.sound h) op
    · rw [show (s.arrive .returned).take .returned = (s.arrive .returned).returned from rfl,
        returned_landed ga]
      simp
  · have hu : Upheld False op s := (k.upheld op).imp id (.imp (fun h => h3.elim (· h.1) h.2) id)
    exact (o.take_ind (P := fun t _ => Upheld False op t) g hc hs hn (hu.input id i _)
      fun w w' _ p a => p.act w w' a id fun _ h => by simp [hg] at h).2
  · rw [hl]
    refine EachWrite.quiet (EachWrite.append (fun past items rest h hn => ?_) (by simp)) he
    have := congrArg List.length h
    simp at this
    omega

theorem _root_.Machine.AbandonsCall.dismissed (d : AbandonsCall s.log op i) (k : Keeping s)
    (o : Outside s) (g : Good s) (st : Settled s) :
    Dismissed op (s.log.length + 1) (s.step i) := by
  have ht : i.ticket = none := by rcases d.drops with rfl | rfl <;> rfl
  have hc : i.Counted := by rcases d.drops with rfl | rfl <;> exact trivial
  have hs := fresh_of (s := s) ht
  rw [step_fresh ht]
  exact (d.taking k o g st).settle (o.take g hc hs) (g.take hc hs) (o.ordered.take g hc hs)

/-! ### Between two steps -/

/-- What is kept for the replies of the calls to the model, those that were dropped included. -/
structure Redeeming (s : State) : Prop where
  outside : Outside s
  settled : Settled s
  keeping : Keeping s
  drops : ∀ before j more op, s.log = before ++ .input j :: more → AbandonsCall before op j →
    Dismissed op (before.length + 1) s

theorem Redeeming.new (keepParked : Bool) : Redeeming (.new keepParked) := by
  refine ⟨.new _, .new _, ⟨by simp [Spoken, State.new], fun op => .inr (.inr ?_)⟩,
    by simp [State.new]⟩
  simp [State.new, State.writes, written]

theorem Redeeming.step (k : Redeeming s) (g : Good s) (c : i.Counted) : Redeeming (s.step i) := by
  obtain ⟨o, st, kp, d⟩ := k
  refine ⟨o.step g c, st.step o.ordered g c, kp.step o g c, ?_⟩
  intro before i' more op e hd
  obtain ⟨es, hl, he⟩ := g.logs c
  rcases split_append (hl ▸ e) with ⟨more', h1, -⟩ | ⟨mid, h1, h2⟩
  · exact (d before i' more' op h1 hd).step o g c
  · cases mid with
    | cons x mid =>
      simp only [List.cons_append, List.cons.injEq] at h2
      exact absurd (he (.input i') (h2.2 ▸ by simp)) (by simp [Event.isEffect])
    | nil =>
      simp only [List.nil_append, List.cons.injEq, Event.input.injEq] at h2
      obtain ⟨rfl, -⟩ := h2
      obtain rfl : before = s.log := by simpa using h1
      exact hd.dismissed kp o g st

/-- A write that finishes the agent answers what the reply left open. -/
theorem Dismissed.finishes {k : Nat} (d : Dismissed op k s) (o : EachWrite Orderly s.log)
    {past mid rest : List Event} {items last : List Item}
    (e : s.log = past ++ .effect (.write items) :: mid ++ .effect (.write last) :: rest)
    (hr : Replies op c items) (hk : k ≤ (past ++ .effect (.write items) :: mid).length)
    (hc : ∃ cause, .finished cause ∈ last.map (·.entry))
    (hf : ¬ Failed (past ++ .effect (.write items) :: mid)) :
    AnsweredSince (Machine.durable past ++ items.map (·.entry)) c
      (Machine.durable (past ++ .effect (.write items) :: mid) ++ last.map (·.entry)) := by
  obtain ⟨e', h1, h2⟩ := d.closing _ last rest e hk hc hf _ items _ c (written_split past mid items)
    hr
  refine ⟨said (written mid ++ [last]), ?_, e', h1, h2⟩
  rw [written_durable (e ▸ o) hf, written_split,
    written_durable (rest := mid ++ .effect (.write last) :: rest) (by simpa [e] using o)
      fun h => hf (failed_append h _)]
  simp [said]

/-- Once nothing is outstanding, what the reply left open was answered. -/
theorem Dismissed.rests {k : Nat} (d : Dismissed op k s) (r : Rests s) (o : Disciplined s)
    (hf : ¬ Failed s.log) {past rest : List Event} {items : List Item}
    (e : s.log = past ++ .effect (.write items) :: rest) (hr : Replies op c items) :
    AnsweredSince (Machine.durable past ++ items.map (·.entry)) c (Machine.durable s.log) := by
  have h1 := ((d.upheld.resolve_left hf).resolve_left id) (written past) items (written rest) c
    (by simp [State.writes, r.queue, e, written_split]) hr
  obtain ⟨e', h1, h2⟩ := h1.resolve_right fun h => by
    rcases h.1 with ⟨h, -⟩ | h | ⟨_, _, h, -⟩ | ⟨h, -⟩
    · simp [r.op] at h
    · exact d.landed h
    · simp [r.op] at h
    · rcases r.phase with h' | h' | h' <;> simp [h] at h'
  refine ⟨said (written rest), ?_, e', h1, h2⟩
  have h3 := written_book o.writes hf
  rw [o.idle r.writing] at h3
  rw [Machine.durable, ← List.append_nil (book s.log).durable]
  refine h3.trans ?_
  rw [written_durable (e ▸ o.writes) fun h => hf (e ▸ failed_append h _), e, written_split]
  simp [said]

end State
end Machine
