import Machine.Landed

/-!
# What a wait for input on a closed inbox is told while an interrupt is pending
-/

namespace Machine

open History

namespace State

variable {i j : Input} {n m op a : Nat} {s s' t u : State} {h h' : Option Held}
  {b : Nat → Option Input}

/-- The policy does not wait for input with an interrupt that nothing is left to report, unless the
inbox is closed. -/
def Paused (s : State) : Prop := s.waitsForInput = true → s.isEngaged = false →
  s.interrupt = none ∨ s.inboxClosed = true

theorem advance_paused : s.advance.Paused := by
  unfold advance
  generalize s.finishResume.dispatch.forgetUntold.reportToWaits.beginPending = t
  simp only
  have key :
      (if ¬ t.isEngaged ∧ t.waitsForInput ∧ ¬ t.keepsInterrupt then t.rest else t).Paused := by
    split
    · exact fun _ _ => .inl rfl
    · rename_i h
      intro h1 h2
      simp only [h1, h2, Bool.false_eq_true, not_false_eq_true, true_and, Classical.not_not,
        keepsInterrupt, Bool.and_eq_true] at h
      exact .inr h.1
  generalize (if ¬ t.isEngaged ∧ t.waitsForInput ∧ ¬ t.keepsInterrupt then t.rest else t) = u at *
  split
  · exact fun h1 h2 => key h1 h2
  · exact key

theorem settle_paused (g : Good s) (d : Drained s) : s.settle.Paused := by
  have a := walk_advance (i := .deliver) rfl g
  have ga := g.toFair.acts a
  have da := d.acts g.toFair a rfl
  have ht : ∃ v, s.advance.writeNext = (true, v) ∧ v.Paused := by
    have h := advance_paused (s := s)
    generalize s.advance = t at *
    unfold writeNext
    split
    · exact ⟨t, rfl, h⟩
    rename_i hw
    simp only [Bool.not_eq_true, Option.isSome_eq_false_iff, Option.isNone_iff_eq_none] at hw
    split
    · exact ⟨t, rfl, h⟩
    · split
      · exact ⟨_, rfl, h⟩
      · exact (da.legal ga.queued hw ‹_› ‹_›).elim
  obtain ⟨v, hv, k⟩ := ht
  unfold settle
  rw [hv]
  exact k

theorem Paused.step (k : Paused s) (o : Ordered s) (g : Good s) (c : i.Counted) :
    Paused (s.step i) := by
  rcases step_eq s i with ⟨-, h⟩ | ⟨hs, h⟩ <;> rw [h]
  · exact k
  · exact settle_paused (g.take c hs) (o.drained.take g c hs)

/-- What answers a wait that it may go on, or that the inbox is closed. -/
theorem _root_.Machine.Act.closes (a : Act i n m s h s' h') (g : Sound s) {op : Nat} {r : Reply}
    (hr : .effect (.reply op r) ∈ s'.log) (h1 : r = .ok .ready ∨ r = .error .closed) :
    .effect (.reply op r) ∈ s.log ∨ s.op = .writing op ∨ (∃ t ∈ s.thens, op ∈ t.owed) ∨
      i = .returned ∨
      i = .closeInbox ∨ i = .deliver ∧ s.inboxClosed = false ∨
        (∃ x, h = some x ∧ x.op = op) ∧ i.ticket = some op ∧ ¬ s.Missed i op ∧
          s'.log = s.log ++ [.effect (.reply op r)] := by
  have h2 := g.done
  have h3 : ∀ w, s.writing = some w → w.next ∈ s.thens := fun w hw => by simp [thens, hw]
  generalize s.thens = l at *
  acts a
  case tell hm => have := hm.closed; clear g; grind [Reply.plain]
  all_goals (clear g; try grind [Input.ticket, Error.isClosed, Then.owed])

/-- The report of the interrupt `a` is queued, or a write failed since. -/
def Queues (a : Nat) (s : State) : Prop :=
  .reported a ∈ s.thens ∨ .effect (.reply a (.ok .reported)) ∈ s.log ∨ Failed s.log

theorem Queues.act {a : Nat} (k : Queues a s) (hd : s'.failed = true → Failed s'.log)
    (x : Act i n m s h s' h') : Queues a s' := by
  obtain ⟨es, hl, -⟩ := x.returns
  rcases k with k | k | k
  · have : .reported a ∈ s'.thens ∨ .effect (.reply a (.ok .reported)) ∈ s'.log ∨
        s'.failed = true := by
      clear hd hl
      acts x <;> try grind
    exact this.imp id (Or.imp id hd)
  · exact .inr (.inl (hl ▸ List.mem_append_left _ k))
  · exact .inr (.inr (hl ▸ failed_append k es))

/-- Why the wait `w` may go on with the interrupt `a` pending. -/
def Explained (log : List Event) (w a : Nat) : Prop :=
  InProgress log ∨ Between log ∨ OtherTold log w a

theorem Within.asked (k : Within i s h) {t : Nat} (ht : t ∈ s.owed h)
    (hb : _root_.Machine.Begins (brought s.log) t) : InProgress s.log := by
  obtain ⟨h1, h2⟩ := k.ledger.answers.owes ht
  exact ⟨t, _, hb.choose_spec, h1, h2⟩

/-- What an interrupt that is pending waits for. -/
theorem Within.explains (k : Within i s h) (l : Lands (fun _ => False) (fun _ => False) s)
    (j : ∃ base, Journaled base s) (he : s.isEngaged = true) {w a : Nat}
    (hw : ∀ t ∈ s.telling, t ≠ w) :
    (InProgress s.log ∨ Between s.log) ∨ s.inboxClosed = true ∧ OtherTold s.log w a ∨
      Queues a s := by
  have own : ∀ t, t ∈ opOwed s.dropped s.op ∨ t ∈ pendingOwed s.pending ∨
      t ∈ s.samples.map Sample.op ∨ t ∈ s.telling → t ∈ s.owed h := by
    intro t ht
    simp only [owed, List.mem_append]
    grind
  have wait : ∀ t, t ∈ s.owed h → _root_.Machine.Begins (brought s.log) t →
      (InProgress s.log ∨ Between s.log) ∨ s.inboxClosed = true ∧ OtherTold s.log w a ∨
        Queues a s := fun t h1 h2 => .inl (.inl (k.asked h1 h2))
  simp only [isEngaged, Bool.or_eq_true, decide_eq_true_eq] at he
  rcases he with (he | he) | he
  · cases ho : s.op with
    | none =>
      simp only [ho, Bool.and_eq_true] at he
      obtain ⟨t, ht⟩ := Option.isSome_iff_exists.mp he.2
      obtain ⟨base, j⟩ := j
      obtain ⟨h1, before, after, h2, h3, h4⟩ := l t ht
      refine .inl (.inr ⟨t, before, after, base, (k.placed.landed t ht).2 he.1, h2, j.continues, ?_,
        h3, fun other r h5 h6 => (h4 other r h5 h6).resolve_right id⟩)
      rw [← j.history.opened]
      exact h1
    | reporting x =>
      simp only [ho, decide_eq_true_eq] at he
      obtain ⟨t, ht⟩ := List.exists_mem_of_ne_nil _ he
      rcases k.placed.telling t ht with h1 | ⟨h1, h2⟩
      · exact wait t (own t (.inr (.inr (.inr ht)))) h1
      · obtain ⟨h3, h4⟩ := k.ledger.answers.owes (own t (.inr (.inr (.inr ht))))
        have hx : .reported x ∈ s.thens := by
          have := k.sound.ends
          simp only [ho, ending, ite_true] at this
          obtain ⟨u, hu, h5⟩ := List.countP_pos_iff.mp (by rw [this]; exact Nat.one_pos)
          cases u <;> simp [Then.isEnd] at h5
          · have := k.sound.done _ _ _ hu; simp [ho] at this
          · have := k.sound.reported _ hu; simp only [ho, Op.reporting.injEq] at this
            exact this ▸ hu
        by_cases hxa : x = a
        · exact .inr (.inr (.inl (hxa ▸ hx)))
        · obtain ⟨h5, h6⟩ := k.known x (.inr (.inr hx))
          obtain ⟨-, h7⟩ := k.ledger.answers.owes (t := x) (by
            simp only [owed, List.mem_append]
            exact .inl (.inl (.inl (.inl (.inl (.inl (.inl (.inr
              (List.mem_flatMap.mpr ⟨_, hx, by simp⟩)))))))))
          exact .inr (.inl ⟨h2, t, x, hw t ht, h1, h3, h4, hxa, h5, h7, h6⟩)
    | _ =>
      simp only [ho, Bool.not_eq_eq_eq_not, Bool.not_true] at he
      exact wait _ (own _ (.inl (by simp [he, ho]; rfl))) (k.placed.op _ (by rw [ho]; rfl))
  · obtain ⟨x, hx⟩ := List.exists_mem_of_ne_nil _ he
    exact wait x.op (own _ (.inr (.inr (.inl (List.mem_map_of_mem hx)))))
      (k.placed.samples x hx).1
  · obtain ⟨p, hp, hd⟩ := List.any_eq_true.mp he
    refine wait p.op (own _ (.inr (.inl ?_))) ⟨_, k.placed.pending p hp⟩
    exact List.mem_map_of_mem (List.mem_filter.mpr ⟨hp, hd⟩)

/-- What the wait `w` was answered with an interrupt `a` pending, and why. -/
def Heeding (s : State) : Prop := ∀ past w r rest a,
  s.log = past ++ .effect (.reply w r) :: rest → r = .ok .ready ∨ r = .error .closed →
    brought past w = some (.receive w .ready) → .input .closeInbox ∈ past →
      .input .returned ∉ past → (∃ op, .effect (.reply op (.ok .completed)) ∈ past) →
        Accepted past a → Explained past w a ∨ Queues a s

theorem Heeding.new (keepParked : Bool) : Heeding (.new keepParked) := by
  intro past w r rest a h
  simp [State.new] at h

/-- What was answered before stays explained. -/
theorem Heeding.before (k : Heeding s) (hq : ∀ a, Queues a s → Queues a s')
    {past more : List Event} {w a : Nat} {r : Reply}
    (hl : s.log = past ++ .effect (.reply w r) :: more) (hr : r = .ok .ready ∨ r = .error .closed)
    (hb : brought past w = some (.receive w .ready)) (hc : .input .closeInbox ∈ past)
    (ht : .input .returned ∉ past) (hs : ∃ op, .effect (.reply op (.ok .completed)) ∈ past)
    (ha : Accepted past a) : Explained past w a ∨ Queues a s' :=
  (k past w r more a hl hr hb hc ht hs ha).imp id (hq a)

/-- The tickets in the state are distinct. -/
theorem Answers.once (k : Answers s h) (t : Nat) : (s.owed h).count t ≤ 1 := by
  have h1 := k.all t
  have h2 := List.nodup_iff_count.mp (admitted_distinct s.log).1 t
  rw [List.count_append] at h1
  omega

theorem Within.hears (k : Within i s h) (ha : Accepted s.log a) (hi : ∀ op, i ≠ .receive op .take) :
    s.interrupt.map (·.op) = some a ∨ Queues a s := by
  rcases k.ledger.posted.holds k.ledger.answers k.ledger.numbered.taken ha with
    h | h | ⟨m, hm, -, h⟩
  · exact .inl h
  · exact .inr (.inl h)
  · rcases k.ledger.posted.ahead m hm with h1 | ⟨op, h1, -⟩
    · omega
    · exact absurd h1 (hi op)

theorem Heeding.act (k : Heeding s) (w : Within i s h) (w' : Within i s' h')
    (hi : i ≠ .closeInbox) (l : ∀ op, i = .receive op .ready →
      Lands (fun _ => False) (fun _ => False) s ∧ ∃ base, Journaled base s)
    (x : Act i n m s h s' h') : Heeding s' := by
  obtain ⟨es, hl, he⟩ := x.returns
  have hq : ∀ a, Queues a s → Queues a s' := fun a q => q.act w'.failure x
  intro past op r rest a e hr hb hc ht hs ha
  rcases split_append (hl.symm.trans e) with ⟨more, h1, -⟩ | ⟨mid, h1, h2⟩
  · exact k.before hq h1 hr hb hc ht hs ha
  have up : ∀ y, y ∈ s.log → y ∈ past := fun y h => h1 ▸ List.mem_append_left _ h
  have hm : ∀ y ∈ mid, y.isEffect := fun y h => he y (h2 ▸ List.mem_append_left _ h)
  have hb' : brought s.log op = some (.receive op .ready) := by
    rwa [h1, brought_effects hm] at hb
  have hc' : .input .closeInbox ∈ s.log := by
    rw [h1] at hc
    refine (List.mem_append.mp hc).resolve_right fun h => ?_
    simpa [Event.isEffect] using hm _ h
  have shut : s.inboxClosed = true := (w.placing.shut hc').resolve_right hi
  have fresh : .effect (.reply op r) ∉ s.log := fun h => by
    refine w'.ledger.answers.fresh e ?_
    simp only [replies, List.mem_filterMap]
    exact ⟨_, up _ h, rfl⟩
  rcases x.closes w.sound (op := op) (by rw [e]; simp) hr with h | h | ⟨t, h, h3⟩ | h | h | ⟨-, h⟩ |
    ⟨⟨y, hy, rfl⟩, h3, h4, h5⟩
  · exact absurd h fresh
  · obtain ⟨_, h3⟩ := w.placed.op op (by rw [h]; rfl)
    simp [hb'] at h3
  · obtain ⟨j, h4, -, h5⟩ := w.placed.thens t h op h3
    exact absurd (Option.some.inj (h4.symm.trans hb')) (h5 _)
  · exact absurd (up _ (w.placing.returned h)) ht
  · exact absurd h hi
  · simp [shut] at h
  have own := w.placed.own _ h3
  obtain rfl : i = .receive y.op .ready := Option.some.inj (own.symm.trans hb')
  obtain rfl : past = s.log := by
    have h6 := List.append_cancel_left (hl.symm.trans h5)
    rw [h2] at h6
    cases mid with
    | nil => simpa using h1
    | cons z mid => simp at h6
  rcases w.hears ha (by simp) with h6 | h6
  swap
  · exact .inr (hq a h6)
  have hi' : s.interrupt.isSome = true := by
    cases hx : s.interrupt <;> simp [hx] at h6 ⊢
  have running : s.phase = .running := by
    have h7 := w.quiet ⟨_, _, rfl⟩
    unfold Quieted at h7
    cases hp : s.phase
    case running => rfl
    case new => exact absurd hs.choose_spec (w.placing.early (.inl hp) _)
    case starting => exact absurd hs.choose_spec (w.placing.early (.inr hp) _)
    all_goals
      have := (h7 (by simp [hp])).2.1
      simp [this] at hi'
  have engaged : s.isEngaged = true := by
    cases h8 : s.isEngaged with
    | true => rfl
    | false => exact absurd ⟨rfl, running, h8, by simp [keepsInterrupt, shut, hi']⟩ h4
  have apart : ∀ t ∈ s.telling, t ≠ y.op := by
    rintro t h7 rfl
    have h8 := w.ledger.answers.once y.op
    have h9 := List.count_pos_iff.mpr h7
    subst hy
    simp only [owed, List.count_append, Option.toList_some, List.map_cons, List.map_nil,
      List.count_singleton_self] at h8
    omega
  obtain ⟨l, j⟩ := l _ rfl
  rcases w.explains l j engaged apart (a := a) with (h7 | h7) | ⟨-, h7⟩ | h7
  · exact .inl (.inl h7)
  · exact .inl (.inr (.inl h7))
  · exact .inl (.inr (.inr h7))
  · exact .inr (hq a h7)

/-- More in the log that answers no wait. -/
theorem Heeding.more (k : Heeding s) (hq : ∀ a, Queues a s → Queues a s') {es : List Event}
    (hl : s'.log = s.log ++ es) (hn : ∀ w, .effect (.reply w (.ok .ready)) ∉ es ∧
      .effect (.reply w (.error .closed)) ∉ es) : Heeding s' := by
  intro past op r rest a e hr hb hc ht hs ha
  rcases split_append (hl.symm.trans e) with ⟨more, h1, -⟩ | ⟨mid, -, h2⟩
  · exact k.before hq h1 hr hb hc ht hs ha
  · have h3 : .effect (.reply op r) ∈ es := by rw [h2]; simp
    rcases hr with rfl | rfl
    · exact absurd h3 (hn op).1
    · exact absurd h3 (hn op).2

theorem Queues.more (k : Queues a s) (ht : s'.thens = s.thens) {es : List Event}
    (hl : s'.log = s.log ++ es) : Queues a s' := by
  rcases k with k | k | k
  · exact .inl (ht ▸ k)
  · exact .inr (.inl (hl ▸ List.mem_append_left _ k))
  · exact .inr (.inr (hl ▸ failed_append k es))

theorem Heeding.arrive (k : Heeding s) (i : Input) : Heeding (s.arrive i) :=
  k.more (es := [.input i]) (fun _ q => q.more (es := [.input i]) rfl rfl) rfl (by simp)

theorem Heeding.meet (k : Heeding s) (x : Met i s u) : Heeding u := by
  cases x with
  | told _ hr =>
    refine k.more (fun _ q => q.more rfl rfl) rfl ?_
    rcases hr with rfl | ⟨_, rfl⟩ | rfl <;> simp [invalid]
  | noted =>
    exact k.more (es := []) (fun _ q => q.more (es := []) rfl (by simp)) (by simp) (by simp)
  | @accepted op note =>
    have key : ∃ es, (({ s with interrupt := some ⟨op, note⟩ } : State).abort .cancelled).log =
        s.log ++ es ∧ ∀ e ∈ es, ∀ op r, e ≠ .effect (.reply op r) := by
      simp only [abort, abortSamples, abortOp, abortCalls_eq, sayAll, List.append_assoc]
      refine ⟨_, rfl, ?_⟩
      grind
    obtain ⟨es, hl, he⟩ := key
    refine k.more (fun _ q => q.more ?_ hl) hl fun w => ⟨fun h => he _ h _ _ rfl, fun h =>
      he _ h _ _ rfl⟩
    simp only [abort, abortSamples, abortOp, abortCalls_eq, sayAll, thens]

/-- The waits that the policy ends when it closes the inbox. -/
theorem Heeding.close (k : Heeding s) (o : Outside s) (l : Landing s) (p : Paused s) (g : Good s) :
    Heeding (s.arrive .closeInbox).closeInbox := by
  have hs : ¬ s.Stale .closeInbox := by rintro ⟨_, h, -⟩; cases h
  have w := o.arrive g hs rfl
  have ka := k.arrive .closeInbox
  have la : Lands (fun _ => False) (fun _ => False) (s.arrive .closeInbox) :=
    (l.arrive o hs).mono (fun _ _ _ h => by simp at h) fun _ _ h => by simp at h
  unfold closeInbox
  split
  · exact ka
  rename_i open_
  rw [endWaits_eq]
  intro past op r rest a e hr hb hc ht hs' ha
  have hq : ∀ {u : State} {a}, u.thens = s.thens →
      (∃ es, u.log = (s.arrive .closeInbox).log ++ es) → Queues a (s.arrive .closeInbox) →
        Queues a u := fun h1 ⟨_, h2⟩ q => q.more h1 h2
  rcases split_append (show (s.arrive .closeInbox).log ++ _ = _ from e) with
    ⟨more, h1, -⟩ | ⟨mid, rfl, h2⟩
  · refine ka.before (fun _ q => ?_) h1 hr hb hc ht hs' ha
    exact hq rfl ⟨_, rfl⟩ q
  have gone : ∀ y ∈ mid, ∃ w ∈ s.waits, y = .effect (.reply w.op (.error .closed)) := by
    intro y hy
    have : y ∈ mid ++ .effect (.reply op r) :: rest := List.mem_append_left _ hy
    rw [← h2] at this
    obtain ⟨w, hw, rfl⟩ := List.mem_map.mp this
    exact ⟨w, hw, rfl⟩
  have hm : ∀ y ∈ mid, y.isEffect := fun y h => by obtain ⟨_, -, rfl⟩ := gone y h; rfl
  obtain ⟨x, hx, rfl⟩ : ∃ x ∈ s.waits, x.op = op := by
    have : .effect (.reply op r) ∈ mid ++ .effect (.reply op r) :: rest := by simp
    rw [← h2] at this
    obtain ⟨w, hw, h3⟩ := List.mem_map.mp this
    simp only [Event.effect.injEq, Effect.reply.injEq] at h3
    exact ⟨w, hw, h3.1⟩
  have hx1 := w.placed.waits x hx
  rw [brought_effects hm, hx1.1] at hb
  have waiting : s.waitsForInput = true := by
    simp only [waitsForInput, List.any_eq_true, decide_eq_true_eq]
    exact ⟨x, hx, by simpa using hb⟩
  have h0 : replies mid ⊆ s.waits.map (·.op) := by
    intro t h
    simp only [replies, List.mem_filterMap] at h
    obtain ⟨y, hy, h⟩ := h
    obtain ⟨w, hw, rfl⟩ := gone y hy
    simp only [Option.some.injEq] at h
    exact h ▸ List.mem_map_of_mem hw
  have ha' : Accepted (s.arrive .closeInbox).log a := by
    obtain ⟨h3, h4, h5⟩ := ha
    have h6 : Machine.taken mid = 0 := by
      rw [Machine.taken, List.countP_eq_zero]
      intro y hy
      obtain ⟨_, -, rfl⟩ := gone y hy
      simp
    rw [admitted_effects hm] at h3
    rw [replies_append, List.mem_append, not_or] at h4
    rw [brought_effects hm, taken_append, h6, Nat.add_zero] at h5
    exact ⟨h3, h4.1, h5⟩
  rcases w.hears ha' (by simp) with h3 | h3
  swap
  · exact .inr (hq rfl ⟨_, rfl⟩ h3)
  have engaged : s.isEngaged = true := by
    cases h4 : s.isEngaged with
    | true => rfl
    | false =>
      rcases p waiting h4 with h5 | h5
      · have h3 : s.interrupt.map (·.op) = some a := h3
        simp [h5] at h3
      · exact absurd h5 open_
  have apart : ∀ t ∈ s.telling, t ≠ x.op := by
    rintro t h7 rfl
    have h8 := w.ledger.answers.once x.op
    have h9 : 0 < (s.arrive .closeInbox).telling.count x.op := List.count_pos_iff.mpr h7
    have h10 : 0 < ((s.arrive .closeInbox).waits.map Wait.op).count x.op :=
      List.count_pos_iff.mpr (List.mem_map_of_mem hx)
    simp only [owed, List.count_append] at h8
    omega
  rcases w.explains (s := s.arrive .closeInbox) la
    ((g.toFair.journaled).imp fun _ j => j.arrive _ _ (.inr (by simp))) engaged apart (a := a) with
    (h7 | h7) | ⟨h7, -⟩ | h7
  · obtain ⟨t, q, h8, h9, h10⟩ := h7
    refine .inl (.inl ⟨t, q, by rw [brought_effects hm]; exact h8,
      by rw [admitted_effects hm]; exact h9, ?_⟩)
    rw [replies_append, List.mem_append, not_or]
    refine ⟨h10, fun h => ?_⟩
    obtain ⟨w', hw', rfl⟩ := List.mem_map.mp (h0 h)
    have := (w.placed.waits w' hw').1
    simp [this] at h8
  · obtain ⟨t, before, after, base, h8, h9, h10, h11, h12, h13⟩ := h7
    have quiet : ∀ y ∈ mid, y.quiet := fun y h => by obtain ⟨_, -, rfl⟩ := gone y h; rfl
    refine .inl (.inr (.inl ⟨t, before, after ++ mid, base, by rw [brought_effects hm]; exact h8,
      by rw [h9]; simp, ?_, ?_, ?_, ?_⟩))
    · cases h10 with
      | spawned h => exact .spawned (by rwa [handed_quiet quiet])
      | resumed h h' => exact .resumed (List.mem_append_left _ h) (by rwa [handed_quiet quiet])
    · rw [Machine.durable, book_quiet quiet]; exact h11
    · intro h
      refine h12 ((List.mem_append.mp h).resolve_right fun h => ?_)
      simpa [Event.isEffect] using hm _ h
    · rw [admitted_effects hm]
      simp only [brought_effects hm]
      exact h13
  · exact absurd h7 open_
  · exact .inr (hq rfl ⟨_, rfl⟩ h7)

theorem Heeding.step (k : Heeding s) (o : Outside s) (l : Landing s) (p : Paused s) (g : Good s)
    (c : i.Counted) : Heeding (s.step i) := by
  rcases step_eq s i with ⟨-, h⟩ | ⟨hs, h⟩ <;> rw [h]
  · exact k.more (es := [.input i, .effect (.refused .usedTicket)])
      (fun _ q => q.more (es := [.input i, .effect (.refused .usedTicket)]) rfl (by simp [say]))
      (by simp [say]) (by simp)
  have taken : Heeding ((s.arrive i).take i) := by
    by_cases hi : i.isInterrupt = true
    · exact (k.arrive i).meet (take_met _ hi)
    simp only [Bool.not_eq_true] at hi
    by_cases hc : i = .closeInbox
    · subst hc
      exact k.close o l p g
    · exact (o.take_ind (P := fun t _ => Heeding t ∧
        Lands (fun t => ∃ request, i = .begin t request) (fun t => i = .drop t) t)
        g c hs hi ⟨k.arrive i, l.arrive o hs⟩ fun w w' f p x =>
          ⟨p.1.act w w' hc (fun op h => ⟨p.2.mono (fun _ _ _ h' => by simp [h] at h')
            fun _ _ h' => by simp [h] at h', (f (by simp [h])).journaled⟩) x, p.2.act w x⟩).2.1
  exact ((o.take g c hs).settle_ind (P := fun t _ => Heeding t) (g.take c hs)
    (o.ordered.take g c hs) taken fun w w' p x => p.act w w' (by simp) (by simp) x).2

/-- What the four hold of together. -/
structure Waiting (s : State) : Prop where
  outside : Outside s
  landing : Landing s
  paused : Paused s
  heeding : Heeding s

theorem Waiting.new (keepParked : Bool) : Waiting (.new keepParked) :=
  ⟨.new _, .new _, fun h => by simp [State.new, waitsForInput] at h, .new _⟩

theorem Waiting.step (k : Waiting s) (g : Good s) (c : i.Counted) : Waiting (s.step i) :=
  ⟨k.outside.step g c, k.landing.step k.outside g c, k.paused.step k.outside.ordered g c,
    k.heeding.step k.outside k.landing k.paused g c⟩

/-- A ticket has one answer. -/
theorem Answers.same (k : Answers s h) {t : Nat} {r r' : Reply}
    (h1 : .effect (.reply t r) ∈ s.log) (h2 : .effect (.reply t r') ∈ s.log) : r = r' := by
  have mem : ∀ {log : List Event} {r}, .effect (.reply t r) ∈ log → t ∈ replies log := fun h => by
    simp only [replies, List.mem_filterMap]
    exact ⟨_, h, rfl⟩
  obtain ⟨past, rest, hl⟩ := List.append_of_mem h1
  have h3 := k.fresh hl
  rw [hl] at h2
  rcases List.mem_append.mp h2 with h2 | h2
  · exact absurd (mem h2) h3
  · rcases List.mem_cons.mp h2 with h2 | h2
    · cases h2; rfl
    · obtain ⟨more, rest', rfl⟩ := List.append_of_mem h2
      have := k.fresh (op := t) (past := past ++ .effect (.reply t r) :: more) (r := r')
        (rest := rest') (by rw [hl]; simp)
      exact absurd (mem (List.mem_append_right _ (List.mem_cons_self ..))) this

theorem Queues.said (k : Queues a s) (w : Answers s h) {r : Reply}
    (h1 : .effect (.reply a r) ∈ s.log) : r = .ok .reported ∨ Failed s.log := by
  rcases k with k | k | k
  · refine absurd ?_ (w.owes (t := a) ?_).2
    · simp only [replies, List.mem_filterMap]
      exact ⟨_, h1, rfl⟩
    · simp only [owed, List.mem_append]
      exact .inl (.inl (.inl (.inl (.inl (.inl (.inl (.inr
        (List.mem_flatMap.mpr ⟨_, k, by simp⟩))))))))
  · exact .inl (w.same h1 k)
  · exact .inr k

end State
end Machine
