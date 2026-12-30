import Machine.Walk.Parts

/-!
# Operations and calls are sequences of actions
-/

namespace Machine.State

open History

variable {i : Input} {n m : Nat} {s s' : State} {h h' : Option Held}
  {q : Option Request} {b : Option Nat}

/-! ### Calls -/

/-- What starting calls leaves as it was. -/
theorem startEach_eq (dispatch max : Nat) (ids : List Nat) (running : Nat) (t : State) :
    ∃ calls log, startEach dispatch max ids running t =
      { t with calls := calls, log := log } := by
  induction ids generalizing running t with
  | nil => exact ⟨t.calls, t.log, rfl⟩
  | cons id ids ih =>
    unfold startEach
    split
    · obtain ⟨calls, log, h⟩ := ih (running + 1) (({ t with
        calls := t.calls ++ [⟨id, false, false, decide (id ∈ t.history.parked), false, 0⟩] } :
        State).say (.startCall dispatch id))
      exact ⟨calls, log, h⟩
    · exact ⟨t.calls, t.log, rfl⟩

theorem walk_startEach (hi : i.goesOn = true) (dispatch max : Nat) (ids : List Nat) {t : State}
    (ho : t.op = .dispatch dispatch max) (hh : t.halted = false)
    (hs : t.history.opened = t.calls.map (·.id) ++ ids) (hd : t.history.opened.Nodup) :
    Acts i 0 0 t none (startEach dispatch max ids (t.calls.countP (!·.ended)) t) none := by
  induction ids generalizing t with
  | nil => exact .refl
  | cons id ids ih =>
    unfold startEach
    split
    · rename_i hc
      have hn : id ∉ t.calls.map (·.id) := by
        rw [hs, List.nodup_append] at hd
        exact fun h => hd.2.2 id h id (by simp) rfl
      refine (Act.startOne hi ho hh hs hn hc).one.then ?_
      have := ih (t := ({ t with
        calls := t.calls ++ [⟨id, false, false, decide (id ∈ t.history.parked), false, 0⟩] } :
        State).say (.startCall dispatch id)) ho hh (by simp [say, hs]) hd
      simpa [say] using this
    · exact .refl

/-- If no call is left, there was none to start. -/
theorem startEach_none {dispatch max running : Nat} {ids : List Nat} {t : State}
    (h : (startEach dispatch max ids running t).calls = []) :
    t.calls = [] ∧ (running = 0 → ids = []) := by
  induction ids generalizing running t with
  | nil => exact ⟨h, fun _ => rfl⟩
  | cons id ids ih =>
    unfold startEach at h
    split at h
    · simpa [say] using (ih h).1
    · exact ⟨h, fun h => by simp_all⟩

theorem report_op {op' : Op} (hi : s.interrupt.isSome) (op : Nat) (text : Bool) :
    ({ s with op := op' } : State).report op text = s.report op text := by
  obtain ⟨x, hx⟩ := Option.isSome_iff_exists.mp hi
  simp [report, hx, enqueue, reportItems]

theorem walk_answerOpen {op max : Nat} {r : Reply} (ho : s.op = .dispatch op max)
    (hc : s.calls = []) (hf : s.failed = false) (hs : s.stop.isSome ∨ s.dropped = true)
    (hr : r.bare = true) (hi : i.goesOn = true)
    (hw : s.dropped = false → ∃ cause, s.stop = some cause ∧ r = .error (.stopped cause)) :
    Acts i 0 0 s none (s.answerOpen op r) none := by
  have hh : s.halted = false → s.history.opened = [] := by
    simp only [halted]; rcases hs with h | h <;> simp [h]
  unfold answerOpen
  split
  · cases hd : s.dropped
    · rw [endOp_of hd]
      obtain ⟨cause, h1, rfl⟩ := hw hd
      exact (Act.dispatched hi ho hc hd hh).one.then (walk_judged rfl (.inl hi) (by simp) (by simp)
        (.inr ⟨hf, .inl ⟨cause, h1, rfl, rfl⟩⟩))
    · simpa [endOp, hd] using (Act.dispatchedUnheard (i := i) ho hc hd (.inr ‹_›)).one
  · exact (Act.answerOpen r ⟨Reply.bare_plain hr, hi, hw⟩ ho hc hf hs ‹_›).one

theorem walk_endDispatch (hg : i.goesOn = true) (k : Sound s) {op max : Nat}
    (ho : s.op = .dispatch op max)
    (hc : s.calls = []) (hh : s.halted = false → s.history.opened = []) :
    Acts i 0 0 s none (s.endDispatch op) none := by
  have hi' := Input.goesOn_reports hg
  unfold endDispatch
  split
  · rename_i hf
    cases hd : s.dropped
    · rw [endOp_of hd]
      exact (Act.dispatched hg ho hc hd hh).one.then
        (walk_judged rfl (.inl hg) (by simp) (by simp) (.inl ⟨hf, rfl⟩))
    · simpa [endOp, hd] using (Act.dispatchedUnheard (i := i) ho hc hd (.inl hf)).one
  rename_i hf
  simp only [Bool.not_eq_true] at hf
  split
  · rename_i cause hs
    exact walk_answerOpen ho hc hf (.inl (by simp [hs])) rfl hg fun _ => ⟨_, hs, rfl⟩
  rename_i hs
  split
  · exact walk_answerOpen ho hc hf (.inr ‹_›) rfl hg (by simp [*])
  rename_i hd
  simp only [Bool.not_eq_true] at hd
  have a := (Act.dispatched hg ho hc hd hh).one
  split
  · rename_i hi
    rw [← report_op (op' := .none) hi]
    refine a.then (walk_report (k.act (.dispatched hg ho hc hd hh)) hi' ?_ hf hs rfl hi (by simp)
      (.inl rfl))
    have := k.phase
    cases hp : s.phase <;> rw [hp] at this <;> simp only [InPhase, idle_iff] at this <;> simp_all
  · rename_i hi
    rw [endOp_of hd]
    refine a.then (walk_judged rfl (.inl hg) (fun _ => ?_) (fun _ => .calls hg rfl)
      (.inr ⟨hf, .inr ⟨rfl, .inr (.inr ⟨rfl, hs, by simpa using hi, rfl⟩)⟩⟩))
    have := k.phase
    constructor <;> intro hp <;> rw [show s.phase = _ from hp] at this <;>
      simp only [InPhase, idle_iff] at this <;> simp_all

theorem walk_dispatch (hi : i.goesOn = true) (k : Fair s) :
    Acts i 0 0 s none s.dispatch none := by
  unfold dispatch
  split
  · rename_i op max ho
    have key : ∀ t, Acts i 0 0 s none t none → t.op = .dispatch op max →
        (t.halted = false → t.calls = [] → t.history.opened = []) →
        Acts i 0 0 s none (if t.calls = [] then t.endDispatch op else t) none := by
      intro t a ht hh
      split
      · exact a.then (walk_endDispatch hi (k.sound.acts a) ht ‹_› (hh · ‹_›))
      · exact a
    simp only
    split
    · exact key s .refl ho (by simp [*])
    · rename_i hh
      obtain ⟨calls, log, he⟩ := startEach_eq op max (s.history.opened.drop s.calls.length)
        (s.calls.countP (!·.ended)) s
      obtain ⟨-, rest, hr⟩ := k.inOrder.first (by simpa using hh)
      have hr : s.history.opened = s.calls.map (·.id) ++ s.history.opened.drop s.calls.length := by
        rw [← hr, List.drop_left' (by simp)]
      refine key _ (walk_startEach hi op max _ ho (by simpa using hh) hr k.distinct) ?_
        fun _ h => ?_
      swap
      · obtain ⟨h1, h2⟩ := startEach_none h
        change (startEach op max (s.history.opened.drop s.calls.length)
          (s.calls.countP (!·.ended)) s).history.opened = _
        rw [he]
        simpa [h1] using h2 (by simp [h1])
      change (startEach op max (s.history.opened.drop s.calls.length)
        (s.calls.countP (!·.ended)) s).op = _
      rw [he]; exact ho
  · exact .refl

theorem splitCall_some {p : Call → Bool} {calls before after : List Call} {c : Call}
    (h : splitCall p calls = some (before, c, after)) :
    calls = before ++ c :: after ∧ p c = true := by
  induction calls generalizing before with
  | nil => simp [splitCall] at h
  | cons x xs ih =>
    unfold splitCall at h
    split at h
    · simp only [Option.some.injEq, Prod.mk.injEq] at h
      obtain ⟨rfl, rfl, rfl⟩ := h
      exact ⟨rfl, ‹_›⟩
    · simp only [Option.map_eq_some_iff, Prod.mk.injEq] at h
      obtain ⟨⟨b, d, a⟩, h, rfl, rfl, rfl⟩ := h
      have := ih h
      exact ⟨by rw [this.1]; rfl, this.2⟩

theorem runningCall_some {dispatch id : Nat} {before after : List Call} {c : Call}
    (h : s.runningCall dispatch id = some (before, c, after)) :
    (∃ max, s.op = .dispatch dispatch max) ∧ s.calls = before ++ c :: after ∧ c.id = id ∧
      c.ended = false := by
  unfold runningCall at h
  split at h
  · rename_i max ho
    split at h
    · have := splitCall_some h
      exact ⟨⟨max, ‹_ = dispatch› ▸ ho⟩, this.1, by simpa using this.2⟩
    · simp at h
  · simp at h

theorem walk_callEnded {dispatch id : Nat} {how : CallEnd} (hi : i = .callEnded dispatch id how) :
    Acts i 5 0 s none (s.callEnded dispatch id how) none := by
  unfold callEnded
  split
  · exact Acts.refl.weaken (by omega) (by omega)
  rename_i before call after hr
  obtain ⟨⟨max, ho⟩, hc, hid, he⟩ := runningCall_some hr
  split
  · rename_i source hs
    split
    · exact (Act.callEnded hi ho hc hid he (.inr ‹_›)).one.weaken (by omega) (by omega)
    · exact (Act.callReturned hi ho hc hid he hs (by simp_all)).one
  · exact (Act.callEnded hi ho hc hid he (.inl ‹_›)).one.weaken (by omega) (by omega)

theorem walk_park {op dispatch id : Nat} {ms : List Msg} (hi : i = .park op dispatch id) :
    Acts i 0 0 s (some ⟨op, ms, q, b⟩) (s.park op dispatch id) none := by
  unfold park
  split
  · exact walk_tell rfl
  rename_i hk
  split
  · exact walk_tell rfl
  rename_i before call after hr
  obtain ⟨⟨max, ho⟩, hc, hid, he⟩ := runningCall_some hr
  split
  · exact walk_tell rfl
  split
  · exact walk_tell rfl
  split
  · exact (Act.parkAgain (h := ⟨op, ms, q, b⟩) hi (by simpa using hk) ho hc hid he (by simp_all)
      (by simp_all) ‹_›).one
  · exact (Act.park (h := ⟨op, ms, q, b⟩) hi (by simpa using hk) ho hc hid he (by simp_all)
      (by simp_all) (by simp_all)).one

theorem walk_unpark {op dispatch id : Nat} {ms : List Msg}
    (hi : i = .unpark op dispatch id) :
    Acts i 0 0 s (some ⟨op, ms, q, b⟩) (s.unpark op dispatch id) none := by
  unfold unpark
  split
  · exact walk_tell rfl
  rename_i before call after hr
  obtain ⟨⟨max, ho⟩, hc, hid, he⟩ := runningCall_some hr
  split
  · exact walk_tell rfl
  split
  · exact (Act.unpark (h := ⟨op, ms, q, b⟩) hi ho hc hid he (by simp_all) ‹_›).one
  · exact walk_tell rfl

/-! ### Beginning an operation -/

theorem writes_aside {q : Option Request} (h : q.any Request.isWrite = true) :
    q.any Request.isAside = true := by
  cases q with
  | none => simp at h
  | some r => cases r <;> simp [Request.isWrite, Request.isAside] at h ⊢

theorem walk_checkpoint {op : Nat} {ms : List Msg} (hp : s.phase = .running)
    (hf : s.failed = false) (ho : s.op = .none) (hd : s.dropped = false) (hs : s.samples = [])
    (hl : s.landed = none) (hw : s.resting = false)
    (hr : q.any Request.isAside = false ∧ s.stop = none ∧ s.interrupt = none ∨
      q.any Request.isWrite = true)
    (hn : q.isSome = true ∧ i.goesOn = true ∨ i.ends op)
    (hm : q = some (.checkpoint ms) ∨ i = .contextEnded op (.replace ms)) :
    Acts i 0 0 s (some ⟨op, ms, q, b⟩) (s.checkpoint op ms) none := by
  unfold checkpoint
  split
  · rw [endOp_idle ho hd]
    exact walk_judged rfl (hn.imp And.right id) (by simp [invalid]) (by simp [invalid])
      (.inr ⟨hf, .inr ⟨rfl, hr.symm.imp id fun h =>
      .inr ⟨h.1, h.2.1, h.2.2, ho⟩⟩⟩)
  · exact (Act.writeLast (h := ⟨op, ms, q, b⟩) hn hw (by simpa using hr.imp And.right id) hp
      hf ho hs hl (.checkpoint hm ‹_›)).one

theorem walk_begin (hi : i.goesOn = true) (k : Fair s) {op : Nat} {request : Request}
    {dropped : Bool}
    (hp : s.phase = .running) (hl : s.landed = none) (free : s.Free request)
    (hq : s.stepping = decide (request = .step)) (hu : s.Unasked op) (hw : s.resting = false) :
    Acts i 0 0 s (some (Pending.held ⟨op, request, dropped⟩)) (s.begin op request) none := by
  have he : ({ s with landed := none, stepping := decide (request = .step) } : State) = s := by
    rw [← hq, ← hl]
  have ho := free.1
  have hd := k.sound.undropped ho
  unfold begin
  simp only [he]
  split
  · exact walk_judged rfl (.inl hi) (by simp) (by simp) (.inl ⟨‹_›, rfl⟩)
  rename_i hf
  simp only [Bool.not_eq_true] at hf
  have own : ∀ {ms : List Msg} {r : Reply}, r.isOwn = true → r.plain = true →
      (r = .ok .completed → s.Through i ⟨op, ms, some request, none⟩) →
      request.isWrite = true ∨ (∃ max, request = .dispatch max) ∧ r = .ok .completed ∨
        request.isAside = false ∧ s.stop = none ∧ s.interrupt = none →
        Acts i 0 0 s (some ⟨op, ms, some request, none⟩) (s.tell op r) none :=
    fun hr hr' ht hs => walk_judged hr' (.inl hi) (fun _ => by simp [hp]) ht
      (.inr ⟨hf, .inr ⟨hr, hs.imp (by simpa using ·) (.imp (by simpa using ·)
        fun h => ⟨by simpa using h.1, h.2.1, h.2.2, ho⟩)⟩⟩)
  have chain : request.isAside = false → ∀ start : State → State,
      (s.stop = none → s.interrupt = none →
        Acts i 0 0 s (some ⟨op, [], some request, none⟩) (start s) none) →
      Acts i 0 0 s (some ⟨op, [], some request, none⟩) (s.startChain op start) none := by
    intro hq start hstart
    unfold startChain
    split
    · exact walk_judged rfl (.inl hi) (by simp) (by simp)
        (.inr ⟨hf, .inl ⟨_, ‹_›, rfl, by simpa using hq⟩⟩)
    split
    · exact walk_report k.sound (Input.goesOn_reports hi) hp hf ‹_› ho ‹_› (by simp) (.inl rfl)
        (by simpa using hq)
    · exact hstart ‹_› (by simp_all)
  split
  · rename_i messages
    have hs : s.samples = [] := by simpa using free.2
    unfold push
    split
    · exact own rfl rfl (by simp) (.inl rfl)
    split
    · exact own rfl rfl (fun _ => .push hi (by simp [*])) (.inl rfl)
    · exact (Act.writeLast (h := ⟨op, messages, _, _⟩) (.inl ⟨rfl, hi⟩) hw (.inr ⟨rfl, rfl⟩)
        hp hf ho hs hl
        (.push rfl ‹_› ‹_›)).one
  · exact walk_checkpoint hp hf ho hd (by simpa using free.2) hl hw (.inr rfl)
      (.inl ⟨rfl, hi⟩) (.inl rfl)
  · rename_i max
    split
    · exact own rfl rfl (fun _ => .dispatch hi rfl ‹_›) (.inr (.inl ⟨⟨_, rfl⟩, rfl⟩))
    · have a := Act.startDispatch (i := i) (h := ⟨op, [], some (.dispatch max), none⟩) max hi rfl
        hw hp hf
        free hl ‹_›
      have := a.one.then (walk_dispatch hi (k.act a))
      simp only [hl, hq] at this ⊢
      exact this
  · refine chain rfl _ fun h1 h2 => ?_
    unfold startContext
    split
    · exact own rfl rfl (by simp [invalid]) (.inr (.inr ⟨rfl, h1, h2⟩))
    · exact (Act.startContext (h := ⟨op, [], _, _⟩) hi rfl hw hp hf h1 h2 free hl (by simp_all)).one
  iterate 2
    · refine chain rfl _ fun h1 h2 => ?_
      unfold startCall
      split
      · exact own rfl rfl (by simp [invalid]) (.inr (.inr ⟨rfl, h1, h2⟩))
      split
      · exact own rfl rfl (by simp [invalid]) (.inr (.inr ⟨rfl, h1, h2⟩))
      · exact (Act.startCall (h := ⟨op, [], _, _⟩) hi (by simp) hw hp hf h1 h2
          (by simpa [Free] using free) hl (by simp_all) ‹_›).one
  · exact chain rfl _ fun h1 h2 => (Act.startSample (h := ⟨op, [], _, _⟩) hi rfl hw hp hf h1 h2 free
      hl hu).one

/-! ### Ending one -/

theorem writeLast_op {op' : Op} (op : Nat) (items : List Item) (r : Reply) (landed : Bool) :
    ({ s with op := op' } : State).writeLast op items r landed = s.writeLast op items r landed :=
  rfl

theorem walk_contextEnded (k : Sound s) {op : Nat} {how : ContextEnd}
    (hi : i = .contextEnded op how) : Acts i 2 0 s none (s.contextEnded op how) none := by
  unfold contextEnded
  split
  swap
  · exact Acts.refl.weaken (by omega) (by omega)
  rename_i running cut ho
  split
  swap
  · exact Acts.refl.weaken (by omega) (by omega)
  rename_i hr
  subst hr
  obtain ⟨hp, hd⟩ := k.working (.inl ho)
  have hu : s.samples = [] ∧ s.landed = none := by
    have h1 := k.samples
    have h2 := k.landed
    cases hl : s.landed <;> simp_all
  have why : (∃ how, i = .contextEnded running how ∧ s.op = .context running cut) ∨
      (∃ reply text, i = .modelEnded running reply text ∧ s.op = .call running cut) ∨
      i = .drop running := .inl ⟨how, hi, ho⟩
  have start := fun ms h => (Act.chainEnded (i := i) ms why (.inl ho) hd
    ⟨h, by simp [hi]⟩).one
  have told : ∀ r : Reply, r.plain = true → (r = .ok .completed → how = .same) →
      ({ s with op := .none } : State).Judges none r →
      Acts i 2 0 s none (s.endOp running r) none := by
    intro r hr hh hj
    rw [endOp_of hd]
    exact (start [] (by simp)).trans (walk_judged hr (.inr (by rw [hi]; rfl))
      (fun _ => by simp [hp])
      (fun h => .context (hh h ▸ hi)) hj)
  unfold endChain
  split
  · exact told _ rfl (by simp) (.inl ⟨‹_›, rfl⟩)
  rename_i hf
  simp only [Bool.not_eq_true] at hf
  split
  · exact told _ rfl (by simp) (.inr ⟨hf, .inl ⟨_, ‹_›, rfl, rfl⟩⟩)
  split
  · rename_i hs hx
    rw [← report_op (op' := .none) hx]
    exact (start [] (by simp)).trans
      (walk_report (k.act (.chainEnded (i := i) [] why (.inl ho) hd (by simp [hi])))
        (by rw [hi]; rfl) hp hf hs rfl hx
          (by simp) (.inl rfl))
  rename_i hs hx
  have own : ∀ r : Reply, r.plain = true → (r = .ok .completed → how = .same) →
      r.isOwn = true → Acts i 2 0 s none (s.endOp running r) none := fun r hr hh hr' =>
    told r hr hh (.inr ⟨hf, .inr ⟨hr', .inr (.inr ⟨rfl, hs, by simpa using hx, rfl⟩)⟩⟩)
  split
  · exact own _ rfl (fun _ => rfl) rfl
  · rename_i messages
    have a := start messages fun m hm => .inl ⟨messages, hi, hm⟩
    refine Acts.trans (n' := 0) (m' := 0) a ?_
    have := walk_checkpoint (i := i) (q := none) (b := none) (op := running) (ms := messages)
      (s := { s with op := .none }) hp hf rfl hd hu.1 hu.2
        (k.awake (by simp [ho, Op.ticket]) hd) (.inl ⟨rfl, hs, by simpa using hx⟩)
        (.inr (by rw [hi]; rfl)) (.inr hi)
    refine cast ?_ this
    congr 1
  · exact own _ rfl (by simp) rfl

/-- What `removeSample` leaves. -/
theorem removeSample_snd (op : Nat) :
    (s.removeSample op).2 = { s with samples := s.samples.filter (·.op ≠ op) } := rfl

/-- What `removeSample` finds is in the list, under that ticket. -/
theorem found_some (op : Nat) (samples : List Sample) (found : Option Sample) {x : Sample}
    (h : samples.foldl (fun found x => if x.op = op then some x else found) found = some x) :
    x ∈ samples ∧ x.op = op ∨ found = some x := by
  induction samples generalizing found with
  | nil => exact .inr h
  | cons y ys ih =>
    rcases ih _ h with h | h
    · exact .inl ⟨by simp [h.1], h.2⟩
    · by_cases hy : y.op = op
      · simp only [hy, ite_true, Option.some.injEq] at h
        subst h
        exact .inl ⟨by simp, hy⟩
      · exact .inr (by simpa [hy] using h)

theorem walk_sampleEnded (k : Sound s) (p : Apart s) {op : Nat} {reply : Option Msg} {text : Bool}
    (hi : i = .modelEnded op reply text) : Acts i 3 0 s none (s.sampleEnded op reply) none := by
  have hu := k.uncut
  unfold sampleEnded
  split
  · exact Acts.refl.weaken (by omega) (by omega)
  rename_i hs
  simp only [Decidable.not_not] at hs
  rcases hr : s.removeSample op with ⟨found, t⟩
  obtain rfl : { s with samples := s.samples.filter (·.op ≠ op) } = t := by
    rw [← removeSample_snd, hr]
  cases found with
  | none =>
    have : (s.removeSample op).1.isSome = false := by rw [hr]; rfl
    simp only [removeSample, found_isSome, Option.isSome_none, Bool.false_or,
      List.any_eq_false, decide_eq_true_eq] at this
    simp only [isSampling] at hs
    split at hs
    · rename_i x hx
      exact absurd (by simpa using List.find?_some hx) (this x (List.mem_of_find?_eq_some hx))
    · simp at hs
  | some x =>
  obtain ⟨hx1, hx2⟩ : x ∈ s.samples ∧ x.op = op := by
    have := found_some op s.samples none (x := x) (congrArg Prod.fst hr)
    simpa using this
  have he : x.ended = false := by
    simp only [isSampling] at hs
    split at hs
    · rename_i y hy
      have h1 := List.mem_of_find?_eq_some hy
      have h2 : y.op = op := by simpa using List.find?_some hy
      have := List.inj_on_of_nodup_map p.samplesDistinct h1 hx1 (h2.trans hx2.symm)
      simpa [← this] using hs
    · simp at hs
  subst hx2
  have hp := k.sampling (List.ne_nil_of_mem hx1)
  have ho := k.samples (List.ne_nil_of_mem hx1)
  have hl : s.landed = none := by
    have := k.landed
    cases hl : s.landed
    · rfl
    · exact absurd (this (by simp [hl])).2 (List.ne_nil_of_mem hx1)
  have hd : i.reports = true := by rw [hi]; rfl
  have act := Act.takeSample (i := i) ⟨_, _, hi⟩ hx1 he
  have a := act.one
  have told : ∀ r : Reply, r.plain = true → r ≠ .ok .completed →
      ({ s with samples := s.samples.filter (·.op ≠ x.op) } : State).Judges none r →
      Acts i 3 0 s none
      (({ s with samples := s.samples.filter (·.op ≠ x.op) } : State).tell x.op r) none :=
    fun r hr hn hj => (a.trans (walk_judged hr (.inr (by rw [hi]; rfl)) (fun _ => by simp [hp])
      (absurd · hn) hj)).weaken (by omega) (by omega)
  have k' := k.act act
  simp only
  split
  · exact told _ rfl (by simp) (.inl ⟨‹_›, rfl⟩)
  rename_i hf
  simp only [Bool.not_eq_true] at hf
  split
  · exact told _ rfl (by simp) (.inr ⟨hf, .inl ⟨_, ‹_›, rfl, rfl⟩⟩)
  rename_i hst
  have hf : s.failed = false := hf
  have hst : s.stop = none := hst
  split
  · rename_i n hn
    unfold sampleInterrupted
    split
    · rename_i hi
      have hsome : s.interrupt.isSome := by
        cases h : s.interrupt <;> simp [h] at hi ⊢
      refine (a.trans (walk_report k' hd hp hf hst ?_ hsome (by simp)
        (.inr (hn.trans hi.symm)))).weaken
        (by omega) (by omega)
      exact p.cutter (by simp [canBeInterrupted, hst, hf, hp]) x hx1 n hn hi
    split
    · rename_i ho
      exact (a.trans (Act.tellAlso
        (s := { s with samples := s.samples.filter (·.op ≠ x.op) })
        (h := ⟨x.op, [], none, x.by_⟩) hd hp hf hst ho (.inr hn)).one).weaken
        (by omega) (by omega)
    · rename_i h1 h2
      exact (a.trans (Act.tellLate
        (s := { s with samples := s.samples.filter (·.op ≠ x.op) })
        (h := ⟨x.op, [], none, x.by_⟩) hd hp hf hst hn h1 h2).one).weaken
        (by omega) (by omega)
  rename_i hb
  obtain ⟨-, h1, h2⟩ := hu (by simp [canBeInterrupted, hst, hf, hp]) x hx1 he hb
  have own : ({ s with samples := s.samples.filter (·.op ≠ x.op) } : State).stop = none ∧
      s.interrupt = none ∧ s.op = .none := ⟨hst, by assumption, by assumption⟩
  split
  · exact told _ rfl (by simp [invalid]) (.inr ⟨hf, .inr ⟨rfl, .inr (.inr ⟨rfl, own⟩)⟩⟩)
  split
  · exact told _ rfl (by simp [invalid]) (.inr ⟨hf, .inr ⟨rfl, .inr (.inr ⟨rfl, own⟩)⟩⟩)
  · exact a.trans (Act.recordSample
      (s := { s with samples := s.samples.filter (·.op ≠ x.op) }) (h := ⟨x.op, [], none, _⟩)
      (by rw [hi]; rfl) (k.awake_sampling (List.ne_nil_of_mem hx1)) hp hf
      hst h2 hl h1 ⟨⟨(p.samples x hx1).1, fun w hw e => (p.pending w hw).2 x hx1 e.symm,
        by simp⟩, rfl, _, _, hi⟩).one

theorem walk_modelEnded (k : Sound s) (p : Apart s) {op : Nat} {reply : Option Msg} {text : Bool}
    (hi : i = .modelEnded op reply text) :
    Acts i 3 0 s none (s.modelEnded op reply text) none := by
  unfold modelEnded
  split
  swap
  · exact walk_sampleEnded k p hi
  rename_i running cut ho
  split
  swap
  · exact walk_sampleEnded k p hi
  rename_i hr
  subst hr
  obtain ⟨hp, hd⟩ := k.working (.inr ho)
  have hu : s.samples = [] ∧ s.landed = none := by
    have h1 := k.samples
    have h2 := k.landed
    cases hl : s.landed <;> simp_all
  have why : (∃ how, i = .contextEnded running how ∧ s.op = .context running cut) ∨
      (∃ reply text, i = .modelEnded running reply text ∧ s.op = .call running cut) ∨
      i = .drop running := .inr (.inl ⟨reply, text, hi, ho⟩)
  have mine : (∀ m ∈ reply.toList, (∃ ms, i = .contextEnded running (.replace ms) ∧ m ∈ ms) ∨
      ∃ text, i = .modelEnded running (some m) text) ∧
      ∀ m text, i = .modelEnded running (some m) text → m ∈ reply.toList := by
    subst hi; simp
  have act := Act.chainEnded (i := i) reply.toList why (.inr ho) hd mine
  have start := act.one.weaken (n' := 3) (m' := 0) (by omega) (by omega)
  have told : ∀ r : Reply, r.plain = true → r ≠ .ok .completed →
      ({ s with op := .none } : State).Judges none r →
      Acts i 3 0 s none (s.endOp running r) none := by
    intro r hr hn hj
    rw [endOp_of hd]
    exact start.trans (walk_judged hr (.inr (by rw [hi]; rfl))
      (fun _ => by simp [hp]) (absurd · hn) hj)
  unfold endChain
  split
  · exact told _ rfl (by simp) (.inl ⟨‹_›, rfl⟩)
  rename_i hf
  simp only [Bool.not_eq_true] at hf
  split
  · exact told _ rfl (by simp) (.inr ⟨hf, .inl ⟨_, ‹_›, rfl, rfl⟩⟩)
  split
  · rename_i hs hx
    rw [← report_op (op' := .none) hx]
    exact start.trans
      (walk_report (k.act act)
        (by rw [hi]; rfl) hp hf hs rfl hx
        (fun _ => ⟨k.chain _ _ (.inr ho), k.turn _ _ ho⟩) (.inl rfl))
  rename_i hs hx
  have own : ∀ r : Reply, r.plain = true → r ≠ .ok .completed → r.isOwn = true →
      Acts i 3 0 s none (s.endOp running r) none := fun r hr hn hr' =>
    told r hr hn (.inr ⟨hf, .inr ⟨hr', .inr (.inr ⟨rfl, hs, by simpa using hx, rfl⟩)⟩⟩)
  unfold replied
  split
  · exact own _ rfl (by simp [invalid]) rfl
  split
  · exact own _ rfl (by simp [invalid]) rfl
  · rename_i m _ after hm
    refine Acts.trans (n' := 0) (m' := 0) start ?_
    rw [← writeLast_op (op' := .none)]
    exact (Act.writeLast (s := { s with op := .none }) (h := ⟨running, [m], none, none⟩)
      (.inr (by rw [hi]; rfl))
      (k.awake (by simp [ho, Op.ticket]) hd) (.inl ⟨hs, by simpa using hx⟩) hp hf rfl hu.1 hu.2
      (.reply hi (by simp) hm)).one

/-! ### Dropping one -/

theorem removeSample_none {op : Nat} (hn : ∀ x ∈ s.samples, x.op ≠ op) : s.removeSample op =
    (none, s) := by
  have h1 : (s.removeSample op).1.isSome = false := by
    simp only [removeSample, found_isSome]; simpa using hn
  have h2 : (s.removeSample op).2 = s := by
    rw [removeSample_snd, List.filter_eq_self.mpr (by simpa using hn)]
  exact Prod.ext (by simpa using h1) h2

/-- Take `op` from where it waits. -/
theorem walk_dropWaiting {op : Nat} (hi : i = .drop op ∨ i = .returned) :
    Acts i 3 0 s none (s.dropWaiting op).2
      (if (s.dropWaiting op).1 then some ⟨op, [], none, none⟩ else none) := by
  by_cases h1 : ∃ x ∈ s.samples, x.op = op
  · have : (s.removeSample op).1.isSome = true := by
      simp only [removeSample, found_isSome]; simpa using h1
    have he : s.dropWaiting op = (true, { s with samples := s.samples.filter (·.op ≠ op) }) := by
      simp only [dropWaiting, this, ite_true]; rfl
    rw [he]
    exact (Act.dropSample hi h1).one.weaken (by omega) (by omega)
  have h1 : ∀ x ∈ s.samples, x.op ≠ op := by simpa using h1
  by_cases h2 : op ∈ s.telling
  · have he : s.dropWaiting op = (true, { s with telling := St.without s.telling op }) := by
      simp only [dropWaiting, removeSample_none h1, h2, ite_true]; rfl
    rw [he]
    exact (Act.dropTold hi h2).one.weaken (by omega) (by omega)
  · rw [dropWaiting_eq h1 h2]
    exact (Act.dropWaiting hi h1 h2).one

theorem walk_wakeIfNoneWaits : Acts i 0 0 s none s.wakeIfNoneWaits none := by
  unfold wakeIfNoneWaits
  split
  · exact Act.wake.one
  · exact .refl

theorem walk_dropOp (k : Sound s) {op : Nat} (hi : i = .drop op) :
    Acts i 6 0 s none (s.dropOp op) none := by
  have a := walk_dropWaiting (s := s) (i := i) (.inl hi)
  have k' := k.acts a
  unfold dropOp
  rcases hw : s.dropWaiting op with ⟨found, t⟩
  rw [hw] at a k'
  simp only at a k' ⊢
  cases found
  swap
  · have b : Acts i 0 0 t (some ⟨op, [], none, none⟩) (t.tell op (.error .dropped)) none :=
      walk_dropped (by rw [hi]; rfl)
    exact ((a.trans b).trans walk_wakeIfNoneWaits).weaken (by omega) (by omega)
  simp only [Bool.false_eq_true, ite_false] at a ⊢
  have stay := a.weaken (n' := 6) (m' := 0) (by omega) (by omega)
  have chain : ∀ cut, (t.op = .context op cut ∨ t.op = .call op cut) →
      Acts i 6 0 s none (t.endOp op (.error .dropped)) none := by
    intro cut ho
    obtain ⟨-, hd⟩ := k'.working ho
    rw [endOp_of hd]
    have b := (Act.chainEnded [] (.inr (.inr hi)) ho hd (by simp [hi])).one
    exact ((a.trans b).trans (walk_dropped (by rw [hi]; rfl))).weaken
      (by omega) (by omega)
  by_cases hr : op ∈ t.roused
  · rw [ite_eq_left hr]
    exact ((a.trans (Act.dropRoused hi hr).one).trans walk_wakeIfNoneWaits).weaken
      (by omega) (by omega)
  rw [ite_eq_right hr]
  split
  · rename_i ho
    split
    · rename_i hr; subst hr; exact chain _ (.inl ho)
    · exact stay
  · rename_i ho
    split
    · rename_i hr; subst hr; exact chain _ (.inr ho)
    · exact stay
  · rename_i running max ho
    split
    · rename_i hc
      obtain ⟨rfl, hd⟩ := hc
      exact (((a.trans (Act.dropRunning hi (.inl ⟨max, ho⟩) (by simpa using hd)).one).trans
        (walk_dropped (by rw [hi]; rfl))).trans
        (Act.abortCalls .cancelled (.inr ⟨rfl, rfl⟩)).one).weaken (by omega) (by omega)
    · exact stay
  · rename_i running ho
    split
    · rename_i hc
      obtain ⟨rfl, hd⟩ := hc
      exact ((a.trans (Act.dropRunning hi (.inr ho) (by simpa using hd)).one).trans
        (walk_dropped (by rw [hi]; rfl))).weaken (by omega) (by omega)
    · exact stay
  · split
    · exact (a.trans (Act.dropLanded hi ‹_› ‹_›).one).weaken (by omega) (by omega)
    · exact stay
  · exact stay

end Machine.State
