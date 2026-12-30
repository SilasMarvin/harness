import Machine.Queued

/-!
# Calls start in the order they are open in

`start_calls` counts the calls it knows of and goes on with the open call at that place. So those
must be the first of the open ones.
-/

namespace Machine

open History

theorem Chain.unique {ws : List Write} {h t u : St} (a : Chain h ws t) (b : Chain h ws u) :
    t = u := by
  induction ws generalizing h with
  | nil => cases a; cases b; rfl
  | cons w ws ih =>
    obtain ⟨x, h1, h2⟩ := a
    obtain ⟨y, h3, h4⟩ := b
    rw [h1] at h3
    cases h3
    exact ih h2 h4

theorem Chain.unsnoc {ws : List Write} {w : Write} {h t : St} (c : Chain h (ws ++ [w]) t) :
    ∃ m, Chain h ws m ∧ St.all w.entries m = .ok t := by
  induction ws generalizing h with
  | nil => obtain ⟨m, h1, rfl⟩ := c; exact ⟨h, rfl, h1⟩
  | cons v ws ih =>
    obtain ⟨m, h1, h2⟩ := c
    obtain ⟨n, h3, h4⟩ := ih h2
    exact ⟨n, ⟨m, h1, h3⟩, h4⟩

/-- What a write for call `id` does to the open calls: nothing, or it answers that one. A call that
is not open has none. -/
theorem Shape.opens {id : Nat} {op : Option Nat} {es : List Entry} {h t : St}
    (k : Shape (.call id op) es) (ha : St.all es h = .ok t)
    (hp : ∀ c ∈ h.parked, c ∈ h.opened) : id ∈ h.opened ∧
      (t.opened = h.opened ∨ t.opened = St.without h.opened id) ∧
      ∀ c ∈ t.parked, c ∈ t.opened := by
  rcases k with rfl | rfl | rfl <;> have ha := all_one ha
  · simp only [St.next] at ha
    split at ha <;> simp only [Except.ok.injEq, reduceCtorEq] at ha
    subst ha
    grind
  · simp only [St.next] at ha
    split at ha <;> simp only [Except.ok.injEq, reduceCtorEq] at ha
    subst ha
    grind [mem_without]
  · obtain ⟨h1, rfl⟩ := result_next.mp ha
    grind [mem_without]

/-- The writes of a dispatch are for calls that are open, and open none. -/
theorem Chain.opens {ws : List Write} {h t : St} (c : Chain h ws t)
    (hs : ∀ w ∈ ws, Shape w.next w.entries) (hd : ∀ w ∈ ws, w.next.inDispatch = true)
    (hp : ∀ c ∈ h.parked, c ∈ h.opened) : (∀ x ∈ t.opened, x ∈ h.opened) ∧
      ∀ w ∈ ws, ∀ id op, w.next = .call id op → id ∈ h.opened := by
  induction ws generalizing h with
  | nil => cases c; simp
  | cons w ws ih =>
    simp only [List.forall_mem_cons] at hs hd
    obtain ⟨m, h1, h2⟩ := c
    have key : (∀ x ∈ m.opened, x ∈ h.opened) ∧ (∀ c ∈ m.parked, c ∈ m.opened) ∧
        ∀ id op, w.next = .call id op → id ∈ h.opened := by
      cases hn : w.next with
      | call id op =>
        have := hs.1
        rw [hn] at this
        obtain ⟨h3, h4, h5⟩ := this.opens h1 hp
        refine ⟨?_, h5, by rintro _ _ ⟨⟩; exact h3⟩
        rcases h4 with h4 | h4 <;> rw [h4]
        · exact fun _ h => h
        · exact fun x h => (mem_without.mp h).1
      | sampled op | recorded op =>
        rw [hs.1.record (by simp [hn, Then.isRecord]) h1]
        exact ⟨fun _ h => h, hp, by simp⟩
      | _ => simp [hn, Then.inDispatch] at hd
    obtain ⟨h3, h4⟩ := ih h2 hs.2 hd.2 key.2.1
    refine ⟨fun x hx => key.1 x (h3 x hx), ?_⟩
    simp only [List.forall_mem_cons]
    exact ⟨key.2.2, fun w hw id op e => key.1 id (h4 w hw id op e)⟩

namespace State

variable {i : Input} {n m : Nat} {s s' : State} {h h' : Option Held}

structure InOrder (s : State) : Prop where
  /-- The result of a call that ended uncut is written, or waits to be. -/
  closed : s.failed = false → ∀ last, Chain s.now s.queue last → ∀ c ∈ s.calls,
    c.ended = true → c.cut = false → c.id ∉ last.opened
  /-- Until the dispatch is halted no call is cut, and those started are the first open ones. -/
  first : s.halted = false →
    (∀ c ∈ s.calls, c.cut = false) ∧ s.calls.map (·.id) <+: s.history.opened

theorem InOrder.new (keepParked : Bool) : InOrder (.new keepParked) := by
  constructor <;> simp [State.new]

/-- `InOrder` reads neither the log nor the ticket. -/
theorem InOrder.arrive (o : InOrder s) (log : List Event) (ticket : Nat) :
    InOrder { s with log := log, ticket := ticket } := { o with }

theorem inOrder_nil (hc : s.calls = []) : InOrder s := by
  constructor <;> simp [hc]

theorem closed_act (o : InOrder s) (k : Sound s) (a : Act i n m s h s' h')
    (hf' : s'.failed = false) : ∀ last, Chain s'.now s'.queue last → ∀ c ∈ s'.calls,
      c.ended = true → c.cut = false → c.id ∉ last.opened := by
  have k1 := o.closed
  have none_of : (∀ op max, s.op ≠ .dispatch op max) → s.calls = [] := k.no_calls
  have start : s.phase = .new ∨ s.resume.isSome → s.calls = [] := by
    have := k.phase
    rintro (hp | hr)
    · rw [hp] at this; exact this.1.calls
    · rw [(k.recovering hr).1] at this; exact this.1.calls
  have land : ∀ {w : Writing}, s.writing = some w → s.failed = false →
      ∀ last, Chain w.after s.queue last → ∀ c ∈ s.calls,
        c.ended = true → c.cut = false → c.id ∉ last.opened := fun hw hf last hc =>
    k1 hf last (by simpa [now, hw] using hc)
  have record : ∀ {source next last}, Chain s.now (s.queue ++ [⟨[⟨.record, source⟩], next⟩]) last →
      Chain s.now s.queue last := fun c => by
    obtain ⟨m, h1, h2⟩ := c.unsnoc
    cases h2
    exact h1
  cases a
  case write w rest after _ hw hq ha =>
    intro last c
    refine k1 hf' last ?_
    simp only [now, hw, hq, Option.map_none, Option.getD_none]
    exact ⟨after, ha, c⟩
  case abortCalls cause _ =>
    rw [abortCalls_eq] at hf' ⊢
    intro last c
    have := k1 hf' last c
    simp only
    split <;> grind
  case startOne =>
    intro last c
    have := k1 hf' last c
    simp only [say, List.forall_mem_append]
    exact ⟨this, by simp⟩
  case callEnded how call before after _ _ hq _ _ hs =>
    intro last c
    have := k1 hf' last c
    have hs : s.callSource call _ how = none := hs.resolve_right (by
      rw [show s.failed = false from hf']; simp)
    have hcut : call.cut = true := by unfold callSource at hs; grind
    simp only [forgetCalls, List.mem_filter, List.mem_append, List.mem_cons]
    grind
  case called =>
    intro last c
    have := land ‹_› hf' last c
    simp only [mem_lessWrite]
    grind
  case callReturned id _ _ source call before after _ _ _ _ _ _ _ =>
    have hq : s.calls = before ++ call :: after := ‹_›
    have hi : call.id = id := ‹_›
    intro last c
    obtain ⟨m, h1, h2⟩ := c.unsnoc
    have h3 := k1 hf' m h1
    obtain ⟨-, rfl⟩ := result_next.mp (all_one h2)
    simp only [enqueue, forgetCalls, List.mem_filter, List.mem_append, List.mem_cons, mem_without]
    grind
  case park dispatch id _ call before after _ _ _ _ _ _ _ _ _ =>
    have hq : s.calls = before ++ call :: after := ‹_›
    intro last c
    obtain ⟨m, h1, h2⟩ := c.unsnoc
    have h3 := k1 hf' m h1
    have h4 : last.opened = m.opened := by
      have h2 := all_one h2
      simp only [agent, St.next] at h2
      grind
    simp only [enqueue, h4, List.mem_append, List.mem_cons]
    grind
  case unpark dispatch id _ call before after _ _ _ _ _ _ _ =>
    have hq : s.calls = before ++ call :: after := ‹_›
    intro last c
    obtain ⟨m, h1, h2⟩ := c.unsnoc
    have h3 := k1 hf' m h1
    have h4 : last.opened = m.opened := by
      have h2 := all_one h2
      simp only [agent, St.next] at h2
      grind
    simp only [enqueue, h4, List.mem_append, List.mem_cons]
    grind
  case parkAgain dispatch id _ call before after _ _ _ _ _ _ _ _ _ =>
    have hq : s.calls = before ++ call :: after := ‹_›
    intro last c
    have := k1 hf' last c
    simp only [tell, say, List.mem_append, List.mem_cons]
    grind
  case recordSample => exact fun last c => k1 hf' last (record c)
  case record => exact fun last c => k1 hf' last (record c)
  case refusedStart after op next _ _ hn _ _ hw =>
    have hc := (k.idle_of (t := next) (by simp [thens, hw])
      (.inl (by rcases hn with h | h <;> rw [h] <;> rfl))).calls
    intro last _
    change ∀ c ∈ s.calls, _
    simp [hc]
  case started => exact land ‹_› hf'
  case done => exact land ‹_› hf'
  case landed => exact land ‹_› hf'
  case landedUnheard => exact land ‹_› hf'
  case sampled =>
    rw [endSample_eq] at hf' ⊢
    exact land ‹_› hf'
  case recorded => exact land ‹_› hf'
  case reported => exact land ‹_› hf'
  case finished => exact land ‹_› hf'
  all_goals (try cases ‹Lost _ _ _ _›)
  all_goals (try rw [unwritten_eq] at hf')
  all_goals (try rw [endWaits_eq] at hf' ⊢)
  all_goals first
    | exact k1 hf'
    | exact absurd (show true = false from hf') (by simp)
    | exact absurd (‹s.failed = true›.symm.trans hf') (by simp)
    | (have hc : s.calls = [] := by grind
       intro last _
       change ∀ c ∈ s.calls, _
       simp [hc]; done)

/-- A write for call `id` is durable. The calls started are still the first open ones, and those
that have yet to start are the same. -/
theorem InOrder.called (o : InOrder s) (q : Queued s) (k : Sound s) (hn : s.history.opened.Nodup)
    (hp : ∀ c ∈ s.history.parked, c ∈ s.history.opened) {after : St} {id : Nat} {op : Option Nat}
    (hw : s.writing = some ⟨after, .call id op⟩) (hh : s.halted = false) :
    (∀ c ∈ lessWrite s.calls id, c.cut = false) ∧
      ∀ rest, s.calls.map (·.id) ++ rest = s.history.opened →
        (lessWrite s.calls id).map (·.id) ++ rest = after.opened := by
  have hf : s.failed = false := by simp [halted] at hh; exact hh.1.1.1
  obtain ⟨h1, -⟩ := o.first hh
  refine ⟨fun c hc => ?_, fun rest h2 => ?_⟩
  · obtain ⟨d, hd, rfl, -⟩ := mem_lessWrite.mp hc
    have := h1 d hd
    split <;> exact this
  obtain ⟨op', max, ho⟩ := k.dispatch_of (id := id) (op := op) (by simp [thens, hw])
  have hd := k.in_dispatch (k.phase_of (by simp [ho])) (by simp [ho, ending])
  have hd : ∀ w ∈ s.queue, w.next.inDispatch = true := fun w h => hd _ (by simp only [thens]; grind)
  obtain ⟨es, h3, h4⟩ := q.flying _ hw
  obtain ⟨h5, h6, h7⟩ := h3.opens h4 hp
  obtain ⟨last, h8, h9⟩ := q.chained hf
  have h10 := o.closed hf last h8
  simp only [now, hw, Option.map_some, Option.getD_some] at h8
  obtain ⟨h11, h12⟩ := h8.opens q.shaped hd h7
  -- A call goes if and only if this write answered it.
  have stays : ∀ c ∈ s.calls, c.id = id → ((c.ended = false ∨ 0 < c.writes - 1) ↔
      id ∈ after.opened) := by
    intro c hc hi
    subst hi
    have h13 := k.callWrites c hc
    simp only [thens, hw, Option.map_some, Option.toList_some, List.singleton_append,
      List.countP_cons, Then.isFor, decide_true, ite_true, Nat.add_sub_cancel] at h13
    rw [h13, Nat.add_sub_cancel]
    constructor
    · rintro (he | he)
      · exact h11 _ (h9 c hc he).1
      · obtain ⟨t, ht, hx⟩ := List.countP_pos_iff.mp he
        obtain ⟨w, hw', rfl⟩ := List.mem_map.mp ht
        cases hn' : w.next <;> rw [hn'] at hx <;> simp only [Then.isFor, Bool.false_eq_true,
          decide_eq_true_eq] at hx
        subst hx
        exact h12 w hw' _ _ hn'
    · intro hm
      cases he : c.ended
      · exact .inl rfl
      refine .inr (List.countP_pos_iff.mpr ?_)
      refine Classical.byContradiction fun hx => ?_
      simp only [List.mem_map, not_exists, not_and, Bool.not_eq_true] at hx
      have h14 := h8.same q.shaped (x := c.id) hd fun w hw' => hx _ ⟨w, hw', rfl⟩
      exact h10 c hc he (h1 c hc) (h14.1.mpr hm)
  have others : ∀ c ∈ s.calls, c.id ≠ id → (c.ended = false ∨ 0 < c.writes) := fun c hc _ => by
    cases he : c.ended
    · exact .inl rfl
    · exact .inr (k.callEnded c hc he)
  have ids : ∀ p : Nat → Bool, (∀ c ∈ s.calls, p c.id = true ↔ (c.id ≠ id ∨ id ∈ after.opened)) →
      (lessWrite s.calls id).map (·.id) = (s.calls.map (·.id)).filter p := by
    intro p hp
    unfold lessWrite
    generalize s.calls = calls at stays others hp
    clear h1 h2 h9 h10
    induction calls with
    | nil => rfl
    | cons c cs ih =>
      simp only [List.forall_mem_cons] at stays others hp
      have := ih stays.2 others.2 hp.2
      by_cases hc : c.id = id
      · have h3 := stays.1 hc
        have h4 := hp.1
        by_cases hm : id ∈ after.opened <;> simp_all
      · have h3 := others.1 hc
        have h4 := hp.1
        simp_all
  rcases h6 with h6 | h6
  · have h6 : after.opened = s.history.opened := h6
    rw [ids (fun _ => true) (by simp [h6, h5]), h6,
      List.filter_eq_self.mpr fun _ _ => rfl]
    exact h2
  · have h6 : after.opened = St.without s.history.opened id := h6
    have h13 := k.writesCalled id op (by simp [thens, hw])
    have h14 : id ∉ rest := fun h => by
      rw [← h2, List.nodup_append] at hn
      exact hn.2.2 _ h13 _ h rfl
    rw [ids (· ≠ id) (by simp [h6, mem_without]), h6, ← h2]
    simp only [St.without, List.filter_append]
    rw [List.filter_eq_self (l := rest) |>.mpr fun x hx => by simp; rintro rfl; exact h14 hx]

theorem first_act (o : InOrder s) (q : Queued s) (k : Sound s) (hn : s.history.opened.Nodup)
    (hp : ∀ c ∈ s.history.parked, c ∈ s.history.opened) (a : Act i n m s h s' h')
    (hh : s'.halted = false) :
    (∀ c ∈ s'.calls, c.cut = false) ∧ s'.calls.map (·.id) <+: s'.history.opened := by
  have k1 := o.first
  by_cases hc : s.calls = []
  · clear k1
    acts a
    case abortCalls => split <;> simp [hc]
    case startOne => simp_all
    all_goals first
      | (simp [hc]; done)
      | (simp_all; done)
      | (split <;> simp [hc])
  obtain ⟨op, max, ho⟩ := k.calls hc
  have k2 : s.phase = .running ∨ s.phase = .finishing ∧ s.dropped = true := by
    have := k.phase
    rcases k.phase_of (by simp [ho]) with hp | hp <;> rw [hp] at this <;>
      simp only [InPhase, ho] at this <;> simp_all
  have k3 : ∀ w : Writing, s.writing = some w → w.next.inDispatch = true := fun w hw =>
    k.in_dispatch (k.phase_of (by simp [ho])) (by simp [ho, ending]) _ (by simp [thens, hw])
  have k4 := k.recording
  have k5 := k.callEnded
  acts a
  case called =>
    obtain ⟨h1, h2⟩ := o.called q k hn hp ‹s.writing = some _› hh
    exact ⟨h1, (k1 hh).2.imp fun rest => h2 rest⟩
  case startOne =>
    have hr := ‹s.history.opened = _›
    obtain ⟨h1, -⟩ := k1 hh
    simp only [List.map_append, List.map_cons, List.map_nil, List.forall_mem_append]
    exact ⟨⟨h1, by simp⟩, by rw [hr]; simp⟩
  case callEnded =>
    have hs := ‹_ = none ∨ s.failed = true›
    obtain ⟨h1, h2⟩ := k1 hh
    have h3 : s.failed = false := by simp only [halted] at hh; grind
    have h4 := hs.resolve_right (by simp [h3])
    have h5 := h1 _ (by rw [‹s.calls = _›]; simp; exact .inr (.inl rfl))
    unfold callSource at h4
    split at h4 <;> simp [h5] at h4
  case callReturned id _ _ source call before after _ _ _ _ _ _ _ =>
    have hq : s.calls = before ++ call :: after := ‹_›
    obtain ⟨h1, h2⟩ := k1 hh
    have h3 : (before ++ { call with ended := true, writes := call.writes + 1 } :: after).filter
        (fun c => !c.ended || decide (c.writes > 0)) =
          before ++ { call with ended := true, writes := call.writes + 1 } :: after := by
      rw [List.filter_eq_self]
      simp only [List.mem_append, List.mem_cons]
      grind
    rw [h3]
    rw [hq] at h1 h2
    simp only [List.forall_mem_append, List.forall_mem_cons, List.map_append, List.map_cons]
      at h1 h2 ⊢
    exact ⟨h1, h2⟩
  all_goals simp only [halted] at hh k1
  all_goals first
    | exact k1 hh
    | (have := k3 _ ‹_›
       rcases ‹_ ∨ _› with rfl | rfl <;> simp [Then.inDispatch] at this; done)
    | (have := k3 _ ‹_›
       simp [Then.inDispatch] at this; done)
    | (exfalso; simp_all [Then.isStart]; done)
    | grind [isEngaged, canBeInterrupted, Then.inDispatch, Then.isRecord, Halts]

theorem InOrder.act (o : InOrder s) (q : Queued s) (k : Sound s) (hn : s.history.opened.Nodup)
    (hp : ∀ c ∈ s.history.parked, c ∈ s.history.opened) (a : Act i n m s h s' h') : InOrder s' :=
  ⟨closed_act o k a, first_act o q k hn hp a⟩

end State
end Machine
