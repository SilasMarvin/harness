import Machine.Walk.Parts

/-!
# Operations and calls are sequences of actions
-/

namespace Machine.State

open History

variable {i : Input} {n m : Nat} {s s' : State} {h h' : Option Held}
  {q : Option Request}

/-! ### Calls -/

/-- What starting calls leaves as it was. -/
theorem startEach_eq (dispatch max : Nat) (begun ids : List Nat) (running : Nat) (t : State) :
    ∃ calls log, startEach dispatch max begun ids running t =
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
    · exact ih running t

theorem walk_startEach (dispatch max : Nat) (begun ids : List Nat) (running : Nat) {t : State}
    {limit : Nat} (ho : t.op = .dispatch dispatch limit) (hh : t.halted = false)
    (hs : ∀ id ∈ ids, id ∈ t.history.opened) (hd : ids.Nodup)
    (hb : ∀ id ∈ ids, id ∉ begun → id ∉ t.calls.map (·.id)) :
    Acts i 0 0 t none (startEach dispatch max begun ids running t) none := by
  induction ids generalizing running t with
  | nil => exact .refl
  | cons id ids ih =>
    simp only [List.nodup_cons] at hd
    unfold startEach
    split
    · rename_i hc
      refine (Act.startOne ho hh (hs id (by simp)) (hb id (by simp) hc.2)).one.then ?_
      refine ih (running + 1) ho hh (fun x hx => hs x (by simp [hx])) hd.2 ?_
      intro x hx hn
      have := hb x (by simp [hx]) hn
      simp only [say, List.map_append, List.mem_append, List.map_cons, List.map_nil,
        List.mem_singleton, not_or]
      exact ⟨this, fun he => hd.1 (he ▸ hx)⟩
    · exact ih running ho hh (fun x hx => hs x (by simp [hx])) hd.2
        (fun x hx => hb x (by simp [hx]))

theorem report_op {op' : Op} (hi : s.interrupt.isSome) (op : Nat) (text : Bool) :
    ({ s with op := op' } : State).report op text = s.report op text := by
  obtain ⟨x, hx⟩ := Option.isSome_iff_exists.mp hi
  simp [report, hx, enqueue, reportItems]

theorem walk_answerOpen {op max : Nat} {r : Reply} (ho : s.op = .dispatch op max)
    (hc : s.calls = []) (hf : s.failed = false) (hs : s.stop.isSome ∨ s.dropped = true)
    (hr : r ≠ .ok .reported) : Acts i 0 0 s none (s.answerOpen op r) none := by
  unfold answerOpen
  split
  · cases hd : s.dropped
    · rw [endOp_of hd]
      exact (Act.dispatched ho hc hd).one.then (walk_tell hr)
    · simpa [endOp, hd] using (Act.dispatchedUnheard (i := i) ho hc hd (.inr ‹_›)).one
  · exact (Act.answerOpen r ho hc hf hs ‹_› hr).one

theorem walk_endDispatch (k : Sound s) {op max : Nat} (ho : s.op = .dispatch op max)
    (hc : s.calls = []) : Acts i 0 0 s none (s.endDispatch op) none := by
  unfold endDispatch
  split
  · rename_i hf
    cases hd : s.dropped
    · rw [endOp_of hd]
      exact (Act.dispatched ho hc hd).one.then (walk_tell (by simp))
    · simpa [endOp, hd] using (Act.dispatchedUnheard (i := i) ho hc hd (.inl hf)).one
  rename_i hf
  simp only [Bool.not_eq_true] at hf
  split
  · rename_i cause hs
    exact walk_answerOpen ho hc hf (.inl (by simp [hs])) (by simp)
  rename_i hs
  split
  · exact walk_answerOpen ho hc hf (.inr ‹_›) (by simp)
  rename_i hd
  simp only [Bool.not_eq_true] at hd
  have a := (Act.dispatched (i := i) ho hc hd).one
  split
  · rename_i hi
    rw [← report_op (op' := .none) hi]
    refine a.then (walk_report (k.act (.dispatched (i := i) ho hc hd)) ?_ hf hs rfl hi (by simp))
    have := k.phase
    cases hp : s.phase <;> rw [hp] at this <;> simp only [InPhase, idle_iff] at this <;> simp_all
  · rw [endOp_of hd]
    exact a.then (walk_tell (by simp))

theorem walk_dispatch (k : Sound s) (hn : s.history.opened.Nodup) :
    Acts i 0 0 s none s.dispatch none := by
  unfold dispatch
  split
  · rename_i op max ho
    have key : ∀ t, Acts i 0 0 s none t none → t.op = .dispatch op max →
        Acts i 0 0 s none (if t.calls = [] then t.endDispatch op else t) none := by
      intro t a ht
      split
      · exact a.then (walk_endDispatch (k.acts a) ht ‹_›)
      · exact a
    simp only
    split
    · exact key s .refl ho
    · rename_i hh
      obtain ⟨calls, log, he⟩ := startEach_eq op max (s.calls.map (·.id)) s.history.opened
        (s.calls.countP (!·.ended)) s
      refine key _ (walk_startEach op max _ _ _ ho (by simpa using hh) (fun _ h => h) hn
        (fun _ _ h => h)) ?_
      change (startEach op max (s.calls.map (·.id)) s.history.opened (s.calls.countP (!·.ended))
        s).op = _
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

theorem walk_park {op dispatch id : Nat} {ms : List Msg} :
    Acts i 0 0 s (some ⟨op, ms, q⟩) (s.park op dispatch id) none := by
  unfold park
  split
  · exact walk_tell (by simp)
  rename_i hk
  split
  · exact walk_tell (by simp)
  rename_i before call after hr
  obtain ⟨⟨max, ho⟩, hc, hid, he⟩ := runningCall_some hr
  split
  · exact walk_tell (by simp)
  split
  · exact walk_tell (by simp)
  split
  · exact (Act.parkAgain (h := ⟨op, ms, q⟩) (by simpa using hk) ho hc hid he (by simp_all)
      (by simp_all) ‹_›).one
  · exact (Act.park (h := ⟨op, ms, q⟩) (by simpa using hk) ho hc hid he (by simp_all)
      (by simp_all) (by simp_all)).one

theorem walk_unpark {op dispatch id : Nat} {ms : List Msg} :
    Acts i 0 0 s (some ⟨op, ms, q⟩) (s.unpark op dispatch id) none := by
  unfold unpark
  split
  · exact walk_tell (by simp)
  rename_i before call after hr
  obtain ⟨⟨max, ho⟩, hc, hid, he⟩ := runningCall_some hr
  split
  · exact walk_tell (by simp)
  split
  · exact (Act.unpark (h := ⟨op, ms, q⟩) ho hc hid he (by simp_all) ‹_›).one
  · exact walk_tell (by simp)

/-! ### Beginning an operation -/

theorem walk_checkpoint {op : Nat} {ms : List Msg} (hp : s.phase = .running)
    (hf : s.failed = false) (ho : s.op = .none) (hd : s.dropped = false) (hs : s.samples = [])
    (hl : s.landed = none) (hr : s.stop = none ∨ q.isSome) :
    Acts i 0 0 s (some ⟨op, ms, q⟩) (s.checkpoint op ms) none := by
  unfold checkpoint
  split
  · rw [endOp_idle ho hd]
    exact walk_tell (by simp [invalid])
  · exact (Act.writeLast (h := ⟨op, ms, q⟩) (by simpa using hr) hp hf ho hs hl
      (.checkpoint ‹_›)).one

theorem walk_begin (k : Good s) {op : Nat} {request : Request} {dropped : Bool}
    (hp : s.phase = .running) (hl : s.landed = none) (free : s.Free request) :
    Acts i 0 0 s (some (Pending.held ⟨op, request, dropped⟩)) (s.begin op request) none := by
  have he : ({ s with landed := none } : State) = s := by cases s; simp_all
  have ho := free.1
  have hd := k.sound.undropped ho
  unfold begin
  simp only [he]
  split
  · exact walk_tell (by simp)
  rename_i hf
  simp only [Bool.not_eq_true] at hf
  have chain : ∀ start : State → State,
      (s.stop = none → s.interrupt = none →
        Acts i 0 0 s (some ⟨op, [], some request⟩) (start s) none) →
      Acts i 0 0 s (some ⟨op, [], some request⟩) (s.startChain op start) none := by
    intro start hstart
    unfold startChain
    split
    · exact walk_tell (by simp)
    split
    · exact walk_report k.sound hp hf ‹_› ho ‹_› (by simp)
    · exact hstart ‹_› (by simp_all)
  split
  · rename_i messages
    have hs : s.samples = [] := by simpa using free.2
    unfold push
    split
    · exact walk_tell (by simp)
    split
    · exact walk_tell (by simp)
    · exact (Act.writeLast (h := ⟨op, messages, _⟩) (.inr ⟨rfl, rfl⟩) hp hf ho hs hl
        (.push ‹_› ‹_›)).one
  · exact walk_checkpoint hp hf ho hd (by simpa using free.2) hl (.inr rfl)
  · rename_i max
    split
    · exact walk_tell (by simp)
    · have a := Act.startDispatch (i := i) (h := ⟨op, [], some (.dispatch max)⟩) max rfl hp hf free
        hl ‹_›
      have := a.one.then (walk_dispatch (k.sound.act a) k.distinct)
      simp only [hl] at this ⊢
      exact this
  · refine chain _ fun h1 h2 => ?_
    unfold startContext
    split
    · exact walk_tell (by simp [invalid])
    · exact (Act.startContext (h := ⟨op, [], _⟩) rfl hp hf h1 h2 free hl (by simp_all)).one
  · refine chain _ fun h1 h2 => ?_
    unfold startCall
    split
    · exact walk_tell (by simp [invalid])
    split
    · exact walk_tell (by simp [invalid])
    · exact (Act.startCall (h := ⟨op, [], _⟩) rfl hp hf h1 h2 free hl (by simp_all) ‹_›).one
  · exact chain _ fun h1 h2 => (Act.startSample (h := ⟨op, [], _⟩) rfl hp hf h1 h2 free hl).one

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
  have start := fun ms h => (Act.chainEnded (i := i) ms (.inl ho) hd h).one
  have told : ∀ r, r ≠ .ok .reported → Acts i 2 0 s none (s.endOp running r) none := by
    intro r hr
    rw [endOp_of hd]
    exact (start [] (by simp)).trans (walk_tell hr)
  unfold endChain
  split
  · exact told _ (by simp)
  rename_i hf
  simp only [Bool.not_eq_true] at hf
  split
  · exact told _ (by simp)
  split
  · rename_i hs hx
    rw [← report_op (op' := .none) hx]
    exact (start [] (by simp)).trans
      (walk_report (k.act (.chainEnded (i := i) [] (.inl ho) hd (by simp))) hp hf hs rfl hx
          (by simp))
  split
  · exact told _ (by simp)
  · rename_i messages
    have a := start messages fun m hm => .inl ⟨messages, hi, hm⟩
    refine Acts.trans (n' := 0) (m' := 0) a ?_
    have := walk_checkpoint (i := i) (q := none) (op := running) (ms := messages)
      (s := { s with op := .none }) hp hf rfl hd hu.1 hu.2 (.inl ‹_›)
    refine cast ?_ this
    congr 1
  · exact told _ (by simp)

/-- What `removeSample` leaves. -/
theorem removeSample_snd (op : Nat) :
    (s.removeSample op).2 = { s with samples := s.samples.filter (·.op ≠ op) } := rfl

theorem walk_sampleEnded (k : Sound s) {op : Nat} {reply : Option Msg} {text : Bool}
    (hi : i = .modelEnded op reply text) : Acts i 3 0 s none (s.sampleEnded op reply) none := by
  unfold sampleEnded
  split
  · exact Acts.refl.weaken (by omega) (by omega)
  rename_i hs
  simp only [Decidable.not_not, isSampling] at hs
  split at hs
  swap
  · simp at hs
  rename_i x hx
  have hx1 : x ∈ s.samples := List.mem_of_find?_eq_some hx
  have hx2 : x.op = op := by simpa using List.find?_some hx
  subst hx2
  have hp := k.sampling (List.ne_nil_of_mem hx1)
  have ho := k.samples (List.ne_nil_of_mem hx1)
  have hl : s.landed = none := by
    have := k.landed
    cases hl : s.landed
    · rfl
    · exact absurd (this (by simp [hl])).2 (List.ne_nil_of_mem hx1)
  have act := Act.takeSample (i := i) reply.toList hx1 (by simpa using hs)
    (fun m hm => ⟨text, by simp at hm; simp [hi, hm]⟩)
  have a := act.one
  have told : ∀ r, r ≠ .ok .reported → Acts i 3 0 s none
      (({ s with samples := s.samples.filter (·.op ≠ x.op) } : State).tell x.op r) none :=
    fun r hr => (a.trans (walk_tell hr)).weaken (by omega) (by omega)
  have k' := k.act act
  rcases hr : s.removeSample x.op with ⟨found, t⟩
  obtain rfl : { s with samples := s.samples.filter (·.op ≠ x.op) } = t := by
    rw [← removeSample_snd, hr]
  simp only
  split
  · exact told _ (by simp)
  rename_i hf
  simp only [Bool.not_eq_true] at hf
  split
  · exact told _ (by simp)
  rename_i hst
  split
  · exact (a.trans (Act.tellSample
      (s := { s with samples := s.samples.filter (·.op ≠ x.op) }) (h := ⟨x.op, reply.toList, none⟩)
      hp hf
          hst ‹_›).one).weaken
      (by omega) (by omega)
  rename_i hor
  have ho : s.op = .none := ho.resolve_right hor
  split
  · exact (a.trans (walk_report k' hp hf hst ho ‹_› (by simp))).weaken (by omega) (by omega)
  rename_i hin
  split
  · exact told _ (by simp)
  rename_i hcut
  split
  · exact told _ (by simp)
  split
  · exact told _ (by simp [invalid])
  · simp only [Bool.not_eq_true] at hcut
    rw [hcut]
    exact a.trans (Act.recordSample
      (s := { s with samples := s.samples.filter (·.op ≠ x.op) }) (h := ⟨x.op, _, none⟩) hp hf hst
      ho hl
          (by simpa using hin)).one

theorem walk_modelEnded (k : Sound s) {op : Nat} {reply : Option Msg} {text : Bool}
    (hi : i = .modelEnded op reply text) :
    Acts i 3 0 s none (s.modelEnded op reply text) none := by
  unfold modelEnded
  split
  swap
  · exact walk_sampleEnded k hi
  rename_i running cut ho
  split
  swap
  · exact walk_sampleEnded k hi
  rename_i hr
  subst hr
  obtain ⟨hp, hd⟩ := k.working (.inr ho)
  have hu : s.samples = [] ∧ s.landed = none := by
    have h1 := k.samples
    have h2 := k.landed
    cases hl : s.landed <;> simp_all
  have start := fun ms h => ((Act.chainEnded (i := i) ms (.inr ho) hd h).one).weaken
    (n' := 3) (m' := 0) (by omega) (by omega)
  have told : ∀ r, r ≠ .ok .reported → Acts i 3 0 s none (s.endOp running r) none := by
    intro r hr
    rw [endOp_of hd]
    exact (start [] (by simp)).trans (walk_tell hr)
  unfold endChain
  split
  · exact told _ (by simp)
  rename_i hf
  simp only [Bool.not_eq_true] at hf
  split
  · exact told _ (by simp)
  split
  · rename_i hs hx
    rw [← report_op (op' := .none) hx]
    exact (start [] (by simp)).trans
      (walk_report (k.act (.chainEnded (i := i) [] (.inr ho) hd (by simp))) hp hf hs rfl hx
        (fun _ => ⟨k.chain _ _ (.inr ho), k.turn _ _ ho⟩))
  unfold replied
  split
  · exact told _ (by simp)
  split
  · exact told _ (by simp [invalid])
  · rename_i m _ after hm
    refine Acts.trans (n' := 0) (m' := 0)
      (start [m] fun x hx => .inr ⟨text, by simp at hx; simp [hi, hx]⟩) ?_
    rw [← writeLast_op (op' := .none)]
    exact (Act.writeLast (s := { s with op := .none }) (h := ⟨running, [m], none⟩) (.inl ‹_›)
      hp hf rfl
        hu.1 hu.2
        (.reply (by simp) hm)).one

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
      (if (s.dropWaiting op).1 then some ⟨op, [], none⟩ else none) := by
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
    exact (Act.dropTold h2).one.weaken (by omega) (by omega)
  · rw [dropWaiting_eq h1 h2]
    exact (Act.dropWaiting h1 h2).one

theorem walk_dropOp (k : Sound s) {op : Nat} (hi : i = .drop op ∨ i = .returned) :
    Acts i 6 0 s none (s.dropOp op) none := by
  have a := walk_dropWaiting (s := s) hi
  have k' := k.acts a
  unfold dropOp
  rcases hw : s.dropWaiting op with ⟨found, t⟩
  rw [hw] at a k'
  simp only at a k' ⊢
  cases found
  swap
  · exact (a.trans (walk_tell (by simp))).weaken (by omega) (by omega)
  simp only [Bool.false_eq_true, ite_false] at a ⊢
  have stay := a.weaken (n' := 6) (m' := 0) (by omega) (by omega)
  have chain : ∀ cut, (t.op = .context op cut ∨ t.op = .call op cut) →
      Acts i 6 0 s none (t.endOp op (.error .dropped)) none := by
    intro cut ho
    obtain ⟨-, hd⟩ := k'.working ho
    rw [endOp_of hd]
    exact ((a.trans (Act.chainEnded [] ho hd (by simp)).one).trans (walk_tell (by simp))).weaken
      (by omega) (by omega)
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
      exact (((a.trans (Act.dropRunning (.inl ⟨max, ho⟩) (by simpa using hd)).one).trans
        (walk_tell (by simp))).trans (Act.abortCalls .cancelled).one).weaken (by omega) (by omega)
    · exact stay
  · rename_i running ho
    split
    · rename_i hc
      obtain ⟨rfl, hd⟩ := hc
      exact ((a.trans (Act.dropRunning (.inr ho) (by simpa using hd)).one).trans
        (walk_tell (by simp))).weaken (by omega) (by omega)
    · exact stay
  · split
    · exact (a.trans (Act.dropLanded ‹_› ‹_›).one).weaken (by omega) (by omega)
    · exact stay
  · exact stay

end Machine.State
