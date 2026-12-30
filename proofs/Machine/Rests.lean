import Machine.Calls
import Machine.Due
import Machine.Reports

/-!
# When the driver owes the kernel nothing
-/

namespace Machine

open History

namespace State

variable {i : Input} {s : State}

/-- What holds between two steps of what the state waits for. -/
structure Owing (s : State) : Prop where
  ordered : Ordered s
  answers : Answers s none
  tracked : Tracked s none
  reported : Reported s
  settled : Settled s
  chained : Chained s
  said : Said s
  quieted : Quieted s
  recoveries : ∀ call, s.Recovers call → Recovery s.log call
  leaving : s.Leaving → Open (fun e => ∃ cause, e = .effect (.closeChildren cause))
    (· = .input .childrenClosed) s.log
  starts : ∀ op, s.Starting op → ∃ i, .input i ∈ s.log ∧ i.Starts op
  runs : s.phase = .running → PolicyRuns s.log
  waits : ∀ op, (∃ w ∈ s.waits, w.op = op) → ∃ how, .input (.receive op how) ∈ s.log
  interrupts : ∀ op, s.Interrupted op → ∃ i, .input i ∈ s.log ∧ i.Interrupts op

theorem Owing.new (keepParked : Bool) : Owing (.new keepParked) where
  ordered := .new _
  answers := .new _
  tracked := .new _
  reported := .new _
  settled := .new _
  chained := .new _
  said := .new _
  quieted := .new _
  recoveries := by simp [Recovers, State.new]
  leaving := by simp [Leaving, State.new]
  starts := by simp [Starting, State.new, thens]
  runs := by simp [State.new]
  waits := by simp [State.new]
  interrupts := by simp [Interrupted, State.new]

/-- What the input itself returned last was returned after it. -/
theorem step_last (g : Good s) (c : i.Counted) {e : Event}
    (h : ((s.arrive i).take i).log.getLast? = some e) (he : e.isEffect) (hi : i.ticket = none) :
    ∃ es, (s.step i).log = s.log ++ .input i :: es ∧ (∀ x ∈ es, x.isEffect) ∧ e ∈ es := by
  have fresh := s.fresh_of hi
  obtain ⟨n, m, a⟩ := take_acts g fresh
  obtain ⟨es1, h1, e1⟩ := a.returns
  obtain ⟨es2, h2, e2⟩ := (walk_settle (g.take c fresh)).returns
  refine ⟨es1 ++ es2, by rw [step_fresh hi, h2, h1]; simp [State.arrive], by grind, ?_⟩
  rcases List.eq_nil_or_concat es1 with rfl | ⟨es, x, rfl⟩
  · rw [h1] at h
    simp only [State.arrive, List.append_nil, List.getLast?_concat, Option.some.injEq] at h
    subst h
    simp [Event.isEffect] at he
  · rw [h1, List.concat_eq_append, ← List.append_assoc, List.getLast?_concat] at h
    cases h
    simp

theorem Owing.step (k : Owing s) (g : Good s) (c : i.Counted) : Owing (s.step i) where
  ordered := k.ordered.step g c
  answers := k.answers.step g c
  tracked := k.tracked.step g c
  reported := k.reported.step g c
  settled := k.settled.step k.ordered g c
  chained := k.chained.step k.answers g c
  said := k.said.step g c
  quieted := k.quieted.step k.ordered g c
  recoveries := fun call => recovery_step g c (k.recoveries call)
  leaving := by
    intro h
    rcases leaving_step g c h with ⟨h, hi⟩ | ⟨rfl, cause, h⟩
    · exact Open.step (k.leaving h) g c (by simp [hi]) (by rintro e rfl; rfl)
    · obtain ⟨es, hl, he, hm⟩ := step_last g c h rfl rfl
      rw [hl, List.append_cons]
      refine Open.now hm ⟨cause, rfl⟩ fun e h => ?_
      rintro rfl
      simpa [Event.isEffect] using he _ h
  starts := by
    intro op h
    rcases starting_step g c h with h | h
    · obtain ⟨j, h1, h2⟩ := k.starts op h
      exact ⟨j, input_step g c (.inl h1), h2⟩
    · exact ⟨i, input_step g c (.inr rfl), h⟩
  runs := by
    intro h
    rcases running_step g c h with ⟨h, hi⟩ | ⟨rfl, op, after, next, hw, hn, h⟩
    · have o := Open.step (k.runs h) g c (by simp [hi]) (by rintro e rfl; rfl)
      refine o.mono ?_
      rintro e ⟨op, j, h1, h2⟩
      exact ⟨op, j, input_step g c (.inl h1), h2⟩
    · obtain ⟨es, hl, he, hm⟩ := step_last g c h rfl rfl
      obtain ⟨j, h1, h2⟩ := k.starts op (by
        unfold Starting; rcases hn with rfl | rfl <;> simp [thens, hw])
      have h3 := input_step g c (.inl h1)
      unfold PolicyRuns
      generalize hlog : (s.step _).log = log at h3 ⊢
      have : Open (fun e => ∃ op i, .input i ∈ log ∧ i.Starts op ∧
          e = .effect (.reply op (.ok .completed))) (· = .input .returned)
          ((s.log ++ [.input (.written .durable)]) ++ es) := by
        refine Open.now hm ⟨op, j, h3, h2, rfl⟩ fun e h => ?_
        rintro rfl
        simpa [Event.isEffect] using he _ h
      rwa [← List.append_cons, ← hl, hlog] at this
  waits := by
    intro op h
    rcases waits_step g c h with h | ⟨how, rfl⟩
    · exact (k.waits op h).imp fun _ h => input_step g c (.inl h)
    · exact ⟨how, input_step g c (.inr rfl)⟩
  interrupts := by
    intro op h
    rcases interrupted_step g c h with h | h
    · obtain ⟨j, h1, h2⟩ := k.interrupts op h
      exact ⟨j, input_step g c (.inl h1), h2⟩
    · exact ⟨i, input_step g c (.inr rfl), h⟩

/-! ### Nothing outstanding -/

/-- What the state is when all is answered: the policy runs between two operations, or there is no
work at all. -/
structure Rests (s : State) : Prop where
  writing : s.writing = none
  queue : s.queue = []
  op : s.op = .none
  pending : s.pending = []
  samples : s.samples = []
  resume : s.resume = none
  telling : s.telling = []
  phase : s.phase = .new ∨ s.phase = .running ∨ s.phase = .over

theorem Owing.rests (k : Owing s) (g : Good s) (a : Answered.All s.log) : s.Rests := by
  have hw : s.writing = none := by
    cases h : s.writing with
    | none => rfl
    | some w =>
      obtain ⟨items, h1, -⟩ := k.reported.aloft w h
      rw [a.write] at h1
      simp at h1
  have hq := k.settled.queue hw
  have ht : s.thens = [] := by simp [thens, hw, hq]
  have chains : ∀ op, ¬ s.Chains op := fun op h => a.chains op (k.chained.chains op h)
  have ends := g.sound.ends
  have ho : s.op = .none := by
    cases h : s.op with
    | none => rfl
    | context op cut => exact absurd (.inl ⟨cut, h⟩) (chains op)
    | call op cut => exact absurd (.inr (.inl ⟨cut, h⟩)) (chains op)
    | writing op => simp [ht, h, ending] at ends
    | reporting => simp [ht, h, ending] at ends
    | dispatch op max =>
      obtain ⟨c, cs, hc⟩ := List.exists_cons_of_ne_nil (k.settled.dispatch op max h)
      cases he : c.ended with
      | true =>
        have h1 := g.sound.callEnded c (by simp [hc]) he
        rw [g.sound.callWrites c (by simp [hc]), ht] at h1
        simp at h1
      | false =>
        have h1 := k.tracked.live
        rw [a.calls] at h1
        simp [live, h, hc, he] at h1
  have hs : s.samples = [] := by
    refine List.eq_nil_iff_forall_not_mem.mpr fun x hx => ?_
    cases he : x.ended with
    | true => simpa [ht] using k.said.samples x hx he
    | false => exact chains x.op (.inr (.inr ⟨x, hx, rfl, he⟩))
  have hr : s.resume = none := by
    cases h : s.resume with
    | none => rfl
    | some r =>
      obtain ⟨c, cs, hc⟩ := List.exists_cons_of_ne_nil (k.settled.resume r h)
      exact absurd (k.recoveries c ⟨r, h, by simp [hc]⟩) (a.recoveries c)
  refine ⟨hw, hq, ho, ?_, hs, hr, ?_, ?_⟩
  · refine Classical.byContradiction fun h => ?_
    rcases k.settled.pending h with h | h
    · exact h ho
    · exact h hs
  · refine Classical.byContradiction fun h => ?_
    have := g.sound.telling h
    simp [ho] at this
  · have hp := g.sound.phase
    cases h : s.phase <;> rw [h] at hp
    case starting =>
      obtain ⟨-, -, -, -, h1 | ⟨-, t, h1, -⟩⟩ := hp
      · simp [hr] at h1
      · simp [ht] at h1
    case finishing =>
      cases hc : s.childrenClosed with
      | true => exact absurd ho (k.settled.finishing h hc)
      | false => exact absurd (k.leaving ⟨h, hc⟩) a.children
    case closing => simpa [ht] using k.settled.closing h
    all_goals simp

/-- Then only those who wait for input, and interrupts, are owed an answer. -/
theorem Rests.owed (k : Rests s) {op : Nat} (h : op ∈ s.owed none) :
    (∃ w ∈ s.waits, w.op = op) ∨ s.Interrupted op := by
  unfold State.owed at h
  simp only [thens, k.writing, k.queue, k.op, k.pending, k.samples, k.resume, k.telling] at h
  unfold Interrupted
  simp at h ⊢
  grind

end State
end Machine
