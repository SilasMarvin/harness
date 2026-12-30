import Machine.Writes

/-!
# What a step leaves undone

`settle` begins whatever can begin, so what still waits after a step waits for the driver.
-/

namespace Machine

open History

namespace State

variable {i : Input} {n m : Nat} {s s' : State} {h h' : Option Held}

/-- A dispatch in progress has calls. -/
def Dispatching (s : State) : Prop := ∀ op max, s.op = .dispatch op max → s.calls ≠ []

/-- What a step leaves waiting waits for something. -/
structure Settled (s : State) : Prop where
  queue : s.writing = none → s.queue = []
  resume : ∀ r, s.resume = some r → r.recovering ≠ []
  dispatch : s.Dispatching
  pending : s.pending ≠ [] → s.op ≠ .none ∨ s.samples ≠ []
  finishing : s.phase = .finishing → s.childrenClosed = true → s.op ≠ .none
  /-- An agent that is ending has its last write to make. -/
  closing : s.phase = .closing → .finished ∈ s.thens

theorem answerOpen_op (op : Nat) (r : Reply) :
    ∀ o max, (s.answerOpen op r).op ≠ .dispatch o max := by
  unfold answerOpen; split <;> simp [endOp, writeLast, enqueue]

theorem report_not (hi : s.interrupt.isSome) (op : Nat) (text : Bool) :
    ∀ o max, (s.report op text).op ≠ .dispatch o max := by
  obtain ⟨x, hx⟩ := Option.isSome_iff_exists.mp hi
  simp [report_some hx]

theorem endDispatch_op (op : Nat) : ∀ o max, (s.endDispatch op).op ≠ .dispatch o max := by
  unfold endDispatch
  repeat' split
  all_goals first
    | exact answerOpen_op _ _
    | exact report_not ‹_› _ _
    | simp [endOp]

theorem dispatch_ends : s.dispatch.Dispatching := by
  unfold dispatch
  split
  · rename_i op max _
    simp only
    generalize (if s.halted = true then s else s.startCalls op max) = t
    intro o max' ho
    split at ho
    · exact absurd ho (endDispatch_op _ o max')
    · rwa [ite_eq_right ‹_›]
  · rename_i h
    exact fun op max ho => absurd ho (h op max)

theorem Dispatching.of_not (h : ∀ op max, s.op ≠ .dispatch op max) : s.Dispatching :=
  fun op max ho => absurd ho (h op max)

theorem begin_dispatching (ho : s.op = .none) (op : Nat) (request : Request) :
    (s.begin op request).Dispatching := by
  unfold begin
  simp only
  split
  · exact .of_not (by simp [tell, say, ho])
  cases request <;> simp only
  case dispatch max =>
    split
    · exact .of_not (by simp [tell, say, ho])
    · exact dispatch_ends
  case push =>
    unfold push
    repeat' split
    all_goals exact .of_not (by simp [tell, say, ho, writeLast, enqueue])
  case checkpoint =>
    unfold checkpoint
    split
    all_goals exact .of_not (by simp [endOp, writeLast, enqueue])
  all_goals
    unfold startChain
    split
    · exact .of_not (by simp [tell, say, ho])
    split
    · exact .of_not (report_not ‹_› _ _)
    · simp only [startContext, startCall, startSample]
      repeat' split
      all_goals exact .of_not (by simp [tell, say, ho])

/-- What waits to begin waits for an operation. -/
def Blocked (s : State) : Prop := s.pending ≠ [] → s.op ≠ .none ∨ s.samples ≠ []

theorem beginNext_settles (d : s.Dispatching) (b : s.Blocked) (p : Pending) :
    (s.beginNext p).Dispatching ∧ (s.beginNext p).Blocked := by
  unfold beginNext
  split
  · rename_i h
    obtain ⟨⟨ho, -⟩, hp⟩ := h
    have none : ∀ t : State, t.pending = [] → t.Blocked := fun t h1 h2 => absurd h1 h2
    split
    · refine ⟨begin_dispatching ho _ _, none _ ?_⟩
      have := begin_pending (s := s) [] p.op p.request
      rw [show ({ s with pending := [] } : State) = s by rw [← hp]] at this
      rw [this]
    split
    · refine ⟨dispatch_ends, none _ ?_⟩
      have := dispatch_pending (s := s.abandon p.op) []
      rw [show ({ s.abandon p.op with pending := [] } : State) = s.abandon p.op by
        simp [abandon, hp]] at this
      rw [this]
    · exact ⟨d, b⟩
  · rename_i h
    refine ⟨d, fun _ => ?_⟩
    by_cases ho : s.op = .none
    · by_cases hs : s.samples = []
      · have : s.pending ≠ [] := fun hp => h ⟨⟨ho, .inl hs⟩, hp⟩
        exact b this
      · exact .inr hs
    · exact .inl ho

theorem beginPending_settles (d : s.Dispatching) :
    s.beginPending.Dispatching ∧ s.beginPending.Blocked := by
  have : ∀ (ps : List Pending) (t : State), t.Dispatching → t.Blocked →
      (ps.foldl beginNext t).Dispatching ∧ (ps.foldl beginNext t).Blocked := by
    intro ps
    induction ps with
    | nil => exact fun _ d b => ⟨d, b⟩
    | cons p ps ih =>
      exact fun t d b => ih _ (beginNext_settles d b p).1 (beginNext_settles d b p).2
  exact this _ _ d (by simp [Blocked])

/-- What the settling itself does to the start and the end of the agent. -/
theorem _root_.Machine.Act.settling (a : Act .deliver n m s h s' h') :
    (s.resume = none → s'.resume = none) := by
  acts a <;> simp_all

/-- A report to the waits leaves no dispatch. -/
theorem reportToWait_op {t : State} (h : ∀ op max, t.op ≠ .dispatch op max) (w : Wait) :
    ∀ op max, (t.reportToWait w).op ≠ .dispatch op max := by
  unfold reportToWait
  split
  · exact report_not ‹_› _ _
  · exact h

theorem reportToWaits_dispatching (d : s.Dispatching) : s.reportToWaits.Dispatching := by
  have : ∀ (ws : List Wait) (t : State), (∀ op max, t.op ≠ .dispatch op max) →
      ∀ op max, (ws.foldl reportToWait t).op ≠ .dispatch op max := by
    intro ws
    induction ws with
    | nil => exact fun _ h => h
    | cons w ws ih => exact fun t h => ih _ (reportToWait_op h w)
  unfold reportToWaits
  split
  · exact .of_not (this _ _ (by simp [‹_ ∧ _›.2]))
  · exact d

/-! ### Nothing here ends the agent -/

theorem report_phase (op : Nat) (text : Bool) : (s.report op text).phase = s.phase := by
  unfold report; split <;> rfl

theorem answerOpen_phase (op : Nat) (r : Reply) : (s.answerOpen op r).phase = s.phase := by
  unfold answerOpen; split <;> rfl

theorem endDispatch_phase (op : Nat) : (s.endDispatch op).phase = s.phase := by
  unfold endDispatch
  repeat' split
  all_goals first
    | rfl
    | exact answerOpen_phase _ _
    | exact report_phase _ _

theorem dispatch_phase : s.dispatch.phase = s.phase := by
  unfold dispatch
  split
  · rename_i op max _
    simp only
    have : (if s.halted = true then s else s.startCalls op max).phase = s.phase := by
      split
      · rfl
      · obtain ⟨calls, log, h⟩ := startEach_eq op max (s.history.opened.drop s.calls.length)
          (s.calls.countP (!·.ended)) s
        rw [startCalls, h]
    generalize (if s.halted = true then s else s.startCalls op max) = t at this
    split
    · rw [endDispatch_phase, this]
    · exact this
  · rfl

theorem reportToWaits_phase : s.reportToWaits.phase = s.phase := by
  have : ∀ (ws : List Wait) (t : State), (ws.foldl reportToWait t).phase = t.phase := by
    intro ws
    induction ws with
    | nil => exact fun _ => rfl
    | cons w ws ih =>
      refine fun t => (ih _).trans ?_
      unfold reportToWait
      split
      · exact report_phase _ _
      · rfl
  unfold reportToWaits
  split
  · exact this _ _
  · rfl

theorem begin_phase (op : Nat) (request : Request) : (s.begin op request).phase = s.phase := by
  unfold begin
  simp only
  split
  · rfl
  cases request <;> simp only
  case dispatch => split; · rfl
                   · exact dispatch_phase
  case push => unfold push; repeat' split
               all_goals rfl
  case checkpoint => unfold checkpoint; split <;> rfl
  all_goals
    unfold startChain
    split
    · rfl
    split
    · exact report_phase _ _
    · simp only [startContext, startCall, startSample]
      repeat' split
      all_goals rfl

theorem beginNext_phase (p : Pending) : (s.beginNext p).phase = s.phase := by
  unfold beginNext
  repeat' split
  · exact begin_phase _ _
  · exact dispatch_phase
  · rfl
  · rfl

theorem beginPending_phase : s.beginPending.phase = s.phase := by
  have : ∀ (ps : List Pending) (t : State), (ps.foldl beginNext t).phase = t.phase := by
    intro ps
    induction ps with
    | nil => exact fun _ => rfl
    | cons p ps ih => exact fun t => (ih _).trans (beginNext_phase p)
  exact this _ _

/-! ### After a step -/

/-- What `advance` leaves once a resume is dealt with, but for the end of the agent. -/
def begun (s : State) : State :=
  s.finishResume.dispatch.forgetUntold.reportToWaits.beginPending

theorem begun_idle (hr : s.finishResume = s) (k : s.Idle) : s.begun = s.forgetUntold := by
  unfold begun
  rw [hr]
  have : s.dispatch = s := by unfold dispatch; rw [k.op]
  rw [this]
  have : s.forgetUntold.reportToWaits = s.forgetUntold := by
    have := k.waits
    unfold reportToWaits forgetUntold
    cases s
    simp_all
  rw [this]
  unfold beginPending forgetUntold
  have := k.pending
  cases s
  simp_all

/-- `advance` begins all that can begin. The closing of the agent is as it was. -/
theorem advance_settles (g : Good s) (hc : s.phase = .closing → .finished ∈ s.thens) :
    (∀ r, s.advance.resume = some r → r.recovering ≠ []) ∧ s.advance.Dispatching ∧
      s.advance.Blocked ∧
      (s.advance.phase = .finishing → s.advance.childrenClosed = true → s.advance.op ≠ .none) ∧
      (s.advance.phase = .closing → .finished ∈ s.advance.thens) := by
  have gr := g.acts (i := .childrenClosed) rfl walk_finishResume
  have b := walk_dispatch (i := .deliver) rfl gr.toFair
  have gd := (gr.acts (i := .childrenClosed) rfl (walk_dispatch rfl gr.toFair)).acts
    (i := .childrenClosed) rfl Act.forgetUntold.one
  have b := (b.then Act.forgetUntold.one).then (walk_reportToWaits gd)
  have c := walk_begins (i := .deliver) rfl
    s.finishResume.dispatch.forgetUntold.reportToWaits.pending [] (gr.toFair.acts b) (by simp)
  obtain ⟨h1, h2⟩ := beginPending_settles
    (s := s.finishResume.dispatch.forgetUntold.reportToWaits)
    (reportToWaits_dispatching (s := s.finishResume.dispatch.forgetUntold) dispatch_ends)
  have a : Acts .deliver 0 0 s.finishResume none s.begun none := b.then c
  have hs : ∀ {t u : State} {n m h h'}, Acts .deliver n m t h u h' → t.resume = none →
      u.resume = none := by
    intro t u n m h h' a
    induction a with
    | refl => exact id
    | snoc _ a ih => exact fun h => a.settling (ih h)
    | weaken _ _ _ ih => exact ih
  have h3 : ∀ r, s.begun.resume = some r → r.recovering ≠ [] := by
    intro r hr
    cases h : s.resume with
    | none =>
      have : s.finishResume = s := by unfold finishResume; rw [h]
      rw [this] at a
      simp [hs a h] at hr
    | some r' =>
      by_cases h4 : r'.recovering = []
      · have : s.finishResume.resume = none := by
          unfold finishResume; rw [h]; simp [h4, enqueue]
        simp [hs a this] at hr
      · have h5 : s.finishResume = s := by unfold finishResume; rw [h]; simp [h4]
        have hp := (g.sound.recovering (by simp [h])).1
        have := g.sound.phase
        rw [hp] at this
        rw [begun_idle h5 this.1] at hr
        cases h.symm.trans hr; exact h4
  have h4 : s.begun.phase = .closing → .finished ∈ s.begun.thens := by
    intro hp
    have hf : s.finishResume.phase = s.phase := by unfold finishResume; repeat' split
                                                   all_goals rfl
    have hp : s.phase = .closing := by
      rw [← hp, begun, beginPending_phase, reportToWaits_phase]
      exact (dispatch_phase.trans hf).symm
    have := g.sound.phase
    rw [hp] at this
    rw [begun_idle (by unfold finishResume; rw [this.2.1]) this.1]
    exact hc hp
  have he : s.advance = (let t := if ¬ s.begun.isEngaged ∧ s.begun.waitsForInput ∧
      ¬ s.begun.keepsInterrupt then s.begun.rest else s.begun
    if t.phase = .finishing ∧ t.childrenClosed ∧ t.op = .none then t.finish else t) := rfl
  rw [he]
  simp only
  generalize hu : (if ¬ s.begun.isEngaged ∧ s.begun.waitsForInput ∧
    ¬ s.begun.keepsInterrupt then s.begun.rest else s.begun) = u
  have same : u.resume = s.begun.resume ∧ u.op = s.begun.op ∧ u.calls = s.begun.calls ∧
      u.pending = s.begun.pending ∧ u.samples = s.begun.samples ∧ u.phase = s.begun.phase ∧
      u.thens = s.begun.thens := by
    subst hu; split <;> exact ⟨rfl, rfl, rfl, rfl, rfl, rfl, rfl⟩
  obtain ⟨e1, e2, e3, e4, e5, e6, e7⟩ := same
  have h1 : s.begun.Dispatching := h1
  have h2 : s.begun.Blocked := h2
  split
  · rename_i hf
    exact ⟨by simpa [finish, enqueue, e1] using h3, .of_not (by simp [finish, enqueue, hf.2.2]),
      by simpa [Blocked, finish, enqueue, e2, e4, e5] using h2, by simp [finish, enqueue],
      by simp [finish, enqueue, thens]⟩
  · rename_i hf
    refine ⟨e1 ▸ h3, ?_, ?_, fun a b c => hf ⟨a, b, c⟩, e6 ▸ e7 ▸ h4⟩
    · unfold Dispatching; rw [e2, e3]; exact h1
    · unfold Blocked; rw [e2, e4, e5]; exact h2

theorem Drained.acts (d : Drained s) (g : Fair s) (a : Acts i n m s h s' h')
    (hi : i.fails = false) : Drained s' := by
  induction a with
  | refl => exact d
  | snoc a b ih => exact (ih d g).act (g.acts a).queued (g.acts a).sound b hi
  | weaken _ _ _ ih => exact ih d g

/-- So nothing is left that the kernel could do. -/
theorem settle_settles (g : Good s) (d : Drained s)
    (hc : s.phase = .closing → .finished ∈ s.thens) : s.settle.Settled := by
  obtain ⟨h1, h2, h3, h4, h5⟩ := advance_settles g hc
  have a := walk_advance (i := .deliver) rfl g
  have ga := g.toFair.acts a
  have da := d.acts g.toFair a rfl
  have key : ∃ v, s.advance.writeNext = (true, v) ∧ v.Settled := by
    generalize s.advance = t at *
    unfold writeNext
    split
    · rename_i hw
      exact ⟨t, rfl, fun h => by simp [h] at hw, h1, h2, h3, h4, h5⟩
    rename_i hw
    simp only [Bool.not_eq_true, Option.isSome_eq_false_iff, Option.isNone_iff_eq_none] at hw
    split
    · exact ⟨t, rfl, fun _ => ‹_›, h1, h2, h3, h4, h5⟩
    · rename_i w rest hq
      split
      · refine ⟨_, rfl, by simp [say], h1, h2, h3, h4, fun hp => ?_⟩
        have := h5 hp
        simpa [thens, say, hw, hq] using this
      · exact (da.legal ga.queued hw hq ‹_›).elim
  obtain ⟨v, hv, k⟩ := key
  unfold settle
  rw [hv]
  exact k

/-- The closing of the agent waits for its last write, but for the time a failure is dealt with. -/
def Closed (s : State) : Prop := s.phase = .closing → .finished ∈ s.thens

theorem Closed.act (k : Closed s) (hf : i.fails = false) (hd : i ≠ .deliver)
    (a : Act i n m s h s' h') : Closed s' := by
  unfold Closed at k ⊢
  have k : s.phase = .closing →
    .finished ∈ (s.writing.map (·.next)).toList ++ s.queue.map (·.next) := k
  acts a
  case lostQueued hi _ _ _ => rcases hi with hi | hi <;> simp_all
  all_goals first
    | exact k
    | (rename_i hi _ _; rcases hi with hi | hi <;> simp [hi, Input.fails] at hf; done)
    | (exact absurd ‹i = .deliver› hd)
    | (intro h; simp at h; done)
    | grind

theorem Closed.loseRest : Closed s.loseRest := by
  unfold State.loseRest
  simp only
  split
  · intro _; simp [finish, enqueue, thens]
  · exact fun h => absurd h ‹_›

theorem Closed.failed (k : Closed s) (refused : Bool) : Closed (s.writeFailed refused) := by
  unfold writeFailed
  split
  · exact k
  simp only
  split
  · simp [Closed, over, say]
  · simp [Closed, over, say]
  · unfold lose
    simp only
    split
    · simp [Closed, over, say]
    · simp [Closed, over, say]
    · exact .loseRest
    · exact .loseRest

theorem Closed.take (k : Closed s) (g : Good s) (c : i.Counted) (fresh : ¬ s.Stale i) :
    Closed ((s.arrive i).take i) := by
  have ka : Closed (s.arrive i) := k
  cases hi : i.fails with
  | true =>
    unfold Input.fails at hi
    split at hi <;> simp only [Bool.false_eq_true] at hi
    · exact ka.failed false
    · exact ka.failed true
  | false =>
    by_cases hd : i = .deliver
    · subst hd
      simp only [State.take, deliver]
      split
      · exact ka
      · simp only [rouse_all]; exact ka
    · exact g.take_ind (P := fun t _ => Closed t) c fresh (fun _ => ka)
        (fun hi' _ a _ => by subst hi'; exact ka.act hi hd a) fun _ _ p a => p.act hi hd a

/-- What is left to do after a step, only the driver can do. -/
theorem Settled.step (k : Settled s) (o : Ordered s) (g : Good s) (c : i.Counted) :
    Settled (s.step i) := by
  rcases step_eq s i with ⟨-, h⟩ | ⟨fresh, h⟩ <;> rw [h]
  · exact ⟨k.queue, k.resume, k.dispatch, k.pending, k.finishing, k.closing⟩
  · exact settle_settles (g.take c fresh) (o.drained.take g c fresh)
      (Closed.take k.closing g c fresh)

theorem Settled.new (keepParked : Bool) : Settled (.new keepParked) := by
  constructor <;> simp [State.new, Dispatching]

end State
end Machine
