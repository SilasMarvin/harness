import Machine.Due
import Machine.Stops
import Machine.Told

/-!
# How an input that ends the work does it

It tells what runs to stop, once, and beside that only ends things.
-/

namespace Machine

open History

/-- An effect that starts nothing, stops nothing and records no stop. -/
def Event.idle : Event → Bool
  | .input _ | .effect (.run _) | .effect (.startCall _ _) | .effect (.abort _ _)
  | .effect (.abortCall _ _ _) | .effect (.stopped _) => false
  | .effect _ => true

theorem idle_replies {α : Type} (l : List α) (f : α → Nat) (r : α → Reply) :
    ∀ e ∈ l.map (fun x => Event.effect (.reply (f x) (r x))), e.idle = true := by
  intro e he
  obtain ⟨x, -, rfl⟩ := List.mem_map.mp he
  rfl

theorem recorded_idle {log es : List Event} (h : ∀ e ∈ es, e.idle = true) :
    recorded (log ++ es) = recorded log := by
  rw [recorded_append, recorded_none (es := es) fun e he => ?_, Option.or_none]
  have := h e he
  unfold Event.idle at this
  split at this <;> simp_all [Event.isStopped]

namespace State

variable {i : Input} {n m : Nat} {s t u : State} {h h' : Option Held}

/-- What the call `c` is to somebody who does not look at its writes. -/
def _root_.Machine.Call.face (c : Call) : Nat × Bool × Bool := (c.id, c.cut, c.ended)

/-- The operation in progress, if there is one, runs neither a chain nor a call. -/
def Restful (s : State) : Prop := (∀ op cut, s.op ≠ .context op cut ∧ s.op ≠ .call op cut) ∧
  ∀ op max, s.op = .dispatch op max → s.calls = []

/-- What runs or waits in `t` did so in `s`, and nothing was started or told to stop. -/
structure Fades (s t : State) : Prop where
  log : ∃ es, t.log = s.log ++ es ∧ ∀ e ∈ es, e.idle = true
  op : t.op = s.op ∨ Restful t
  samples : t.samples.Sublist s.samples
  calls : (t.calls.map Call.face).Sublist (s.calls.map Call.face)
  pending : ∀ p ∈ t.pending, ∃ q ∈ s.pending, q.op = p.op
  ticket : t.ticket = s.ticket

theorem Fades.refl : Fades s s :=
  ⟨⟨[], by simp⟩, .inl rfl, .refl _, .refl _, fun p h => ⟨p, h, rfl⟩, rfl⟩

theorem Fades.call (f : Fades s t) {c : Call} (hc : c ∈ t.calls) :
    ∃ d ∈ s.calls, d.id = c.id ∧ d.cut = c.cut ∧ d.ended = c.ended := by
  obtain ⟨d, hd, h⟩ := List.mem_map.mp (f.calls.subset (List.mem_map_of_mem (f := Call.face) hc))
  simp only [Call.face, Prod.mk.injEq] at h
  exact ⟨d, hd, h⟩

theorem Fades.trans (a : Fades s t) (b : Fades t u) : Fades s u := by
  refine ⟨?_, ?_, b.samples.trans a.samples, b.calls.trans a.calls, fun p hp => ?_,
    b.ticket.trans a.ticket⟩
  · obtain ⟨es, h1, h2⟩ := a.log
    obtain ⟨es', h3, h4⟩ := b.log
    exact ⟨es ++ es', by simp [h3, h1], fun e he => (List.mem_append.mp he).elim (h2 e) (h4 e)⟩
  · rcases b.op with h | h
    · rcases a.op with h' | ⟨h1, h2⟩
      · exact .inl (h.trans h')
      · refine .inr ⟨h ▸ h1, fun op max ho => ?_⟩
        cases hc : u.calls with
        | nil => rfl
        | cons c cs =>
          obtain ⟨d, hd, -⟩ := b.call (c := c) (by simp [hc])
          simp [h2 op max (h ▸ ho)] at hd
    · exact .inr h
  · obtain ⟨q, hq, h1⟩ := b.pending p hp
    obtain ⟨r, hr, h2⟩ := a.pending q hq
    exact ⟨r, hr, h2.trans h1⟩

theorem ChainsCut.fades (k : ChainsCut s) (f : Fades s t) : ChainsCut t := by
  refine ⟨fun op => ?_, fun x hx => k.samples x (f.samples.subset hx)⟩
  rcases f.op with h | h
  · rw [h]; exact k.op op
  · exact ⟨(h.1 op false).1, (h.1 op false).2⟩

theorem CallsCut.fades (k : CallsCut s) (f : Fades s t) : CallsCut t := by
  intro c hc he
  obtain ⟨d, hd, -, h1, h2⟩ := f.call hc
  exact h1 ▸ k d hd (h2.trans he)

theorem Told.fades (k : Told s) (f : Fades s t) (h1 : t.Halting → s.Halting)
    (h2 : t.dropped = true → s.dropped = true ∨ t.calls = []) : Told t := by
  refine ⟨fun h => (k.chains (h1 h)).fades f, ?_⟩
  rintro (h | h)
  · exact (k.calls (.inl (h1 h))).fades f
  · rcases h2 h with h | h
    · exact (k.calls (.inr h)).fades f
    · intro c hc; simp [h] at hc

/-- All that runs was told to stop. -/
def Cleared (s : State) : Prop := ChainsCut s ∧ CallsCut s

theorem Cleared.told (k : Cleared s) : Told s := ⟨fun _ => k.1, fun _ => k.2⟩

theorem Cleared.fades (k : Cleared s) (f : Fades s t) : Cleared t := ⟨k.1.fades f, k.2.fades f⟩

theorem abort_cleared (k : s.calls ≠ [] → ∃ op max, s.op = .dispatch op max) (cause : Cause) :
    Cleared (s.abort cause) := by
  refine ⟨⟨?_, ?_⟩, ?_⟩
  · intro op
    simp only [abort, abortCalls_eq, abortSamples, abortOp, sayAll]
    cases s.op <;> simp
  · intro x hx he
    simp only [abort, abortCalls_eq, abortSamples, abortOp, sayAll, List.mem_map] at hx
    obtain ⟨y, -, rfl⟩ := hx
    by_cases hc : y.cut <;> by_cases h : y.ended <;> simp_all
  · intro c hc he
    simp only [abort, abortCalls_eq, abortSamples, abortOp, sayAll] at hc
    cases ho : s.op <;> simp only [ho] at hc k
    case dispatch =>
      obtain ⟨d, -, rfl⟩ := List.mem_map.mp hc
      by_cases h : d.cut <;> simp_all
    all_goals
      have : s.calls ≠ [] := List.ne_nil_of_mem hc
      simp at k
      exact absurd k this

/-- `t` comes from `s` by ending things and telling what runs to stop, with the cause that is
recorded, if one is. -/
inductive Downs (s : State) : State → Prop
  | refl : Downs s s
  | fade {t u : State} : Downs s t → Fades t u → Downs s u
  | abort {t : State} (cause : Cause) : Downs s t →
    cause = (recorded t.log).getD .cancelled ∨ Cleared t → Downs s (t.abort cause)

theorem Fades.downs (f : Fades s t) : Downs s t := .fade .refl f

/-! ### What only ends things -/

theorem fades_tell (op : Nat) (r : Reply) : Fades s (s.tell op r) :=
  ⟨⟨[.effect (.reply op r)], rfl, by simp [Event.idle]⟩, .inl rfl, .refl _,
    .refl _, fun p h => ⟨p, h, rfl⟩, rfl⟩

theorem fades_forget : Fades s s.forgetInterrupts := by
  refine ⟨⟨_, by simp only [forgetInterrupts, forgetInterrupt, sayAll, List.append_assoc]; rfl,
    ?_⟩, .inl rfl, .refl _, .refl _, fun p h => ⟨p, h, rfl⟩, rfl⟩
  simp [Event.idle]; grind

theorem fades_endWaits (e : Error) : Fades s (s.endWaits e) := by
  rw [endWaits_eq]
  exact ⟨⟨_, rfl, idle_replies _ _ _⟩, .inl rfl, .refl _, .refl _,
    fun p h => ⟨p, h, rfl⟩, rfl⟩

theorem fades_over (j : Bool) : Fades s (s.over j) := by
  refine fades_forget.trans ⟨⟨[.effect (.over j)], rfl, by simp [Event.idle]⟩, .inl rfl, .refl _,
    .refl _, fun p h => ⟨p, h, rfl⟩, rfl⟩

/-- Nothing that `Fades` looks at changed. -/
theorem Fades.same (h1 : t.log = s.log) (h2 : t.op = s.op) (h3 : t.samples = s.samples)
    (h4 : t.calls = s.calls) (h5 : t.pending = s.pending) (h6 : t.ticket = s.ticket) :
    Fades s t :=
  ⟨⟨[], by simp [h1]⟩, .inl h2, h3 ▸ .refl _, h4 ▸ .refl _,
    fun p h => ⟨p, h5 ▸ h, rfl⟩, h6⟩

theorem fades_unwritten (next : Then) : Fades s (s.unwritten next) := by
  rw [unwritten_eq]
  refine ⟨⟨_, rfl, ?_⟩, ?_, ?_, ?_, fun p h => ⟨p, h, rfl⟩, rfl⟩
  · cases next <;> simp [Event.idle]
  · cases next <;> simp [Restful]
  · cases next <;> simp
  · cases next
    case call id op =>
      have : (s.calls.map fun c => if c.id = id then { c with writes := c.writes - 1 } else c).map
          Call.face = s.calls.map Call.face := by
        rw [List.map_map]
        refine List.map_congr_left fun c _ => ?_
        simp only [Function.comp]
        split <;> rfl
      exact this ▸ List.filter_sublist.map _
    all_goals exact .refl _

theorem fades_unwritten_all (ws : List Write) :
    Fades s (ws.foldl (fun (s : State) w => s.unwritten w.next) s) := by
  induction ws generalizing s with
  | nil => exact .refl
  | cons w ws ih => exact (fades_unwritten w.next).trans ih

theorem fades_finish : Fades s s.finish := .same rfl rfl rfl rfl rfl rfl

theorem Fades.tell (f : Fades s t) (op : Nat) (r : Reply) : Fades s (t.tell op r) :=
  f.trans (fades_tell op r)

theorem Fades.say (f : Fades s t) {e : Effect} (h : (Event.effect e).idle = true) :
    Fades s (t.say e) :=
  f.trans ⟨⟨[.effect e], rfl, by simpa using h⟩, .inl rfl, .refl _, .refl _,
    fun p h => ⟨p, h, rfl⟩, rfl⟩

theorem Fades.over (f : Fades s t) (j : Bool) : Fades s (t.over j) := f.trans (fades_over j)

/-! ### What telling to stop leaves as it was -/

theorem abort_adds (cause : Cause) : ∃ es, (s.abort cause).log = s.log ++ es ∧
    ∀ e ∈ es, e.isStopped = false := by
  simp only [abort, abortCalls_eq, abortSamples, abortOp, sayAll, List.append_assoc]
  refine ⟨_, rfl, ?_⟩
  cases s.op <;> (try cases ‹Bool›) <;> simp [Event.isStopped]
  grind

theorem recorded_abort (cause : Cause) : recorded (s.abort cause).log = recorded s.log := by
  obtain ⟨es, h1, h2⟩ := abort_adds (s := s) cause
  rw [h1, recorded_append, recorded_none h2, Option.or_none]

theorem abort_dispatching (k : s.calls ≠ [] → ∃ op max, s.op = .dispatch op max) (cause : Cause) :
    (s.abort cause).calls ≠ [] → ∃ op max, (s.abort cause).op = .dispatch op max := by
  simp only [abort, abortCalls_eq, abortSamples, abortOp, sayAll]
  cases ho : s.op <;> simp_all

/-- Where there is neither a chain nor a sample, only calls are told. -/
theorem abort_calls {op max : Nat} (ho : s.op = .dispatch op max) (hs : s.samples = [])
    (cause : Cause) : s.abort cause = s.abortCalls cause := by
  have : (s.abortOp cause).abortSamples cause = s := by
    cases s
    simp only at ho hs
    simp [abortSamples, abortOp, sayAll, ho, hs]
  rw [abort, this]

/-! ### Interrupts -/

/-- What is left of a state in which nothing was recorded. -/
structure Unstopped (s : State) : Prop where
  stop : s.stop = none
  recorded : Machine.recorded s.log = none
  calls : s.calls ≠ [] → ∃ op max, s.op = .dispatch op max

theorem Unstopped.interruptWork (k : Unstopped s) (w : Told s) (x : Interrupt) :
    Downs s (s.interruptWork x) ∧ Told (s.interruptWork x) ∧ Unstopped (s.interruptWork x) := by
  unfold State.interruptWork
  split
  · refine ⟨(fades_tell _ _).downs, w.fades (fades_tell _ _) id .inl, k.stop, ?_, k.calls⟩
    obtain ⟨es, h1, h2⟩ := (fades_tell (s := s) x.op (.ok .ignored)).log
    rw [h1, recorded_idle h2, k.recorded]
  · have f : Fades s { s with interrupt := some x } := .same rfl rfl rfl rfl rfl rfl
    have h1 : ({ s with interrupt := some x } : State).stop = none := k.stop
    have h2 : Machine.recorded ({ s with interrupt := some x } : State).log = none := k.recorded
    have h3 : ({ s with interrupt := some x } : State).calls ≠ [] → ∃ op max,
      ({ s with interrupt := some x } : State).op = .dispatch op max := k.calls
    generalize ({ s with interrupt := some x } : State) = t at f h1 h2 h3
    exact ⟨.abort _ f.downs (.inl (by rw [h2]; rfl)), (abort_cleared h3 _).told,
      (abort_same _).2.2.2.trans h1, (recorded_abort _).trans h2, abort_dispatching h3 _⟩

theorem Downs.trans (a : Downs s t) (b : Downs t u) : Downs s u := by
  induction b with
  | refl => exact a
  | fade _ f ih => exact ih.fade f
  | abort cause _ h ih => exact ih.abort cause h

theorem Unstopped.takeMark (k : Unstopped s) (w : Told s) (m : Mark) :
    Downs s (s.takeMark m) ∧ Told (s.takeMark m) ∧ Unstopped (s.takeMark m) := by
  unfold State.takeMark
  split
  · exact k.interruptWork w _
  · have f : Fades s { s with marks := s.marks ++ [m] } := .same rfl rfl rfl rfl rfl rfl
    exact ⟨f.downs, w.fades f id .inl, k.stop, k.recorded, k.calls⟩

theorem Unstopped.takeMarks (ms : List Mark) (k : Unstopped s) (w : Told s) :
    Downs s (ms.foldl State.takeMark s) ∧ Told (ms.foldl State.takeMark s) := by
  induction ms generalizing s with
  | nil => exact ⟨.refl, w⟩
  | cons m ms ih =>
    obtain ⟨a, w', k'⟩ := k.takeMark w m
    obtain ⟨b, w''⟩ := ih k' w'
    exact ⟨a.trans b, w''⟩

theorem Good.unstopped (g : Good s) (r : s.stop = recorded s.log)
    (hc : s.canBeInterrupted = true) : Unstopped s := by
  have hs : s.stop = none := by
    simp only [canBeInterrupted, Bool.and_eq_true, Option.isNone_iff_eq_none] at hc
    exact hc.1.1
  exact ⟨hs, r ▸ hs, g.sound.calls⟩

theorem takeDelivery_downs (g : Sound s) (c : Calm s) (w : Told s) (r : s.stop = recorded s.log)
    (op : Nat) : Downs s (s.takeDelivery op) ∧ Told (s.takeDelivery op) := by
  unfold takeDelivery
  have f : Fades s (({ s.wake with taken := s.taken + 1, marks := [] } : State).tell op
      (.ok (.took (s.taken + 1)))) := by
    refine Fades.tell ?_ _ _
    exact .same rfl rfl rfl rfl rfl rfl
  have w' := w.fades f id .inl
  have k : ∀ (t : State), t.stop = s.stop → (t.calls ≠ [] → ∃ op max, t.op = .dispatch op max) →
      Fades s t → Told t → s.stop = none →
        Downs s (s.marks.foldl State.takeMark t) ∧ Told (s.marks.foldl State.takeMark t) := by
    intro t h1 h2 f w hs
    obtain ⟨es, h3, h4⟩ := f.log
    obtain ⟨a, b⟩ := Unstopped.takeMarks s.marks
      ⟨h1.trans hs, by rw [h3, recorded_idle h4, ← r, hs], h2⟩ w
    exact ⟨f.downs.trans a, b⟩
  cases hc : s.canBeInterrupted with
  | false =>
    rw [(c hc).2]
    exact ⟨f.downs, w'⟩
  | true =>
    have hs : s.stop = none := by
      simp only [canBeInterrupted, Bool.and_eq_true, Option.isNone_iff_eq_none] at hc
      exact hc.1.1
    exact k _ rfl g.calls f w' hs

/-! ### Stops and failed writes -/

theorem stopped_downs (g : Sound s) {cause : Cause} (h1 : s.stop = none) (h2 : ¬ s.Ending)
    (r : s.stop = recorded s.log) :
    Downs (({ s with stop := some cause } : State).say (.stopped cause)) (s.stopped cause) ∧
      Cleared (s.stopped cause) := by
  simp only [Ending, not_or] at h2
  unfold stopped
  rw [ite_eq_right (by simp [h1, h2])]
  have a : Downs (({ s with stop := some cause } : State).say (.stopped cause))
      ((({ s with stop := some cause } : State).say (.stopped cause)).abort cause) := by
    refine .abort _ .refl (.inl ?_)
    show _ = (recorded (s.log ++ [_])).getD _
    rw [recorded_append, ← r, h1]
    rfl
  have c := abort_cleared (s := (({ s with stop := some cause } : State).say (.stopped cause)))
    g.calls cause
  have f := (fades_forget (s := (({ s with stop := some cause } : State).say
    (.stopped cause)).abort cause)).trans (fades_endWaits (.stopped cause))
  simp only
  split
  · exact ⟨a.fade f, c.fades f⟩
  · have f' := fun r : Resume => (((f.trans (u := { ((({ s with stop := some cause } : State).say
      (.stopped cause)).abort cause).forgetInterrupts.endWaits (.stopped cause) with
        resume := none }) (.same rfl rfl rfl rfl rfl rfl)).say (e := .stopRecovery) rfl).tell r.op
          (.error (.stopped cause))).over false
    exact ⟨a.fade (f' _), c.fades (f' _)⟩

theorem loseRest_downs (g : Sound s) (hf : s.failed = true) (hw : s.writing = none)
    (hc : recorded s.log = none ∨ Cleared s) : Downs s s.loseRest ∧ Cleared s.loseRest := by
  obtain ⟨u, he, a, -⟩ := walk_loseQueue (i := .deliver) (.inr rfl) s.queue rfl hf hw
  have f : Fades s u := he ▸ Fades.trans (t := { s with queue := [] })
    (.same rfl rfl rfl rfl rfl rfl) (fades_unwritten_all s.queue)
  have d : Downs s (u.abort .cancelled) := by
    refine .abort _ f.downs (hc.imp (fun h => ?_) fun h => h.fades f)
    obtain ⟨es, h1, h2⟩ := f.log
    rw [h1, recorded_idle h2, h]; rfl
  have c := abort_cleared (g.acts a).calls .cancelled
  have f' := (fades_forget (s := u.abort .cancelled)).trans (fades_endWaits .journal)
  unfold loseRest
  rw [he]
  simp only
  split
  · exact ⟨d.fade (f'.trans fades_finish), c.fades (f'.trans fades_finish)⟩
  · exact ⟨d.fade f', c.fades f'⟩

theorem Idle.cleared (k : Idle s) : Cleared s :=
  ⟨⟨by simp [k.op], by simp [k.samples]⟩, by simp [CallsCut, k.calls]⟩

theorem writeFailed_downs (g : Sound s) (w : Told s) (r : s.stop = recorded s.log)
    {refused : Bool} (hi : i = .written (if refused then .refused else .failed))
    (hf : s.Fresh i) : Downs s (s.writeFailed refused) ∧ Told (s.writeFailed refused) := by
  unfold writeFailed
  split
  · exact ⟨.refl, w⟩
  rename_i v hw
  obtain ⟨after, next⟩ := v
  have idle : next.isStart = true ∨ next = .finished → Cleared s := fun h =>
    (g.idle_of (t := next) (by simp [thens, hw]) h).cleared
  have hc : recorded s.log = none ∨ Cleared s := by
    rw [← r]
    cases hs : s.stop with
    | none => exact .inl rfl
    | some c =>
      have h : s.Halting := .inl (by simp [hs])
      exact .inr ⟨w.chains h, w.calls (.inl h)⟩
  have l : Lost i s next { s with writing := none } :=
    .journal (by cases refused <;> simp [hi]) hf hw
  have over : ∀ {u : State}, Fades s u → next.isStart = true ∨ next = .finished →
      Downs s u ∧ Told u := fun f h => ⟨f.downs, ((idle h).fades f).told⟩
  have rest : ∀ {u : State} {n : Nat}, Act i n 0 s none u none → Fades s u → u.failed = true →
      u.writing = none → Downs s u.loseRest ∧ Told u.loseRest := by
    intro u n a f h1 h2
    obtain ⟨es, h3, h4⟩ := f.log
    obtain ⟨d, c⟩ := loseRest_downs (g.act a) h1 h2 (hc.imp (fun h => by
      rw [h3, recorded_idle h4, h]) fun h => h.fades f)
    exact ⟨f.downs.trans d, c.told⟩
  have f0 : Fades s { s with writing := none } := .same rfl rfl rfl rfl rfl rfl
  simp only
  split
  · exact over ((f0.tell _ _).over _) (.inl rfl)
  · exact over ((f0.tell _ _).over _) (.inl rfl)
  · rename_i h1 h2
    have f1 : Fades s { s with writing := none, failed := true } := .same rfl rfl rfl rfl rfl rfl
    unfold lose
    split
    · exact over (f1.over _) (.inr rfl)
    · exact over ((f1.tell _ _).over _) (.inl rfl)
    · refine rest (.spawnLost (t := { s with writing := none }) l ?_)
        (by refine Fades.tell ?_ _ _; exact .same rfl rfl rfl rfl rfl rfl) rfl rfl
      cases refused
      · simp [hi]
      · exact absurd rfl (h1 _ rfl)
    · rename_i h3 h4 h5
      refine rest (.lost (t := { s with writing := none }) l ?_ ?_)
        (f1.trans (fades_unwritten _)) (by simp [unwritten_eq]) (by simp [unwritten_eq])
      · cases next <;> simp_all [Then.isStart]
      · simpa using h3

/-! ### Drops -/

theorem fades_wake : Fades s s.wakeIfNoneWaits := by
  unfold wakeIfNoneWaits
  split
  · exact .same rfl rfl rfl rfl rfl rfl
  · exact .refl

theorem fades_endOp (op : Nat) (r : Reply) : Fades s (s.endOp op r) := by
  refine ⟨⟨_, rfl, ?_⟩, .inr (by simp [Restful, endOp]), .refl _, .refl _,
    fun p h => ⟨p, h, rfl⟩, rfl⟩
  split <;> simp [Event.idle]

/-- What `Told` and `returned` look at beside what may only end. -/
def Same (s t : State) : Prop := t.stop = s.stop ∧ t.failed = s.failed ∧
  t.interrupt = s.interrupt ∧ t.op = s.op ∧ t.dropped = s.dropped ∧ t.calls = s.calls ∧
    t.landed = s.landed

theorem Same.halting (k : Same s t) (h : t.Halting) : s.Halting := by
  obtain ⟨h1, h2, h3, h4, -⟩ := k
  simpa only [Halting, h1, h2, h3, h4] using h

theorem fades_dropWaiting (op : Nat) :
    Fades s (s.dropWaiting op).2 ∧ Same s (s.dropWaiting op).2 := by
  unfold dropWaiting removeSample
  simp only
  split
  · exact ⟨⟨⟨[], by simp⟩, .inl rfl, List.filter_sublist, .refl _,
      fun p h => ⟨p, h, rfl⟩, rfl⟩, rfl, rfl, rfl, rfl, rfl, rfl, rfl⟩
  split
  · exact ⟨⟨⟨[], by simp⟩, .inl rfl, List.filter_sublist, .refl _,
      fun p h => ⟨p, h, rfl⟩, rfl⟩, rfl, rfl, rfl, rfl, rfl, rfl, rfl⟩
  · refine ⟨⟨⟨[], by simp⟩, .inl rfl, List.filter_sublist, .refl _,
      fun p h => ?_, rfl⟩, rfl, rfl, rfl, rfl, rfl, rfl, rfl⟩
    obtain ⟨q, hq, rfl⟩ := List.mem_map.mp (List.mem_filter.mp h).1
    exact ⟨q, hq, by split <;> rfl⟩

/-- Telling the calls of a dispatch that is dropped to stop. -/
theorem abortCalls_downs {op max : Nat} (ho : s.op = .dispatch op max) (hs : s.samples = [])
    (hc : recorded s.log = none ∨ CallsCut s) :
    Downs s (s.abortCalls .cancelled) ∧ Told (s.abortCalls .cancelled) := by
  have c := abort_cleared (s := s) (fun _ => ⟨op, max, ho⟩) .cancelled
  rw [abort_calls ho hs] at c
  refine ⟨?_, c.told⟩
  rw [← abort_calls ho hs]
  refine .abort _ .refl (hc.imp (fun h => by rw [h]; rfl) fun h => ⟨⟨by simp [ho], ?_⟩, h⟩)
  simp [hs]

/-- Beside a dispatch nothing is told to stop. -/
def Drops (s t : State) : Prop := Downs s t ∧ ((∀ op max, s.op ≠ .dispatch op max) → Fades s t)

theorem dropOp_drops (g : Sound s) (w : Told s) (r : s.stop = recorded s.log) (op : Nat) :
    Drops s (s.dropOp op) ∧ Told (s.dropOp op) := by
  obtain ⟨f, k⟩ := fades_dropWaiting (s := s) op
  unfold dropOp
  generalize s.dropWaiting op = x at f k
  obtain ⟨found, t⟩ := x
  simp only at f k ⊢
  have hs := k
  obtain ⟨k1, k2, k3, k4, k5, k6, k7⟩ := k
  have done : ∀ {u : State}, Fades t u → (u.Halting → t.Halting) →
      (u.dropped = true → t.dropped = true ∨ u.calls = []) → Drops s u ∧ Told u := by
    intro u f' h1 h2
    refine ⟨⟨(f.trans f').downs, fun _ => f.trans f'⟩,
      w.fades (f.trans f') (fun h => hs.halting (h1 h)) fun h => ?_⟩
    rw [← k5]; exact h2 h
  have woken : ∀ {u : State}, (u.wakeIfNoneWaits.Halting → u.Halting) ∧
      u.wakeIfNoneWaits.dropped = u.dropped := by
    intro u; unfold wakeIfNoneWaits; split <;> exact ⟨id, rfl⟩
  have calls : ∀ {u : State}, u.calls = t.calls → (∀ op max, t.op ≠ .dispatch op max) →
      u.calls = [] := fun h1 h2 => Classical.byContradiction fun h => by
    obtain ⟨op, max, h3⟩ := g.calls (by rwa [h1, k6] at h)
    exact h2 op max (k4.trans h3)
  split
  · exact done ((fades_tell _ _).trans fades_wake) woken.1 fun h =>
      .inl ((woken (u := t.tell op _)).2.symm.trans h)
  split
  · exact done (Fades.trans (t := { t with roused := St.without t.roused op })
      (.same rfl rfl rfl rfl rfl rfl) fades_wake) woken.1 fun h =>
        .inl ((woken (u := { t with roused := St.without t.roused op })).2.symm.trans h)
  split
  · split
    · exact done (fades_endOp _ _) (by simp only [Halting, endOp]; grind) (by simp [endOp])
    · exact done .refl id .inl
  · split
    · exact done (fades_endOp _ _) (by simp only [Halting, endOp]; grind) (by simp [endOp])
    · exact done .refl id .inl
  · rename_i running max ho
    split
    · have hn : s.samples = [] := g.no_samples (by simp [← k4, ho])
      have hn : t.samples = [] := List.sublist_nil.mp (hn ▸ f.samples)
      have f' : Fades s (({ t with dropped := true } : State).tell op (.error .dropped)) := by
        refine Fades.tell ?_ _ _
        exact f.trans (.same rfl rfl rfl rfl rfl rfl)
      have hc : recorded (({ t with dropped := true } : State).tell op (.error .dropped)).log =
          none ∨ CallsCut (({ t with dropped := true } : State).tell op (.error .dropped)) := by
        obtain ⟨es, h1, h2⟩ := f'.log
        rw [h1, recorded_idle h2, ← r]
        cases hc : s.stop with
        | none => exact .inl rfl
        | some c => exact .inr ((w.calls (.inl (.inl (by simp [hc])))).fades f')
      obtain ⟨a, b⟩ := abortCalls_downs
        (s := ({ t with dropped := true } : State).tell op (.error .dropped)) ho hn hc
      exact ⟨⟨f'.downs.trans a, fun h => absurd (k4.symm.trans ho) (h _ _)⟩, b⟩
    · exact done .refl id .inl
  · rename_i running ho
    split
    · exact done (by refine Fades.tell ?_ _ _; exact .same rfl rfl rfl rfl rfl rfl) id
        fun _ => .inr (calls rfl (by simp [ho]))
    · exact done .refl id .inl
  · rename_i ho
    split
    · have hn : t.calls = [] := calls rfl (by simp [ho])
      exact done ⟨⟨[], by simp [abandon]⟩, .inr ⟨by simp [abandon], fun _ _ _ => hn⟩, .refl _,
        .refl _, fun p h => ⟨p, h, rfl⟩, rfl⟩
        (by simp only [Halting, abandon]; grind) fun _ => .inr hn
    · exact done .refl id .inl
  · exact done .refl id .inl

theorem returned_drops (g : Sound s) (w : Told s) (r : s.stop = recorded s.log) :
    Drops s s.returned ∧ Told s.returned := by
  by_cases hp : s.phase = .running
  swap
  · rw [State.returned, ite_eq_left hp]
    exact ⟨⟨.refl, fun _ => .refl⟩, w⟩
  rw [returned_eq g hp]
  have f : Fades s s.leave := by
    refine ⟨⟨_, rfl, ?_⟩, ?_, List.nil_sublist _, .refl _, fun p hp => ?_, rfl⟩
    rotate_left 2
    · obtain ⟨q, hq, -, rfl⟩ := mem_dropAll hp
      exact ⟨q, hq, rfl⟩
    · simp only [List.mem_append]
      rintro e ((((he | he) | he) | he) | he)
      · exact idle_replies _ _ _ _ he
      · exact idle_replies _ _ _ _ he
      · exact idle_replies _ _ _ _ he
      · exact idle_replies _ _ _ _ he
      · split at he
        · simp at he
        · exact idle_replies _ _ _ _ he
    · cases ho : s.op <;> simp [leave, ho, Restful]
  have last : ∀ {t : State} (c : Cause), Fades t (t.forgetInterrupts.say (.closeChildren c)) :=
    fun c => fades_forget.trans ⟨⟨[.effect (.closeChildren c)], rfl, by simp [Event.idle]⟩,
      .inl rfl, .refl _, .refl _, fun p h => ⟨p, h, rfl⟩, rfl⟩
  have calls : (∀ op max, s.op ≠ .dispatch op max) → s.calls = [] := fun h2 =>
    Classical.byContradiction fun h => by
      obtain ⟨op, max, h3⟩ := g.calls h
      exact h2 op max h3
  have chains : ChainsCut s.leave :=
    ⟨fun op => by cases ho : s.op <;> simp [leave, ho], by simp [leave]⟩
  split
  · rename_i op max ho
    split
    · rename_i hd
      have c : Cleared s.leave := ⟨chains, (w.calls (.inr hd)).fades f⟩
      exact ⟨⟨(f.trans (last _)).downs, fun _ => f.trans (last _)⟩, (c.fades (last _)).told⟩
    · have hc : recorded s.leave.log = none ∨ CallsCut s.leave := by
        obtain ⟨es, h1, h2⟩ := f.log
        rw [h1, recorded_idle h2, ← r]
        cases hc : s.stop with
        | none => exact .inl rfl
        | some c => exact .inr ((w.calls (.inl (.inl (by simp [hc])))).fades f)
      have ho' : s.leave.op = .dispatch op max := by simp [leave, ho]
      obtain ⟨a, -⟩ := abortCalls_downs ho' rfl hc
      have c := abort_cleared (s := s.leave) (fun _ => ⟨op, max, ho'⟩) .cancelled
      rw [abort_calls ho' rfl] at c
      exact ⟨⟨(f.downs.trans a).fade (last _), fun h => absurd ho (h _ _)⟩,
        (c.fades (last _)).told⟩
  · rename_i ho
    have c : Cleared s.leave := ⟨chains, by
      have : s.leave.calls = [] := calls (by simpa using ho)
      simp [CallsCut, this]⟩
    exact ⟨⟨(f.trans (last _)).downs, fun _ => f.trans (last _)⟩, (c.fades (last _)).told⟩

end State
end Machine
