import Machine.Rests
import Machine.Unreported

/-!
# Why a wait has no answer yet
-/

namespace Machine

open History

namespace State

variable {i j : Input} {n m op a : Nat} {s s' t u : State} {h h' : Option Held}
  {b : Nat → Option Input}

/-! ### What the work of a step leaves alone -/

/-- The waits are the same, on the same inbox. -/
def Leaves (s t : State) : Prop := t.waits = s.waits ∧ t.inboxClosed = s.inboxClosed

theorem Leaves.trans (h1 : Leaves s t) (h2 : Leaves t u) : Leaves s u :=
  ⟨h2.1.trans h1.1, h2.2.trans h1.2⟩

theorem report_leaves (op : Nat) (text : Bool) : Leaves s (s.report op text) := by
  unfold report; split <;> exact ⟨rfl, rfl⟩

theorem answerOpen_leaves (op : Nat) (r : Reply) : Leaves s (s.answerOpen op r) := by
  unfold answerOpen; split <;> exact ⟨rfl, rfl⟩

theorem endDispatch_leaves (op : Nat) : Leaves s (s.endDispatch op) := by
  unfold endDispatch
  repeat' split
  all_goals first
    | exact ⟨rfl, rfl⟩
    | exact answerOpen_leaves _ _
    | exact report_leaves _ _

theorem startCalls_leaves (op max : Nat) : Leaves s (s.startCalls op max) := by
  obtain ⟨calls, log, h⟩ := startEach_eq op max (s.history.opened.drop s.calls.length)
    (s.calls.countP (!·.ended)) s
  rw [startCalls, h]
  exact ⟨rfl, rfl⟩

theorem dispatch_leaves : Leaves s s.dispatch := by
  unfold dispatch
  split
  · rename_i op max _
    simp only
    have : Leaves s (if s.halted = true then s else s.startCalls op max) := by
      split
      · exact ⟨rfl, rfl⟩
      · exact startCalls_leaves _ _
    generalize (if s.halted = true then s else s.startCalls op max) = t at this
    split
    · exact this.trans (endDispatch_leaves _)
    · exact this
  · exact ⟨rfl, rfl⟩

theorem begin_leaves (op : Nat) (request : Request) : Leaves s (s.begin op request) := by
  unfold begin
  simp only
  split
  · exact ⟨rfl, rfl⟩
  cases request <;> simp only
  case dispatch max =>
    split
    · exact ⟨rfl, rfl⟩
    · exact Leaves.trans (t := { s with
        landed := none
        stepping := decide (Request.dispatch max = .step)
        op := .dispatch op max }) ⟨rfl, rfl⟩ dispatch_leaves
  case push => unfold push; repeat' split
               all_goals exact ⟨rfl, rfl⟩
  case checkpoint => unfold checkpoint; split <;> exact ⟨rfl, rfl⟩
  all_goals
    unfold startChain
    split
    · exact ⟨rfl, rfl⟩
    split
    · exact Leaves.trans ⟨rfl, rfl⟩ (report_leaves _ _)
    · simp only [startContext, startCall, startSample]
      repeat' split
      all_goals exact ⟨rfl, rfl⟩

theorem beginNext_leaves (p : Pending) : Leaves s (s.beginNext p) := by
  unfold beginNext
  split
  · split
    · exact begin_leaves _ _
    split
    · exact Leaves.trans (t := s.abandon p.op) ⟨rfl, rfl⟩ dispatch_leaves
    · exact ⟨rfl, rfl⟩
  · exact ⟨rfl, rfl⟩

theorem beginPending_leaves : Leaves s s.beginPending := by
  have : ∀ (ps : List Pending) (t : State), Leaves t (ps.foldl beginNext t) := by
    intro ps
    induction ps with
    | nil => exact fun _ => ⟨rfl, rfl⟩
    | cons p ps ih => exact fun t => (beginNext_leaves p).trans (ih _)
  exact Leaves.trans (t := { s with pending := [] }) ⟨rfl, rfl⟩ (this _ _)

/-- What an operation in progress keeps from beginning changes nothing else. -/
theorem beginPending_busy (ho : s.op ≠ .none) : ∃ pending, s.beginPending = { s with
    pending := pending } := by
  have : ∀ (ps : List Pending) (t : State), t.op ≠ .none →
      ∃ pending, ps.foldl beginNext t = { t with pending := pending } := by
    intro ps
    induction ps with
    | nil => exact fun t _ => ⟨t.pending, rfl⟩
    | cons p ps ih =>
      intro t ht
      have h1 : t.beginNext p = { t with pending := t.pending ++ [p] } := by
        unfold beginNext
        rw [ite_eq_right (fun h => ht h.1.1)]
      rw [List.foldl_cons, h1]
      obtain ⟨pending, h2⟩ := ih { t with pending := t.pending ++ [p] } ht
      exact ⟨pending, h2⟩
  exact this _ { s with pending := [] } ho

/-! ### A wait on a closed inbox -/

/-- An interrupt is pending, and what is in progress is dropped or a report. -/
def Lingers (s : State) : Prop := s.interrupt.isSome ∧ s.samples = [] ∧
  (s.op = .none ∨ s.dropped = true ∨ ∃ x, s.op = .reporting x)

/-- What an input leaves of the waits on a closed inbox. -/
def Lingering (i : Input) (s : State) (h : Option Held) : Prop :=
  s.canBeInterrupted = true → s.inboxClosed = true → s.waits ≠ [] →
    Lingers s ∧ (i.reports = true → h = none)

theorem _root_.Machine.Input.ends_reports (h : i.ends op) : i.reports = true := by
  cases i <;> simp [Input.ends, Input.reports] at h ⊢

theorem Lingering.act (k : Lingering i s h) (g : Sound s) (hi : i.goesOn = false)
    (a : Act i n m s h s' h') : Lingering i s' h' := by
  have h1 := g.dropped
  have h2 := @Input.ends_reports i
  have h3 := @Input.reports_drops i
  unfold Lingering Lingers at *
  acts a
  case started hn _ hw =>
    have := (g.idle_of (t := _) (by simp only [thens, hw]; exact List.mem_cons_self ..)
      (.inl (by rcases hn with rfl | rfl <;> rfl))).waits
    exact fun _ _ h => absurd this h
  case dropWaiting hd _ _ =>
    intro h4 h5 h6
    have h7 : s.waits ≠ [] := by rintro h; simp [h] at h6
    exact ⟨(k h4 h5 h7).1, fun hr => by
      rcases hd with rfl | rfl <;> cases hr⟩
  case dropTold hd _ =>
    intro h4 h5 h6
    exact ⟨(k h4 h5 h6).1, fun hr => by
      rcases hd with rfl | rfl <;> cases hr⟩
  case abortSamples =>
    intro h4 h5 h6
    obtain ⟨⟨h7, h8, h9⟩, h10⟩ := k h4 h5 h6
    exact ⟨⟨h7, by simp [h8], h9⟩, h10⟩
  all_goals
    try simp only [canBeInterrupted] at *
    try grind [keepsInterrupt, isEngaged]

/-- The waits on a closed inbox wait for something in progress. -/
def Behind (s : State) : Prop := s.inboxClosed = true → s.waits ≠ [] →
  Lingers s ∧ s.op ≠ .none

theorem dispatch_lingers (k : Lingers s) (hf : s.failed = false) (hs : s.stop = none) :
    Lingers s.dispatch := by
  unfold dispatch
  split
  · rename_i op max ho
    have hd : s.dropped = true := by
      rcases k.2.2 with h | h | ⟨x, h⟩
      · simp [ho] at h
      · exact h
      · simp [ho] at h
    simp only [halted, hd, Bool.or_true, Bool.true_or, ite_true]
    split
    · simp only [endDispatch, hf, hs, hd, answerOpen, Bool.false_eq_true, ite_false, ite_true]
      split
      · exact ⟨k.1, k.2.1, .inl rfl⟩
      · exact ⟨k.1, k.2.1, .inr (.inl hd)⟩
    · exact k
  · exact k

theorem reportToWaits_waits (h : s.keepsInterrupt = true ∧ s.op = .none) :
    s.reportToWaits.waits = [] := by
  have : ∀ (ws : List Wait) (t : State), (ws.foldl reportToWait t).waits = t.waits := by
    intro ws
    induction ws with
    | nil => exact fun _ => rfl
    | cons w ws ih =>
      refine fun t => (ih _).trans ?_
      unfold reportToWait
      split
      · exact (report_leaves _ _).1
      · rfl
  unfold reportToWaits
  rw [ite_eq_left h]
  exact this _ _

theorem _root_.Machine.Act.interruptible (a : Act .deliver n m s h s' h')
    (hc : s'.canBeInterrupted = true) : s.canBeInterrupted = true := by
  unfold canBeInterrupted at *
  acts a <;> try simp_all

theorem advance_behind (k : s.inboxClosed = true → s.waits ≠ [] → Lingers s)
    (hf : s.failed = false) (hs : s.stop = none) : Behind s.advance := by
  have h1 : Lingers s → Lingers s.finishResume ∧ s.finishResume.failed = false ∧
      s.finishResume.stop = none := by
    intro k
    unfold finishResume
    repeat' split
    all_goals exact ⟨k, hf, hs⟩
  have h2 : Leaves s s.finishResume := by
    unfold finishResume
    repeat' split
    all_goals exact ⟨rfl, rfl⟩
  have h3 := h2.trans dispatch_leaves
  have h4 : Lingers s → Lingers s.finishResume.dispatch := fun k =>
    dispatch_lingers (h1 k).1 (h1 k).2.1 (h1 k).2.2
  unfold advance
  generalize s.finishResume.dispatch = t at *
  have h5 : Behind t.forgetUntold.reportToWaits.beginPending := by
    intro hc hw
    have h6 := beginPending_leaves (s := t.forgetUntold.reportToWaits)
    rw [h6.1] at hw
    by_cases h7 : t.forgetUntold.keepsInterrupt = true ∧ t.forgetUntold.op = .none
    · exact absurd (reportToWaits_waits h7) hw
    · have h8 : t.forgetUntold.reportToWaits = t.forgetUntold := by
        unfold reportToWaits; rw [ite_eq_right h7]
      rw [h8] at hc hw h6 ⊢
      have hc' : t.inboxClosed = true := h6.2.symm.trans hc
      have k' := h4 (k (h3.2.symm.trans hc') (h3.1 ▸ hw))
      have ho : t.op ≠ .none := fun ho =>
        h7 ⟨by simpa [keepsInterrupt, forgetUntold, hc'] using k'.1, ho⟩
      obtain ⟨pending, h9⟩ := beginPending_busy (s := t.forgetUntold) ho
      rw [h9]
      exact ⟨k', ho⟩
  generalize t.forgetUntold.reportToWaits.beginPending = u at *
  have h6 : Behind
      (if ¬ u.isEngaged ∧ u.waitsForInput ∧ ¬ u.keepsInterrupt then u.rest else u) := by
    split
    · rename_i h
      intro hc hw
      have := (h5 hc hw).1.1
      have hc : u.inboxClosed = true := hc
      simp [keepsInterrupt, hc, this] at h
    · exact h5
  simp only
  generalize (if ¬ u.isEngaged ∧ u.waitsForInput ∧ ¬ u.keepsInterrupt then u.rest else u) = v at *
  split
  · exact h6
  · exact h6

theorem settle_behind (g : Good s) (d : Drained s)
    (k : s.canBeInterrupted = true → s.inboxClosed = true → s.waits ≠ [] → Lingers s)
    (q : Quieted s.settle) : Behind s.settle := by
  intro hc hw
  have hs := g.toFair.acts (walk_settle g)
  have hi : s.settle.canBeInterrupted = true := by
    have h1 := hs.sound.waited hw
    have h2 : ¬ _ := fun h => hw (q h).1
    simp only [not_or, Bool.not_eq_true, Option.isSome_eq_false_iff,
      Option.isNone_iff_eq_none] at h2
    simp [canBeInterrupted, h1, h2.1, h2.2.1]
  have hi := ((walk_settle g).back (W := fun t => t.canBeInterrupted = true) (Q := False)
    (fun a h => .inl (a.interruptible h)) hi).resolve_right id
  have h0 := hi
  simp only [canBeInterrupted, Bool.and_eq_true, Option.isNone_iff_eq_none,
    Bool.not_eq_true'] at h0
  have key := advance_behind (k hi) h0.1.2 h0.1.1
  have da := d.acts g.toFair (walk_advance (i := .deliver) rfl g) rfl
  have ga := g.toFair.acts (walk_advance (i := .deliver) rfl g)
  have ht : ∃ v, s.advance.writeNext = (true, v) ∧ Behind v := by
    generalize s.advance = t at *
    unfold writeNext
    split
    · exact ⟨t, rfl, key⟩
    rename_i hw
    simp only [Bool.not_eq_true, Option.isSome_eq_false_iff, Option.isNone_iff_eq_none] at hw
    split
    · exact ⟨t, rfl, key⟩
    · split
      · exact ⟨_, rfl, key⟩
      · exact (da.legal ga.queued hw ‹_› ‹_›).elim
  obtain ⟨v, hv, k⟩ := ht
  have : s.settle = v := by unfold settle; rw [hv]; rfl
  rw [this] at hc hw ⊢
  exact k hc hw

theorem Behind.new (keepParked : Bool) : Behind (.new keepParked) := by
  intro h; simp [State.new] at h

theorem Behind.step (k : Behind s) (o : Outside s) (g : Good s) (c : i.Counted) :
    Behind (s.step i) := by
  have q := o.quieted.step o.ordered g c
  rcases step_eq s i with ⟨-, h⟩ | ⟨hs, h⟩ <;> rw [h]
  · exact k
  rw [h] at q
  refine settle_behind (g.take c hs) (o.ordered.drained.take g c hs) ?_ q
  have ka : s.inboxClosed = true → s.waits ≠ [] → Lingers s := fun hc hw => (k hc hw).1
  by_cases hi : i.isInterrupt = true
  · have hm := take_met (s.arrive i) hi
    generalize (s.arrive i).take i = u at hm
    cases hm with
    | told => exact fun _ => ka
    | noted => exact fun _ hc hw => ka hc hw
    | accepted _ hn _ =>
      intro _ hc hw
      simp only [abort, abortSamples, abortOp, abortCalls_eq, sayAll] at hc hw
      have := (ka hc hw).1
      have hn : s.interrupt = none := hn
      simp [hn] at this
  simp only [Bool.not_eq_true] at hi
  by_cases h1 : i = .deliver
  · subst h1
    intro _ hc hw
    have hc : ((s.arrive .deliver).deliver).inboxClosed = true := hc
    have hw : ((s.arrive .deliver).deliver).waits ≠ [] := hw
    show Lingers (s.arrive .deliver).deliver
    unfold State.deliver at hc hw ⊢
    split at hc
    · rw [ite_eq_left ‹_›] at hw ⊢
      exact ka hc hw
    · rename_i h1
      rw [rouse_all] at hc
      exact absurd (.inl hc) h1
  by_cases h2 : i = .childrenClosed
  · subst h2
    simp only [State.take]
    split
    · exact fun _ => ka
    · exact fun _ => ka
  have h3 : i.goesOn = false := by cases i <;> simp [Input.goesOn] at h1 h2 ⊢
  have := (o.take_ind (P := Lingering i) g c hs hi (fun _ hc hw => ⟨ka hc hw, fun hr => by
    have := Input.reports_ticket hr
    cases i <;> simp [Input.ticket, Input.held] at this ⊢⟩)
    fun w _ _ p a => p.act w.sound h3 a).2
  exact fun h1 h2 h3 => (this h1 h2 h3).1

/-! ### A wait on an open inbox -/

/-- Everything queued was taken if somebody waits on an open inbox. -/
def Emptied (s : State) : Prop := s.inboxClosed = false → s.waits ≠ [] → s.queued ≤ s.taken

theorem Emptied.act (k : Emptied s) (a : Act i n m s h s' h') : Emptied s' := by
  unfold Emptied at *
  acts a <;> try grind [keepsInterrupt]

theorem Emptied.new (keepParked : Bool) : Emptied (.new keepParked) := by
  intro _ h; simp [State.new] at h

theorem Emptied.step (k : Emptied s) (g : Good s) (c : i.Counted) : Emptied (s.step i) :=
  g.step_ind (P := Emptied) c (fun _ _ => k)
    (fun _ _ a _ => Emptied.act (s := s.arrive _) k a) fun _ _ p a => p.act a

/-- The inbox is closed for a reason. -/
def Shut (s : State) : Prop := s.inboxClosed = true → .input .closeInbox ∈ s.log ∨ s.Ends

theorem Shut.act (k : Shut s) (g : Sound s) (hi : i = .closeInbox → .input i ∈ s.log)
    (a : Act i n m s h s' h') : Shut s' := by
  obtain ⟨es, hl, -⟩ := a.returns
  have key : s'.inboxClosed = true → (s.inboxClosed = true ∧ (s.Ends → s'.Ends)) ∨ s'.Ends ∨
      i = .closeInbox := by
    have h1 : ∀ w, s.writing = some w → w.next.isStart = true → s.phase = .starting :=
      fun w hw h => g.starting (by simp [thens, hw]) h
    unfold Ends
    clear hi hl k g
    acts a <;> try grind [Then.isStart]
  intro hc
  rw [hl]
  rcases key hc with ⟨h1, h2⟩ | h1 | h1
  · exact (k h1).imp (List.mem_append_left _) h2
  · exact .inr h1
  · exact .inl (List.mem_append_left _ (h1 ▸ hi h1))

theorem Shut.new (keepParked : Bool) : Shut (.new keepParked) := by
  intro h; simp [State.new] at h

theorem Shut.step (k : Shut s) (g : Good s) (c : i.Counted) : Shut (s.step i) := by
  have up : ∀ {t : State} {es}, t.inboxClosed = s.inboxClosed → t.phase = s.phase →
      t.log = s.log ++ es → Shut t := by
    intro t es h1 h2 h3 h
    rw [h3]
    exact (k (h1 ▸ h)).imp (List.mem_append_left _) (by unfold Ends; rw [h2]; exact id)
  rcases step_eq s i with ⟨-, h⟩ | ⟨hs, h⟩ <;> rw [h]
  · exact up (es := [.input i, .effect (.refused .usedTicket)]) rfl rfl (by simp [say])
  have grown : ∀ {n m : Nat} {t t' : State} {h h' : Option Held}, .input i ∈ t.log →
      Act i n m t h t' h' → .input i ∈ t'.log := fun h1 a => by
    obtain ⟨es, h2, -⟩ := a.returns
    exact h2 ▸ List.mem_append_left _ h1
  have mem : .input i ∈ (s.arrive i).log := by simp [arrive]
  have ka : Shut (s.arrive i) := up (es := [.input i]) rfl rfl rfl
  have taken := g.take_ind (P := fun t _ => Shut t ∧ .input i ∈ t.log) c hs
    (fun _ => ⟨ka, mem⟩)
    (fun hd _ a _ => by subst hd; exact ⟨ka.act (g.sound.arrive _ _) (fun _ => mem) a, grown mem a⟩)
    fun g _ p a => ⟨p.1.act g.sound (fun _ => p.2) a, grown p.2 a⟩
  exact (g.take c hs).settle_ind taken.1 fun g p a => p.act g.sound (by simp) a

/-! ### Together -/

/-- What holds between two steps of the waits. -/
structure Wakes (s : State) : Prop where
  outside : Outside s
  owing : Owing s
  behind : Behind s
  emptied : Emptied s
  shut : Shut s

theorem Wakes.new (keepParked : Bool) : Wakes (.new keepParked) :=
  ⟨.new _, .new _, .new _, .new _, .new _⟩

theorem Wakes.step (k : Wakes s) (g : Good s) (c : i.Counted) : Wakes (s.step i) :=
  ⟨k.outside.step g c, k.owing.step g c, k.behind.step k.outside g c, k.emptied.step g c,
    k.shut.step g c⟩

/-- Who has asked for input and has no answer waits, or is to be told of an interrupt. -/
theorem Placed.receives (k : Placed b i s none) {t : Nat} {how : Receive} (ht : t ∈ s.owed none)
    (hb : b t = some (.receive t how)) :
    (∃ w ∈ s.waits, w.op = t ∧ w.how = how) ∨ t ∈ s.telling := by
  have no : ¬ Beside b t := by
    rintro ⟨j, h1, -, h2⟩
    exact h2 how (Option.some.inj (h1.symm.trans hb))
  have no' : ¬ _root_.Machine.Begins b t := by
    rintro ⟨r, h⟩
    simp [h] at hb
  unfold State.owed at ht
  simp only [List.mem_append] at ht
  rcases ht with ((((((((ht | ht) | ht) | ht) | ht) | ht) | ht) | ht) | ht) | ht
  · simp at ht
  · simp at ht; obtain ⟨x, hx, rfl⟩ := ht; exact absurd (k.resume x hx) no
  · obtain ⟨u, hu, ht⟩ := List.mem_flatMap.mp ht
    exact absurd (k.thens u hu t ht) no
  · unfold opOwed at ht
    split at ht <;> simp at ht
    exact absurd (k.op t ht) no'
  · simp only [pendingOwed, List.mem_map, List.mem_filter] at ht
    obtain ⟨p, ⟨h1, -⟩, rfl⟩ := ht
    exact absurd ⟨_, k.pending p h1⟩ no'
  · simp at ht; obtain ⟨x, hx, rfl⟩ := ht; exact absurd (k.samples x hx).1 no'
  · simp at ht
    obtain ⟨w, hw, rfl⟩ := ht
    have := (k.waits w hw).1.symm.trans hb
    simp only [Option.some.injEq, Input.receive.injEq, true_and] at this
    exact .inl ⟨w, hw, rfl, this⟩
  · simp at ht; obtain ⟨x, hx, rfl⟩ := ht; exact absurd (k.interrupt x hx) no
  · simp at ht; obtain ⟨x, hx, rfl⟩ := ht; exact absurd (k.marks x hx) no
  · exact .inr ht

/-- An interrupt the state holds is accepted. -/
theorem Vouched.accepts (k : Vouched s) (l : Ledger i s h) {a : Nat}
    (hs : s.interrupt.map (·.op) = some a ∨ .reported a ∈ s.thens) : Accepted s.log a := by
  obtain ⟨h1, h2⟩ := k a (hs.imp id .inr)
  refine ⟨h1, (l.answers.owes (t := a) ?_).2, h2⟩
  simp only [owed, List.mem_append]
  rcases hs with hs | hs
  · refine .inl (.inl (.inr ?_))
    cases hx : s.interrupt <;> simp [hx] at hs ⊢
    exact hs.symm
  · exact .inl (.inl (.inl (.inl (.inl (.inl (.inl (.inr
      (List.mem_flatMap.mpr ⟨_, hs, by simp⟩))))))))

/-- A report in progress is queued or being written. -/
theorem Sound.reports (k : Sound s) {x : Nat} (ho : s.op = .reporting x) :
    .reported x ∈ s.thens := by
  have := k.ends
  simp only [ho, ending, ite_true] at this
  obtain ⟨u, hu, h5⟩ := List.countP_pos_iff.mp (by rw [this]; exact Nat.one_pos)
  cases u <;> simp [Then.isEnd] at h5
  · have := k.done _ _ _ hu; simp [ho] at this
  · have := k.reported _ hu; simp only [ho, Op.reporting.injEq] at this
    exact this ▸ hu

/-- Why somebody waits for input. -/
theorem Wakes.waits (k : Wakes s) (g : Good s) {op : Nat} {how : Receive}
    (hb : brought s.log op = some (.receive op how)) (ha : op ∈ admitted s.log)
    (hr : op ∉ replies s.log) : how ≠ .take ∧
      ((.input .closeInbox ∉ s.log ∧ Machine.taken s.log = Machine.queued s.log) ∨
        how = .ready ∧ .input .closeInbox ∈ s.log ∧ (∃ a, Accepted s.log a) ∧
          ¬ Answered.All s.log) := by
  have h1 := k.outside.ledger.answers.waiting ha hr
  have n := k.outside.ledger.numbered
  rcases k.outside.placed.receives h1 hb with ⟨w, hw, rfl, rfl⟩ | ht
  · have hn : s.waits ≠ [] := List.ne_nil_of_mem hw
    have hp := g.sound.waited hn
    obtain ⟨-, h2, h3⟩ := k.outside.placed.waits w hw
    refine ⟨h2, ?_⟩
    cases hc : s.inboxClosed with
    | false =>
      refine .inl ⟨fun h => ?_, ?_⟩
      · simp [(k.outside.placing.shut h).resolve_right (by simp)] at hc
      · have := k.emptied hc hn
        have := n.behind
        rw [← n.queued, ← n.taken]
        omega
    | true =>
      obtain ⟨h4, h5⟩ := k.behind hc hn
      obtain ⟨x, hx⟩ := Option.isSome_iff_exists.mp h4.1
      exact .inr ⟨h3 hc hp, (k.shut hc).resolve_right (by simp [Ends, hp]),
        ⟨x.op, k.outside.known.accepts k.outside.ledger (.inl (by simp [hx]))⟩,
        fun h => h5 (k.owing.rests g h).op⟩
  · have hn : s.telling ≠ [] := List.ne_nil_of_mem ht
    rcases k.outside.placed.telling op ht with ⟨r, h2⟩ | ⟨h2, hc⟩
    · simp [h2] at hb
    rw [h2] at hb
    simp only [Option.some.injEq, Input.receive.injEq, true_and] at hb
    subst hb
    obtain ⟨x, hx⟩ := g.sound.telling hn
    have hp : ¬ s.Ends := by
      intro h
      have := g.sound.phase
      unfold Ends at h
      rcases h with h | h | h <;> rw [h] at this <;> simp only [InPhase, idle_iff] at this <;>
        simp_all
    exact ⟨by simp, .inr ⟨rfl, (k.shut hc).resolve_right hp,
      ⟨x, k.outside.known.accepts k.outside.ledger (.inr (g.sound.reports hx))⟩,
      fun h => hn (k.owing.rests g h).telling⟩⟩

end State
end Machine
