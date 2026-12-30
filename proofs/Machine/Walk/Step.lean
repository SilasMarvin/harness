import Machine.Walk.Ops

/-!
# A step is a sequence of actions
-/

namespace Machine.State

open History

variable {i : Input} {n m : Nat} {s s' : State} {h h' : Option Held}
  {q : Option Request}

/-! ### Starting -/

theorem walk_spawn {op : Nat} {seed : List Msg} (hi : i = .spawn op seed) :
    Acts i 0 0 s (some ⟨op, seed, q⟩) (s.spawn op seed) none := by
  unfold spawn
  split
  · exact walk_tell (by simp)
  split
  · exact walk_tell (by simp)
  split
  · exact walk_tell (by simp)
  · exact (Act.spawn (h := ⟨op, seed, q⟩) hi (by simp_all) ‹_› ‹_›).one

/-- The calls that a resume may recover. -/
def resuming (s : State) (journal : List Entry) : Nat :=
  match replay journal with
  | .ok history => if s.phase = .new then history.opened.length else 0
  | .error _ => 0

theorem walk_startResume {op : Nat} {journal : List Entry} {seed : List Msg}
    (hi : i = .resume op journal seed) (hl : .input i ∈ s.log) :
    Acts i 0 (s.resuming journal) s (some ⟨op, seed, q⟩) (s.startResume op journal seed) none := by
  have told : ∀ r, r ≠ .ok .reported →
      Acts i 0 (s.resuming journal) s (some ⟨op, seed, q⟩) (s.tell op r) none :=
    fun r hr => (walk_tell hr).weaken (by omega) (by omega)
  unfold startResume
  split
  · exact told _ (by simp)
  rename_i hp
  simp only [Decidable.not_not] at hp
  split
  · exact told _ (by simp)
  split
  · exact told _ (by simp)
  · rename_i history r hr
    have : s.resuming journal = history.opened.length := by
      simp [resuming, planResume_replay hr, hp]
    rw [this]
    exact (Act.resume (h := ⟨op, seed, q⟩) hi hl hp ‹_› hr).one

theorem walk_recovered {call : Nat} : Acts i 0 0 s none (s.recovered call) none := by
  unfold recovered
  split
  · exact .refl
  · exact (Act.recovered call ‹_›).one

theorem walk_finishResume : Acts i 0 0 s none s.finishResume none := by
  unfold finishResume
  split
  · exact .refl
  split
  · exact .refl
  · exact (Act.resumeWrite ‹_› (by simp_all)).one

theorem walk_record {op : Nat} {ms : List Msg} (hi : i = .record op) :
    Acts i 0 0 s (some ⟨op, ms, q⟩) (s.record op) none := by
  unfold record
  split
  · exact walk_tell (by simp)
  split
  · exact walk_tell (by simp)
  · exact (Act.record (h := ⟨op, ms, q⟩) hi (by grind) (by simp_all)).one

/-! ### Writing -/

theorem unwritten_queue (ws : List Write) (next : Then) :
    ({ s with queue := ws } : State).unwritten next = { s.unwritten next with queue := ws } := by
  simp only [unwritten_eq]

/-- Losing what is queued. -/
theorem walk_loseQueue (hi : i.fails = true ∨ i = .deliver) (ws : List Write) {t : State}
    (hq : t.queue = ws) (hf : t.failed = true) (hw : t.writing = none) :
    ∃ u : State, ws.foldl (fun (s : State) w => s.unwritten w.next) { t with queue := [] } = u ∧
      Acts i 0 0 t none u none ∧ u.queue = [] ∧ u.failed = true ∧ u.writing = none := by
  induction ws generalizing t with
  | nil =>
    have : ({ t with queue := [] } : State) = t := by rw [← hq]
    exact ⟨t, this, .refl, hq, hf, hw⟩
  | cons w ws ih =>
    have a := (Act.lostQueued hi hf hw hq).one
    obtain ⟨u, h1, b, h2⟩ := ih (t := ({ t with queue := ws } : State).unwritten w.next)
      (by simp [unwritten_eq]) (by simp [unwritten_eq, hf]) (by simp [unwritten_eq, hw])
    refine ⟨u, ?_, a.then b, h2⟩
    rw [← h1, List.foldl_cons]
    simp only [unwritten_queue]

theorem walk_loseRest (hi : i.fails = true ∨ i = .deliver) (hf : s.failed = true)
    (hw : s.writing = none) :
    Acts i 2 0 s none s.loseRest none := by
  obtain ⟨t, he, a, h1, h2, h3⟩ := walk_loseQueue hi s.queue rfl hf hw
  unfold loseRest
  rw [he]
  have b := ((a.then (walk_abort .cancelled)).then Act.forgetInterrupts.one).then
    (Act.endWaits .journal).one
  have keep : ((((t.abort .cancelled).forgetInterrupts).endWaits .journal).queue = [] ∧
      (((t.abort .cancelled).forgetInterrupts).endWaits .journal).failed = true ∧
      (((t.abort .cancelled).forgetInterrupts).endWaits .journal).writing = none) := by
    simp only [abort, abortSamples, abortOp, abortCalls, sayAll, forgetInterrupts, forgetInterrupt,
      endWaits]
    cases t.op <;> exact ⟨h1, h2, h3⟩
  simp only
  split
  · exact b.trans (Act.finishAgain ‹_› keep.2.1 keep.2.2 keep.1).one
  · exact b.weaken (by omega) (by omega)

/-- Losing a write begins with one action, after which no write is in flight. -/
theorem walk_lose {t : State} {next : Then} (l : Lost i s next t) (hw : t.writing = none)
    (hr : ∀ op, next = .spawned op → i ≠ .written .refused) :
    ∃ u n, Act i n 0 s none u none ∧ n ≤ 1 ∧ u.writing = none ∧
      Acts i 2 0 u none (t.lose next) none := by
  have hi : i.fails = true ∨ i = .deliver := by
    cases l with
    | journal h => rcases h with rfl | rfl <;> exact .inl rfl
    | illegal h => exact .inr h
  have rest : ∀ u, Act i 0 0 s none u none → u.failed = true → u.writing = none →
      ∃ v n, Act i n 0 s none v none ∧ n ≤ 1 ∧ v.writing = none ∧
        Acts i 2 0 v none u.loseRest none :=
    fun u a h1 h2 => ⟨u, 0, a, by omega, h2, walk_loseRest hi h1 h2⟩
  have whole : ∀ u n, Act i n 0 s none u none → n ≤ 1 → u.writing = none →
      ∃ v n, Act i n 0 s none v none ∧ n ≤ 1 ∧ v.writing = none ∧ Acts i 2 0 v none u none :=
    fun u n a h1 h2 => ⟨u, n, a, h1, h2, Acts.refl.weaken (by omega) (by omega)⟩
  unfold lose
  split
  · exact whole _ _ (.finishLost l) (by omega) hw
  · exact whole _ _ (.resumeLost l) (by omega) hw
  · exact rest _ (Act.spawnLost (t := t) l (hr _ rfl)) rfl hw
  · rename_i h1 h2 h3
    refine rest _ (.lost l ?_ ?_) (by simp [unwritten_eq]) (by simp [unwritten_eq, hw])
    · cases next <;> simp_all [Then.isStart]
    · simpa using h1

theorem walk_writeNext : Acts .deliver 3 0 s none s.writeNext.2 none := by
  unfold writeNext
  split
  · exact Acts.refl.weaken (by omega) (by omega)
  rename_i hw
  simp only [Bool.not_eq_true, Option.isSome_eq_false_iff, Option.isNone_iff_eq_none] at hw
  split
  · exact Acts.refl.weaken (by omega) (by omega)
  rename_i w queue hq
  split
  · exact (Act.write rfl hw hq ‹_›).one.weaken (by omega) (by omega)
  · obtain ⟨u, n, a, hn, -, b⟩ := walk_lose (.illegal rfl hw hq ‹_›) (by exact hw)
      (by simp)
    exact (a.one.trans b).weaken (by omega) (by omega)

/-! ### Beginning what waits -/

theorem startEach_pending (dispatch max : Nat) (begun ids : List Nat) (running : Nat) (t : State)
    (ps : List Pending) : startEach dispatch max begun ids running { t with pending := ps } =
      { startEach dispatch max begun ids running t with pending := ps } := by
  induction ids generalizing running t with
  | nil => rfl
  | cons id ids ih =>
    simp only [startEach]
    split
    · exact ih (running + 1) (({ t with
        calls := t.calls ++ [⟨id, false, false, decide (id ∈ t.history.parked), false, 0⟩] } :
        State).say (.startCall dispatch id))
    · exact ih running t

theorem report_pending (ps : List Pending) (op : Nat) (text : Bool) :
    ({ s with pending := ps } : State).report op text =
      { s.report op text with pending := ps } := by
  simp only [report]
  split <;> rfl

theorem answerOpen_pending (ps : List Pending) (op : Nat) (r : Reply) :
    ({ s with pending := ps } : State).answerOpen op r =
      { s.answerOpen op r with pending := ps } := by
  have : ({ s with pending := ps } : State).answers = s.answers := rfl
  simp only [answerOpen, this]
  split <;> rfl

theorem endDispatch_pending (ps : List Pending) (op : Nat) :
    ({ s with pending := ps } : State).endDispatch op =
      { s.endDispatch op with pending := ps } := by
  simp only [endDispatch, answerOpen_pending, report_pending]
  repeat' split
  all_goals rfl

theorem dispatch_pending (ps : List Pending) :
    ({ s with pending := ps } : State).dispatch = { s.dispatch with pending := ps } := by
  have hh : ({ s with pending := ps } : State).halted = s.halted := rfl
  simp only [dispatch, startCalls, startEach_pending, hh]
  split
  · split
    · split
      · exact endDispatch_pending ps _
      · rfl
    · split
      · exact endDispatch_pending ps _
      · rfl
  · rfl

theorem begin_pending (ps : List Pending) (op : Nat) (request : Request) :
    ({ s with pending := ps } : State).begin op request =
      { s.begin op request with pending := ps } := by
  simp only [begin]
  split
  · rfl
  cases request <;> simp only
  case push => simp only [push]; repeat' split
               all_goals rfl
  case checkpoint => simp only [checkpoint, carryOn]; split <;> rfl
  case dispatch max =>
    split
    · rfl
    · exact dispatch_pending (s := { s with landed := none, op := .dispatch op max }) ps
  all_goals
    simp only [startChain]
    split
    · rfl
    split
    · exact report_pending (s := { s with landed := none }) ps _ _
    · simp only [startContext, startCall, startSample]
      repeat' split
      all_goals rfl

/-- Operations wait only while the policy runs. -/
theorem Sound.waiting (k : Sound s) (h : s.pending ≠ []) : s.phase = .running := by
  have := k.phase
  cases hp : s.phase <;> rw [hp] at this <;> simp only [InPhase, idle_iff] at this <;> simp_all

/-- One pending operation: `p` is the next to look at, `kept` go on waiting, and `ps` follow. -/
theorem walk_beginNext (p : Pending) (ps kept : List Pending) {t : State} (k : Good t)
    (hq : t.pending = kept ++ p :: ps) :
    Acts i 0 0 t none { ({ t with pending := kept } : State).beginNext p with
      pending := (({ t with pending := kept } : State).beginNext p).pending ++ ps } none := by
  have hp : t.phase = .running := k.sound.waiting (by simp [hq])
  unfold beginNext
  split
  · rename_i hc
    obtain ⟨free, hk⟩ := hc
    simp only at hk
    subst hk
    simp only [List.nil_append] at hq
    split
    · rename_i hd
      have a := Act.next (i := i) hq (by simpa using hd) free
      have b := walk_begin (i := i) (op := p.op) (dropped := p.dropped) (k.act a) hp rfl free
      have e := begin_pending (s := { t with landed := none }) ps p.op p.request
      have e' := begin_pending (s := { t with landed := none }) [] p.op p.request
      have e'' : ({ ({ t with pending := [] } : State).begin p.op p.request with
          pending := (({ t with pending := [] } : State).begin p.op p.request).pending ++ ps } :
          State) = ({ t with pending := ps, landed := none } : State).begin p.op p.request :=
        (congrArg (fun s : State => { s with pending := s.pending ++ ps }) e').trans e.symm
      rw [e'']
      exact a.one.then b
    split
    · rename_i hd hf
      simp only [Decidable.not_not] at hd
      have a := Act.nextDropped (i := i) hq hd free (by simpa using hf)
      have b := walk_dispatch (i := i) (k.act a).sound (k.act a).distinct
      have e := dispatch_pending (s := t.abandon p.op) ps
      have e' := dispatch_pending (s := t.abandon p.op) []
      have e'' : ({ (({ t with pending := [] } : State).abandon p.op).dispatch with
          pending := ((({ t with pending := [] } : State).abandon p.op).dispatch).pending ++ ps } :
          State) = (({ t with pending := ps } : State).abandon p.op).dispatch :=
        (congrArg (fun s : State => { s with pending := s.pending ++ ps }) e').trans e.symm
      rw [e'']
      exact a.one.then b
    · rename_i hd hf
      exact (Act.nextForgotten (i := i) hq (by simpa using hd) free (by simpa using hf)).one
  · have : ({ t with pending := kept ++ [p] ++ ps } : State) = t := by
      rw [List.append_assoc, List.singleton_append, ← hq]
    simp only [this]
    exact .refl

/-- The pending operations one by one: `ps` are left to look at, and `kept` go on waiting. -/
theorem walk_begins (ps kept : List Pending) {t : State} (k : Good t)
    (hq : t.pending = kept ++ ps) :
    Acts i 0 0 t none (ps.foldl beginNext { t with pending := kept }) none := by
  induction ps generalizing kept t with
  | nil =>
    have : ({ t with pending := kept } : State) = t := by rw [← List.append_nil kept, ← hq]
    simp only [List.foldl_nil, this]
    exact .refl
  | cons p ps ih =>
    have a := walk_beginNext (i := i) p ps kept k hq
    exact a.then (ih _ (k.acts a) rfl)

theorem walk_advance (k : Good s) : Acts i 2 0 s none s.advance none := by
  have a := walk_finishResume (i := i) (s := s)
  have b := walk_dispatch (i := i) (k.acts a).sound (k.acts a).distinct
  have kb := (k.acts a).acts b
  have c := walk_begins (i := i) s.finishResume.dispatch.pending [] kb (by simp)
  have d := (a.then b).then c
  have kd := k.acts d
  unfold advance
  change Acts i 2 0 s none (let t := s.finishResume.dispatch.beginPending; _) none
  have hd : s.finishResume.dispatch.beginPending =
    s.finishResume.dispatch.pending.foldl beginNext { s.finishResume.dispatch with pending :=
        [] } :=
    rfl
  rw [← hd] at d kd
  generalize s.finishResume.dispatch.beginPending = t at d kd
  simp only
  have e : Acts i 0 0 s none (if ¬ t.isEngaged ∧ t.waitsForInput then t.rest else t) none := by
    split
    · rename_i h
      refine d.then (Act.rest ?_ (by simpa using h.1)).one
      have := kd.sound.phase
      have hw : t.waits ≠ [] := by
        intro hw; simp [waitsForInput, hw] at h
      cases hp : t.phase <;> rw [hp] at this <;> simp only [InPhase, idle_iff] at this <;> simp_all
    · exact d
  generalize (if ¬ t.isEngaged ∧ t.waitsForInput then t.rest else t) = u at e ⊢
  split
  · rename_i h
    exact e.trans (Act.finish h.1 h.2.1 h.2.2).one
  · exact e.weaken (by omega) (by omega)

theorem walk_settle (k : Good s) : Acts .deliver 10 0 s none s.settle none := by
  have a := (walk_advance k).trans walk_writeNext
  have b := a.trans ((walk_advance (k.acts a)).trans walk_writeNext)
  unfold settle
  rcases h : s.advance.writeNext with ⟨written, t⟩
  rw [h] at a b
  simp only
  split
  · exact a.weaken (by omega) (by omega)
  · exact b

/-! ### Inputs -/

theorem walk_stopped {cause : Cause} (hi : i = .stop cause) (hf : s.Fresh i) :
    Acts i 2 0 s none (s.stopped cause) none := by
  unfold stopped
  split
  · exact Acts.refl.weaken (by omega) (by omega)
  rename_i hc
  simp only [not_or, Bool.not_eq_true, Option.isSome_eq_false_iff, Option.isNone_iff_eq_none] at hc
  have a := (((Act.stop hi hf hc.1 hc.2.1 hc.2.2).one.trans (walk_abort cause)).trans
    Act.forgetInterrupts.one).trans (Act.endWaits (.stopped cause)).one
  simp only
  split
  · exact a.weaken (by omega) (by omega)
  · refine (a.trans (Act.stopResume ‹_› ?_).one).weaken (by omega) (by omega)
    simp only [abort, abortSamples, abortOp, abortCalls, sayAll, forgetInterrupts, forgetInterrupt,
      endWaits, say]
    cases s.op <;> rfl

theorem dropOp_alone (op : Nat) (h1 : s.samples = []) (h2 : s.telling = []) (h3 : s.waits = [])
    (h4 : s.pending = []) : s.dropWaiting op = (false, s) := by
  rw [dropWaiting_eq (by simp [h1]) (by simp [h2])]
  cases s
  simp_all

/-- The state in which `returned` drops the operation in progress. -/
def alone (s : State) : State :=
  let s := ({ s with phase := .finishing, landed := none } : State).closeInbox
  ({ s with pending := [], samples := [], telling := [] } : State).sayAll
    ((s.pending.filter (!·.dropped)).map (fun p => .reply p.op (.error .dropped)) ++
      s.samples.map (fun x => .reply x.op (.error .dropped)) ++
      s.telling.map fun op => .reply op (.error .dropped))

theorem returned_drop (k : Sound s) (_ : s.phase = .running) :
    (match s.op with
      | .context op _ | .call op _ | .dispatch op _ | .writing op => s.alone.dropOp op
      | .none | .reporting => s.alone) =
    match s.op with
      | .dispatch _ _ => if s.dropped then s.leave else s.leave.abortCalls .cancelled
      | _ => s.leave := by
  have hk := k.dropped
  cases ho : s.op <;> cases hd : s.dropped <;> simp only [ho, hd] at hk <;> first
    | (exfalso; simp at hk; done)
    | simp [ho, hd, alone, dropOp, dropOp_alone, closeInbox, endWaits, sayAll, leave, endOp, tell,
        say, Op.ticket, abortCalls, Function.comp_def]

theorem returned_eq (k : Sound s) (hp : s.phase = .running) : s.returned =
    ((match s.op with
      | .dispatch _ _ => if s.dropped then s.leave else s.leave.abortCalls .cancelled
      | _ => s.leave).forgetInterrupts).say (.closeChildren (s.stop.getD .parentFinished)) := by
  rw [← returned_drop k hp]
  have hs : ((match s.op with
      | .context op _ | .call op _ | .dispatch op _ | .writing op => s.alone.dropOp op
      | .none | .reporting => s.alone).forgetInterrupts).stop = s.stop := by
    rw [returned_drop k hp]
    repeat' split
    all_goals simp [forgetInterrupts, forgetInterrupt, sayAll, leave, abortCalls_eq]
  rw [← hs]
  unfold returned
  rw [ite_eq_right (by simp [hp])]
  rfl

theorem walk_returned (k : Sound s) (hi : i = .returned) : Acts i 2 0 s none s.returned none := by
  by_cases hp : s.phase = .running
  swap
  · simp only [returned, hp, ne_eq, not_false_eq_true, ite_true]
    exact Acts.refl.weaken (by omega) (by omega)
  rw [returned_eq k hp]
  have a := (Act.returned hi hp).one
  have close : ∀ t : State, Acts i 1 0 s none t none → t.phase = .finishing → t.stop = s.stop →
      Acts i 2 0 s none (t.forgetInterrupts.say (.closeChildren (s.stop.getD .parentFinished)))
        none := by
    intro t b h1 h2
    have := Act.closeChildren (s := t.forgetInterrupts) hi h1
    rw [show t.forgetInterrupts.stop = s.stop from h2] at this
    exact (b.trans Act.forgetInterrupts.one).trans this.one
  split
  · rename_i op max ho
    split
    · exact close _ a rfl rfl
    · exact close _ (a.trans (Act.abortCalls .cancelled).one) (by simp [abortCalls_eq, leave])
        (by simp [abortCalls_eq, leave])
  · exact close _ a rfl rfl

/-- The open calls of the history that taking `i` may give. -/
def gives (s : State) : Input → Nat
  | .resume _ journal _ => s.resuming journal
  | .written .durable => (s.writing.map (·.after.opened.length)).getD 0
  | _ => 0

/-- A step takes its input in one action or more. If the input answers a write, the first of them
ends it. -/
def Taken (i : Input) (n m : Nat) (s : State) (h : Option Held) (t : State) : Prop :=
  ((s.writing = none ∨ ∀ d, i ≠ .written d) ∧ Acts i n m s h t none) ∨
    ∃ u k n' m', Act i n' m' s h u k ∧ m' ≤ s.gives i ∧ u.writing = none ∧ n' ≤ n ∧
      Acts i n 0 u k t none

theorem walk_durable (hi : i = .written .durable) (hf : s.Fresh i) :
    Taken i 2 0 s none s.durable := by
  unfold durable
  split
  · exact .inl ⟨.inl ‹_›, Acts.refl.weaken (by omega) (by omega)⟩
  rename_i w hw
  obtain ⟨after, next⟩ := w
  right
  have hg : s.gives i = after.opened.length := by simp [hi, gives, hw]
  rw [hg]
  have one : ∀ u n, Act i n after.opened.length s none u none → n ≤ 2 → u.writing = none →
      ∃ v k n' m', Act i n' m' s none v k ∧ m' ≤ after.opened.length ∧
        v.writing = none ∧ n' ≤ 2 ∧ Acts i 2 0 v k u none := by
    intro u n a h1 h2
    exact ⟨u, none, n, _, a, Nat.le_refl _, h2, h1, Acts.refl.weaken (by omega) (by omega)⟩
  simp only
  split
  · rename_i op
    exact ⟨_, _, _, _, .started hi hf hw (.inl rfl), Nat.le_refl _, rfl, by omega,
      (walk_tell (by simp)).weaken (by omega) (by omega)⟩
  · rename_i op
    exact ⟨_, _, _, _, .started hi hf hw (.inr rfl), Nat.le_refl _, rfl, by omega,
      (walk_tell (by simp)).weaken (by omega) (by omega)⟩
  · rename_i op reply landed
    split
    · rename_i hl
      obtain ⟨rfl, ho⟩ := hl
      split
      · exact one _ _ (.landedUnheard hi hf hw ho ‹_›) (by omega) rfl
      · exact one _ _ (.landed hi hf hw ho (by simp_all)) (by omega) rfl
    · exact one _ _ (.done hi hf hw) (by omega) rfl
  · exact one _ _ (.sampled hi hf hw) (by omega) (by simp [endSample_eq])
  · exact one _ _ (.recorded hi hf hw) (by omega) rfl
  · rename_i call op
    refine cast ?_ (one _ _ (.called hi hf hw) (by omega) rfl)
    congr! 11
    cases op <;> simp [tellSome, tell, say, wroteForCall, forgetCalls, lessWrite]
  · exact one _ _ (.reported hi hf hw) (by omega) rfl
  · exact one _ _ (.finished hi hf hw) (by omega) rfl

theorem walk_writeFailed {refused : Bool}
    (hi : i = .written (if refused then .refused else .failed)) (hf : s.Fresh i) :
    Taken i 2 0 s none (s.writeFailed refused) := by
  unfold writeFailed
  split
  · exact .inl ⟨.inl ‹_›, Acts.refl.weaken (by omega) (by omega)⟩
  rename_i w hw
  obtain ⟨after, next⟩ := w
  right
  have stay : ∀ op e, refused = true → (next = .spawned op ∨ next = .resumed op) →
      ∃ v k n' m', Act i n' m' s none v k ∧ m' ≤ s.gives i ∧ v.writing = none ∧
        n' ≤ 2 ∧ Acts i 2 0 v k ((({ s with writing := none } : State).tell op (.error e)).over
          false) none := by
    intro op e hr hn
    exact ⟨_, none, 1, 0, .refusedStart e (by simp [hi, hr]) hf hw hn, by omega, rfl, by omega,
      Acts.refl.weaken (by omega) (by omega)⟩
  simp only
  split
  · exact stay _ _ rfl (.inl rfl)
  · exact stay _ _ rfl (.inr rfl)
  · rename_i h1 h2
    have l : Lost i s next { s with writing := none } :=
      .journal (by cases refused <;> simp [hi]) hf hw
    obtain ⟨u, n, a, hn, hu, b⟩ := walk_lose l rfl fun op h => by
      cases refused
      · simp [hi]
      · exact absurd h (h1 op rfl)
    exact ⟨u, none, n, 0, a, by omega, hu, by omega, b⟩

/-- The ticket an input brings, with its messages. -/
def _root_.Machine.Input.held : Input → Option Held
  | .spawn op seed | .resume op _ seed => some ⟨op, seed, none⟩
  | .begin op request => some (Pending.held ⟨op, request, false⟩)
  | .record op | .park op _ _ | .unpark op _ _ | .receive op _ => some ⟨op, [], none⟩
  | .interrupt op note | .interruptDelivery op _ note => some ⟨op, note.toList, none⟩
  | _ => none

theorem walk_take (k : Sound s) (hf : s.Fresh i) :
    Taken i 6 (s.gives i) s i.held (s.take i) := by
  have hl : .input i ∈ s.log := List.mem_of_getLast? hf
  have free : ∀ {n t}, Acts i n 0 s i.held t none → n ≤ 6 → (∀ d, i ≠ .written d) →
      Taken i 6 (s.gives i) s i.held t :=
    fun a hn hi => .inl ⟨.inr hi, a.weaken hn (by omega)⟩
  have widen : ∀ {t}, Taken i 2 0 s none t → i.held = none → Taken i 6 (s.gives i) s i.held t := by
    intro t h h1
    rw [h1]
    rcases h with ⟨h, a⟩ | ⟨u, k, n', m', a, h2, h3, h4, b⟩
    · exact .inl ⟨h, a.weaken (by omega) (by omega)⟩
    · exact .inr ⟨u, k, n', m', a, h2, h3, by omega, b.weaken (by omega) (by omega)⟩
  cases i with
  | spawn op seed => exact free (walk_spawn rfl) (by omega) (by simp)
  | resume op journal seed =>
    exact .inl ⟨.inr (by simp), (walk_startResume rfl hl).weaken (by omega) (Nat.le_refl _)⟩
  | recovered call => exact free walk_recovered (by omega) (by simp)
  | begin op request =>
    refine free (n := 0) ?_ (by omega) (by simp)
    simp only [take, Input.held]
    split
    · exact (Act.ask rfl ‹_›).one
    · exact walk_tell (by simp)
  | drop op => exact free (walk_dropOp k (.inl rfl)) (by omega) (by simp)
  | contextEnded op how => exact free (walk_contextEnded k rfl) (by omega) (by simp)
  | modelEnded op reply text => exact free (walk_modelEnded k rfl) (by omega) (by simp)
  | callEnded dispatch call how => exact free (walk_callEnded rfl) (by omega) (by simp)
  | record op => exact free (walk_record rfl) (by omega) (by simp)
  | park op dispatch call => exact free walk_park (by omega) (by simp)
  | unpark op dispatch call => exact free walk_unpark (by omega) (by simp)
  | deliver => exact free walk_deliver (by omega) (by simp)
  | closeInbox => exact free Act.closeInbox.one (by omega) (by simp)
  | receive op how => exact free (walk_receive k rfl) (by omega) (by simp)
  | interrupt op note =>
    refine free (n := 0) ?_ (by omega) (by simp)
    simp only [take, Input.held]
    split
    · exact walk_tell (by simp [invalid])
    split
    · exact walk_tell (by simp)
    · rename_i h
      simp only [not_or, Decidable.not_not] at h
      exact walk_interruptWork (.inl rfl) h.2.2 (by simpa using h.1) h.2.1 ‹_›
  | interruptDelivery op delivery note =>
    exact free (walk_interruptDelivery k rfl) (by omega) (by simp)
  | stop cause => exact free (walk_stopped rfl hf) (by omega) (by simp)
  | written how =>
    cases how with
    | durable => exact widen (walk_durable rfl hf) rfl
    | failed => exact widen (walk_writeFailed (refused := false) rfl hf) rfl
    | refused => exact widen (walk_writeFailed (refused := true) rfl hf) rfl
  | returned => exact free (walk_returned k rfl) (by omega) (by simp)
  | childrenClosed =>
    refine free (n := 0) ?_ (by omega) (by simp)
    simp only [take, Input.held]
    split
    · exact (Act.childrenClosed rfl hl ‹_›).one
    · exact .refl

end Machine.State
