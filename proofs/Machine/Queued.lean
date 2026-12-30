import Machine.Keep
import Machine.Legal
import Machine.Quiet

/-!
# Every queued write is legal after those before it
-/

namespace Machine

open History

namespace State

/-- What holds of the writes that wait, and of the calls once all of them are durable. -/
structure Queued (s : State) : Prop where
  shaped : ∀ w ∈ s.queue, Shape w.next w.entries
  flying : ∀ w, s.writing = some w → ∃ es, Shape w.next es ∧ St.all es s.history = .ok w.after
  chained : s.failed = false → ∃ last, Chain s.now s.queue last ∧ ∀ c ∈ s.calls, c.ended = false →
    c.id ∈ last.opened ∧ (c.parked = true ↔ c.id ∈ last.parked)
  waiting : ∀ c ∈ s.calls, c.waiting = true → c.parked = true
  noted : ∀ x ∈ s.interrupt, checkNote x.note = .ok ()
  marked : ∀ m ∈ s.marks, checkNote m.interrupt.note = .ok ()
  resumes : ∀ r, s.resume = some r →
    ∃ t, St.all ((resumeItems r).map (·.entry)) s.history = .ok t

variable {i : Input} {n m : Nat} {s s' : State} {h h' : Option Held}

/-- While no operation ends, the writes are records and those of the calls. -/
theorem Sound.in_dispatch (k : Sound s) (hp : s.phase = .running ∨ s.phase = .finishing)
    (ho : ending s.op = false) : ∀ t ∈ s.thens, t.inDispatch = true := by
  intro t ht
  have h1 := k.ends
  rw [ho] at h1
  have h2 := List.countP_eq_zero.mp h1 t ht
  have h3 : t.isStart = false ∧ t ≠ .finished := by
    have := k.phase
    rcases hp with hp | hp <;> rw [hp] at this <;> simp only [InPhase] at this
    · exact this.2 t ht
    · exact this.2.1 t ht
  cases t <;> simp_all [Then.isEnd, Then.isStart, Then.inDispatch]

/-- With no operation and no call, they are records. -/
theorem Sound.records_only (k : Sound s) (hp : s.phase = .running ∨ s.phase = .finishing)
    (ho : ending s.op = false) (hc : s.calls = []) : ∀ t ∈ s.thens, t.isRecord = true := by
  intro t ht
  have h1 := k.in_dispatch hp ho t ht
  cases t <;> simp only [Then.inDispatch, Bool.false_eq_true] at h1
  case call id op => simpa [hc] using k.writesCalled id op ht
  all_goals rfl

/-- So they change nothing. -/
theorem Queued.unchanged (q : Queued s) (k : Sound s) (hf : s.failed = false)
    (hr : ∀ t ∈ s.thens, t.isRecord = true) : Chain s.now s.queue s.history := by
  obtain ⟨last, h1, -⟩ := q.chained hf
  have h2 : s.now = s.history := by
    unfold now
    cases hw : s.writing with
    | none => rfl
    | some w => exact k.recording w hw (hr _ (by simp [thens, hw]))
  have h3 := (h1.records q.shaped fun w hw => hr _ (by simp only [thens]; grind)).trans h2
  rwa [h3] at h1

theorem waiting_act (q : Queued s) (a : Act i n m s h s' h') :
    ∀ c ∈ s'.calls, c.waiting = true → c.parked = true := by
  have k1 := q.waiting
  acts a <;> grind [mem_lessWrite]

theorem noted_act (q : Queued s) (a : Act i n m s h s' h') :
    ∀ x ∈ s'.interrupt, checkNote x.note = .ok () := by
  have k1 := q.noted
  have k2 := q.marked
  acts a <;> grind

theorem marked_act (q : Queued s) (a : Act i n m s h s' h') :
    ∀ m ∈ s'.marks, checkNote m.interrupt.note = .ok () := by
  have k2 := q.marked
  acts a <;> grind

theorem Sound.recovering (k : Sound s) (h : s.resume.isSome) :
    s.phase = .starting ∧ s.writing = none ∧ s.queue = [] := by
  have := k.phase
  obtain ⟨r, hr⟩ := Option.isSome_iff_exists.mp h
  cases hp : s.phase <;> rw [hp] at this <;> simp only [InPhase] at this <;> simp_all [thens]

theorem resumes_act (q : Queued s) (k : Sound s) (a : Act i n m s h s' h') :
    ∀ r, s'.resume = some r →
      ∃ t, St.all ((resumeItems r).map (·.entry)) s'.history = .ok t := by
  have k1 := q.resumes
  have k2 := k.recovering
  acts a
  case resume => intro r hr; cases hr; exact resume_legal ‹_›
  case recovered r _ _ => intro r' hr; cases hr; exact k1 r ‹_›
  all_goals first
    | exact k1
    | grind

theorem plain_message (msg : Msg) (reply : Bool) : Plain (.message msg reply) := by simp [Plain]

theorem plain_give (op : Nat) (ms : List Msg) : ∀ e ∈ (give op ms).map (·.entry), Plain e := by
  simp [give, plain_message]

theorem plain_answers (s : State) : ∀ e ∈ s.answers.map (·.entry), Plain e := by
  simp only [answers, results, List.map_map, List.mem_map]
  rintro _ ⟨c, -, rfl⟩
  exact plain_message _ _

theorem shape_report (s : State) (x : Interrupt) (op op' : Nat) (text : Bool) :
    Shape (.reported op') ((s.reportItems x op text).map (·.entry)) := by
  constructor
  · simp [reportItems]
  · simp only [reportItems, List.map_append, List.forall_mem_append]
    refine ⟨⟨⟨?_, ?_⟩, ?_⟩, ?_⟩
    · split <;> simp [plain_message]
    · simp [results, plain_message]
    · split <;> simp [plain_message]
    · simp [Plain]

theorem shape_resume (r : Resume) : Shape (.resumed r.op) ((resumeItems r).map (·.entry)) := by
  refine ⟨_, rfl, ?_⟩
  change ∀ e ∈ ((if r.answer = [] then [] else [(⟨results r.answer, .recovered⟩ : Item)]) ++
    give r.op r.seed).map (·.entry), Plain e
  rw [List.map_append, List.forall_mem_append]
  refine ⟨?_, plain_give _ _⟩
  split <;> simp [results, plain_message]

theorem shape_finish (s : State) (cause : Option Cause) : Shape .finished
    (((if s.failed then [] else s.answers) ++ [agent (.finished cause)]).map (·.entry)) := by
  refine ⟨_, cause, by rw [List.map_append]; rfl, ?_⟩
  split
  · simp
  · exact plain_answers s

theorem shape_checked {held : Held} {items : List Item} {landed : Bool} {op : Nat} {r : Reply}
    (c : Checked i s held items landed) : Shape (.done op r landed) (items.map (·.entry)) := by
  cases c with
  | push _ h1 => exact ⟨by simpa [give] using h1, plain_give _ _⟩
  | checkpoint => exact ⟨by simp, by simp [carryOn, Plain]⟩
  | reply => exact ⟨by simp, by simp [Plain]⟩

theorem shaped_act (q : Queued s) (a : Act i n m s h s' h') :
    ∀ w ∈ s'.queue, Shape w.next w.entries := by
  have k1 := q.shaped
  have snoc : ∀ w : Write, Shape w.next w.entries → ∀ v ∈ s.queue ++ [w],
      Shape v.next v.entries := fun w hw v hv => by
    rcases List.mem_append.mp hv with hv | hv
    · exact k1 v hv
    · cases List.mem_singleton.mp hv; exact hw
  acts a
  case spawn => exact snoc _ ⟨_, rfl, plain_give _ _⟩
  case resumeWrite r _ _ => exact snoc _ (shape_resume r)
  case writeLast c => exact snoc _ (shape_checked c)
  case report => exact snoc _ (shape_report ..)
  case recordSample => exact snoc _ rfl
  case record => exact snoc _ rfl
  case callReturned => exact snoc _ (.inr (.inr rfl))
  case park => exact snoc _ (.inl rfl)
  case unpark => exact snoc _ (.inr (.inl rfl))
  case answerOpen =>
    exact snoc _ ⟨by simpa [Write.entries] using ‹s.answers ≠ []›, plain_answers _⟩
  case finish => exact snoc _ (shape_finish ..)
  case finishAgain => exact snoc _ (shape_finish ..)
  all_goals first
    | exact k1
    | exact fun w hw => k1 w (by simp [*])

theorem flying_act (q : Queued s) (k : Sound s) (a : Act i n m s h s' h') :
    ∀ w, s'.writing = some w → ∃ es, Shape w.next es ∧ St.all es s'.history = .ok w.after := by
  have k1 := q.flying
  have k2 := q.shaped
  acts a
  case write w _ _ _ _ _ h2 => intro v hv; cases hv; exact ⟨_, k2 w (by simp [*]), h2⟩
  case resume => intro w hw; simp [k.new_writing ‹_›] at hw
  all_goals first
    | exact k1
    | (intro w hw; simp at hw; done)

/-- What the last clause of `chained` says, with the history `last`. -/
def Runs (calls : List Call) (last : St) : Prop := ∀ c ∈ calls, c.ended = false →
  c.id ∈ last.opened ∧ (c.parked = true ↔ c.id ∈ last.parked)

theorem Sound.phase_of (k : Sound s) (h : s.op ≠ .none) :
    s.phase = .running ∨ s.phase = .finishing := by
  have := k.phase
  cases hp : s.phase <;> rw [hp] at this <;> simp only [InPhase] at this <;>
    first
      | exact .inl rfl
      | exact .inr rfl
      | exact absurd this.1.op h

theorem Sound.no_calls (k : Sound s) (h : ∀ op max, s.op ≠ .dispatch op max) : s.calls = [] :=
  Classical.byContradiction fun hc => let ⟨op, max, ho⟩ := k.calls hc; h op max ho

theorem Runs.of_none {last : St} : Runs [] last := by simp [Runs]

theorem Runs.sub {calls calls' : List Call} {last : St} (r : Runs calls last)
    (h : ∀ c ∈ calls', c.ended = false → ∃ d ∈ calls, d.id = c.id ∧ d.ended = false ∧
      d.parked = c.parked) : Runs calls' last := by
  intro c hc he
  obtain ⟨d, hd, h1, h2, h3⟩ := h c hc he
  rw [← h1, ← h3]
  exact r d hd h2

/-- A write that follows records alone. -/
theorem Queued.adds (q : Queued s) (k : Sound s) (hf : s.failed = false)
    (hr : ∀ t ∈ s.thens, t.isRecord = true) (hc : s.calls = []) {w : Write}
    (hw : ∃ t, St.all w.entries s.history = .ok t) :
    ∃ t, Chain s.now (s.queue ++ [w]) t ∧ Runs s.calls t := by
  obtain ⟨t, ht⟩ := hw
  exact ⟨t, chain_snoc (q.unchanged k hf hr) ht, hc ▸ .of_none⟩

/-- A call that was not started is as the durable entries leave it. -/
theorem Queued.uncalled (q : Queued s) (k : Sound s) {op max id : Nat}
    (ho : s.op = .dispatch op max) (hi : id ∉ s.calls.map (·.id)) {last : St}
    (c : Chain s.now s.queue last) : SameCall id s.history last := by
  have hd := k.in_dispatch (k.phase_of (by simp [ho])) (by simp [ho, ending])
  have hx : ∀ t ∈ s.thens, t.isFor id = false := by
    intro t ht
    cases t <;> simp [Then.isFor]
    rintro rfl
    exact hi (k.writesCalled _ _ ht)
  have h2 := c.same q.shaped (x := id) (fun w hw => hd _ (by simp only [thens]; grind))
    (fun w hw => hx _ (by simp only [thens]; grind))
  refine SameCall.trans ?_ h2
  unfold now
  cases hw : s.writing with
  | none => exact .same
  | some w =>
    obtain ⟨es, h3, h4⟩ := q.flying w hw
    exact h3.same (hd _ (by simp [thens, hw])) (hx _ (by simp [thens, hw])) h4

/-- What becomes of the calls when the write for one of them changes that one alone. -/
theorem Runs.at {before after : List Call} {call call' : Call} {last last' : St}
    (r : Runs (before ++ call :: after) last)
    (hd : ((before ++ call :: after).map (·.id)).Nodup)
    (hs : ∀ x, x ≠ call.id → SameCall x last last')
    (hc : call'.ended = false → call'.id ∈ last'.opened ∧
      (call'.parked = true ↔ call'.id ∈ last'.parked)) :
    Runs (before ++ call' :: after) last' := by
  simp only [List.map_append, List.map_cons, List.nodup_append, List.nodup_cons,
    List.mem_map, List.mem_cons] at hd
  intro c h he
  have key : c ∈ before ∨ c ∈ after → c.id ∈ last'.opened ∧
      (c.parked = true ↔ c.id ∈ last'.parked) := fun h => by
    have h1 := hs c.id (by grind)
    have h2 := r c (by simp only [List.mem_append, List.mem_cons]; grind) he
    exact ⟨h1.1.mpr h2.1, h2.2.trans h1.2.symm⟩
  rcases List.mem_append.mp h with h | h
  · exact key (.inl h)
  · rcases List.mem_cons.mp h with rfl | h
    · exact hc he
    · exact key (.inr h)

/-- Nothing waits behind the write of a start, or of the finish. -/
theorem Sound.alone (k : Sound s) {w : Writing} (hw : s.writing = some w)
    (h : w.next.isStart = true ∨ w.next = .finished) : s.queue = [] := by
  have k3 := k.phase
  have ht : w.next ∈ s.thens := by simp [thens, hw]
  have hr : w.next.isRecord = false := by
    rcases h with h | h
    · cases hn : w.next <;> simp [hn, Then.isStart, Then.isRecord] at h ⊢
    · rw [h]; rfl
  cases hp : s.phase <;> rw [hp] at k3 <;> simp only [InPhase] at k3
  case new => simp [k3.2.1] at ht
  case starting =>
    rcases k3.2.2.2.2 with ⟨-, h⟩ | ⟨-, t, h, -⟩
    · simp [h] at ht
    · have : w.next = t ∧ s.queue = [] := by simpa [thens, hw] using h
      exact this.2
  case running => have := k3.2 _ ht; simp_all
  case finishing => have := k3.2.1 _ ht; simp_all
  case closing =>
    rcases k3.2.2 with h | ⟨-, h⟩
    · simp only [thens, hw, Option.map_some, Option.toList_some, List.singleton_append, Closes,
        hr] at h
      simp_all
    · simp [h _ ht] at hr
  case over => simp [k3.2.2.1] at ht

theorem chained_act (q : Queued s) (k : Sound s) (hn : s.history.opened.Nodup)
    (a : Act i n m s h s' h') (hf' : s'.failed = false) :
    ∃ last, Chain s'.now s'.queue last ∧ Runs s'.calls last := by
  have k1 : s.failed = false → ∃ last, Chain s.now s.queue last ∧ Runs s.calls last := q.chained
  have k3 := k.phase
  have none_of : s.op = .none → s.calls = [] := fun h => k.no_calls (by simp [h])
  have quiet : s.phase = .running ∨ s.phase = .finishing → ending s.op = false → s.calls = [] →
    ∀ t ∈ s.thens, t.isRecord = true := k.records_only
  have nil : s.thens = [] → ∀ t ∈ s.thens, t.isRecord = true := by simp +contextual
  have land : ∀ {w : Writing}, s.writing = some w → s.failed = false →
      ∃ last, Chain w.after s.queue last ∧ Runs s.calls last := fun hw hf => by
    simpa [now, hw] using k1 hf
  cases a
  case spawn hp _ hc =>
    rw [hp] at k3
    exact q.adds k hf' (nil k3.2.1) k3.1.calls ⟨_, all_give hc⟩
  case resume hp _ hr =>
    rw [hp] at k3
    have := k3.2.1
    simp only [thens, List.append_eq_nil_iff, List.map_eq_nil_iff] at this
    simp only [sayAll, now, k.new_writing hp, this.2, k3.1.calls, Option.map_none,
      Option.getD_none]
    exact ⟨_, rfl, .of_none⟩
  case resumeWrite r _ _ =>
    have hr : s.resume = some r := ‹_›
    have h1 := k.recovering (by simp [hr])
    rw [h1.1] at k3
    exact q.adds k k3.2.1 (nil (by simp [thens, h1])) k3.1.calls (q.resumes r hr)
  case writeLast c =>
    have hp : s.phase = .running := ‹_›
    have hf : s.failed = false := ‹_›
    have ho : s.op = .none := ‹_›
    refine q.adds k hf (quiet (.inl hp) (by simp [ho, ending]) (none_of ho)) (none_of ho) ?_
    cases c with
    | push _ _ hc => exact ⟨_, all_give hc⟩
    | checkpoint _ hc => exact ⟨_, by simp only [Write.entries, List.map_cons, St.all, hc]; rfl⟩
    | reply _ _ hc => exact ⟨_, by simp only [Write.entries, List.map_cons, St.all, hc]; rfl⟩
  case report x text _ _ hp hf _ ho _ hx ht =>
    refine q.adds k hf (quiet (.inl hp) (by simp [ho, ending]) (none_of ho)) (none_of ho) ?_
    exact (report_legal x _ text hn (q.noted x hx) ht).imp fun _ h => h.1
  case answerOpen op max _ _ _ _ _ _ _ =>
    have hf : s.failed = false := ‹_›
    have hc : s.calls = [] := ‹_›
    have ho : s.op = .dispatch op max := ‹_›
    refine q.adds k hf (quiet (k.phase_of (by simp [ho])) (by simp [ho, ending]) hc) hc ?_
    exact (answers_legal hn).imp fun _ h => h.1
  case finish hp _ ho _ =>
    refine q.adds k hf' (quiet (.inr hp) (by simp [ho, ending]) (none_of ho)) (none_of ho) ?_
    obtain ⟨t, h1, -⟩ := answers_legal (s := s) hn
    have hf : s.failed = false := hf'
    exact ⟨t, by simp [Write.entries, hf, all_append, h1, agent, St.all, St.next]⟩
  case finishAgain hf _ _ => exact absurd (hf.symm.trans (show s.failed = false from hf')) (by simp)
  case lostQueued hf _ _ =>
    rw [unwritten_eq] at hf'
    exact absurd (hf.symm.trans hf') (by simp)
  case recordSample =>
    obtain ⟨last, c, r⟩ := k1 hf'
    exact ⟨last, chain_snoc c rfl, r⟩
  case record =>
    obtain ⟨last, c, r⟩ := k1 hf'
    exact ⟨last, chain_snoc c rfl, r⟩
  case write w rest after _ hw hq ha =>
    obtain ⟨last, c, r⟩ := k1 hf'
    simp only [now, hw, hq, Option.map_none, Option.getD_none] at c
    obtain ⟨t, h1, h2⟩ := c
    have : t = after := by rw [show St.all w.entries s.history = _ from ha] at h1; cases h1; rfl
    exact ⟨last, this ▸ h2, r⟩
  case abortCalls cause =>
    rw [abortCalls_eq] at hf' ⊢
    obtain ⟨last, c, r⟩ := k1 hf'
    refine ⟨last, c, r.sub ?_⟩
    simp only
    split <;> grind
  case startOne op max id rest _ ho hh hi hc _ =>
    have hi : id ∈ s.history.opened := by simp [hi]
    obtain ⟨last, c, r⟩ := k1 hf'
    have := q.uncalled k ho hc c
    refine ⟨last, c, ?_⟩
    simp only [say, Runs, List.forall_mem_append, List.forall_mem_cons]
    exact ⟨r, fun _ => ⟨this.1.mpr hi, by simp [this.2]⟩, by simp⟩
  case callEnded hq _ he _ =>
    obtain ⟨last, c, r⟩ := k1 hf'
    refine ⟨last, c, r.sub ?_⟩
    simp only [forgetCalls, List.mem_filter, hq, List.mem_append, List.mem_cons]
    grind
  case called =>
    obtain ⟨last, c, r⟩ := land ‹_› hf'
    refine ⟨last, c, r.sub ?_⟩
    simp only [mem_lessWrite]
    grind
  case refusedStart after op next e _ _ _ _ _ =>
    have hw : s.writing = some ⟨after, next⟩ := ‹_›
    have hx : next = .spawned op ∨ next = .resumed op := ‹_›
    have hs : next.isStart = true := by rcases hx with h | h <;> rw [h] <;> rfl
    have h1 := k.idle_of (t := next) (by simp [thens, hw]) (.inl hs)
    have h2 := k.alone hw (.inl hs)
    exact ⟨s.history, by simpa [over, forgetInterrupts, forgetInterrupt, tell, say, sayAll, now]
      using h2 ▸ rfl, h1.calls ▸ .of_none⟩
  case callReturned id _ _ source call before after _ _ _ _ _ _ _ =>
    have hq : s.calls = before ++ call :: after := ‹_›
    have hi : call.id = id := ‹_›
    have he : call.ended = false := ‹_›
    obtain ⟨last, c, r⟩ := k1 hf'
    have h1 := r call (by simp [hq]) he
    refine ⟨⟨St.without last.opened id, St.without last.parked id, last.turns, false, false, false⟩,
      chain_snoc c (w := ⟨[⟨results [id], source⟩], .call id none⟩) (by
      simp only [Write.entries, List.map_cons, List.map_nil, St.all,
        result_next.mpr ⟨hi ▸ h1.1, rfl⟩]), ?_⟩
    refine Runs.sub (.at (hq ▸ r) (hq ▸ k.callsDistinct) (call' := { call with
      ended := true, writes := call.writes + 1 }) (fun x hx => ?_) (by simp)) ?_
    · rw [hi] at hx; simp [SameCall, mem_without, hx]
    · simp only [enqueue, forgetCalls, List.mem_filter]
      grind
  case park dispatch id _ call before after _ _ _ _ _ _ _ _ _ =>
    have hq : s.calls = before ++ call :: after := ‹_›
    have hi : call.id = id := ‹_›
    have he : call.ended = false := ‹_›
    have hp : call.parked = false := ‹_›
    obtain ⟨last, c, r⟩ := k1 hf'
    have h1 := r call (by simp [hq]) he
    refine ⟨{ last with parked := last.parked ++ [id] }, chain_snoc c (by
      simp only [Write.entries, agent, List.map_cons, List.map_nil, St.all, St.next]
      grind), ?_⟩
    refine .at (hq ▸ r) (hq ▸ k.callsDistinct) (fun x hx => ?_) fun _ => ⟨h1.1, by simp [hi]⟩
    rw [hi] at hx; simp [SameCall, hx]
  case parkAgain dispatch id _ call before after _ _ _ _ _ _ _ _ _ =>
    have hq : s.calls = before ++ call :: after := ‹_›
    have hi : call.id = id := ‹_›
    have he : call.ended = false := ‹_›
    obtain ⟨last, c, r⟩ := k1 hf'
    refine ⟨last, c, r.sub ?_⟩
    simp only [tell, say, hq, List.mem_append, List.mem_cons]
    grind
  case unpark dispatch id _ call before after _ _ _ _ _ _ _ =>
    have hq : s.calls = before ++ call :: after := ‹_›
    have hi : call.id = id := ‹_›
    have he : call.ended = false := ‹_›
    have hw : call.waiting = true := ‹_›
    obtain ⟨last, c, r⟩ := k1 hf'
    have h1 := r call (by simp [hq]) he
    have h2 := q.waiting call (by simp [hq]) hw
    refine ⟨{ last with parked := St.without last.parked id }, chain_snoc c (by
      simp only [Write.entries, agent, List.map_cons, List.map_nil, St.all, St.next]
      grind), ?_⟩
    refine .at (hq ▸ r) (hq ▸ k.callsDistinct) (fun x hx => ?_)
      fun _ => ⟨h1.1, by simp [hi, mem_without]⟩
    rw [hi] at hx; simp [SameCall, mem_without, hx]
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

theorem Queued.act (q : Queued s) (k : Sound s) (hn : s.history.opened.Nodup)
    (a : Act i n m s h s' h') : Queued s' where
  shaped := shaped_act q a
  flying := flying_act q k a
  chained := chained_act q k hn a
  waiting := waiting_act q a
  noted := noted_act q a
  marked := marked_act q a
  resumes := resumes_act q k a

theorem Queued.new (keepParked : Bool) : Queued (.new keepParked) := by
  constructor <;> simp [State.new, now, Chain, St.new]

/-- `Queued` reads neither the log nor the ticket. -/
theorem Queued.arrive (q : Queued s) (log : List Event) (ticket : Nat) :
    Queued { s with log := log, ticket := ticket } := { q with }

end State
end Machine
