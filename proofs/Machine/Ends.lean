import Machine.Calls
import Machine.Chains
import Machine.Finishes
import Machine.Winds

/-!
# What the kernel asks for after a stop is bounded by what came before it
-/

namespace Machine

open History

theorem requests_append (a b : List Event) : requests (a ++ b) = requests a + requests b := by
  simp [requests]

/-- Only one event of a log fits, so what is before and after it is the same. -/
theorem split_unique {p : Event → Bool} {a b c d : List Event} {x y : Event}
    (e : a ++ x :: b = c ++ y :: d) (hy : p y = true)
    (ha : ∀ z ∈ a, p z = false) (hb : ∀ z ∈ b, p z = false) : a = c ∧ x = y ∧ b = d := by
  rcases List.append_eq_append_iff.mp e with ⟨l, rfl, h⟩ | ⟨l, rfl, h⟩
  · cases l with
    | nil => simp at h; simp [h]
    | cons z l =>
      simp only [List.cons_append, List.cons.injEq] at h
      have := hb y (by simp [h.2])
      simp [hy] at this
  · cases l with
    | nil => simp at h; simp [h]
    | cons z l =>
      simp only [List.cons_append, List.cons.injEq] at h
      have := ha y (by simp [h.1])
      simp [hy] at this

namespace State

variable {i : Input} {n m : Nat} {s s' : State} {h h' : Option Held}

theorem _root_.Machine.Acts.winds (a : Acts i n m s h s' h') (k : Cut s) (q : Sound s)
    (h1 : ∀ op, i ≠ .record op) (h2 : i ≠ .returned) :
    Cut s' ∧ asks s'.log + s'.toAsk h' ≤ asks s.log + s.toAsk h := by
  induction a with
  | refl => exact ⟨k, Nat.le_refl _⟩
  | snoc a b ih =>
    obtain ⟨k', l⟩ := ih k q
    exact ⟨k'.act b, Nat.le_trans (Act.winds b k' (q.acts a) h1 h2) l⟩
  | weaken _ _ _ ih => exact ih k q

theorem returned_winds (k : Cut s) (q : Sound s) :
    Cut s.returned ∧ asks s.returned.log + s.returned.toAsk none ≤ asks s.log + s.toAsk none := by
  by_cases hp : s.phase = .running
  · rw [returned_eq q hp]
    have hs := k.stop
    have calls : ∀ cs : List Call, (∀ c ∈ cs, c.ended = false → c.cut = true) →
        ∀ c ∈ cs.map (fun c => { c with cut := c.cut || !c.ended }), c.ended = false →
          c.cut = true := by
      intro cs _ c hc he
      obtain ⟨d, -, rfl⟩ := List.mem_map.mp hc
      simp_all
    cases ho : s.op <;> by_cases hd : s.dropped = true <;>
      simp only [hd, abortCalls_eq, leave, ho, forgetInterrupts, forgetInterrupt, say, sayAll] <;>
      refine ⟨⟨hs, k.resume, ?_⟩, ?_⟩
    all_goals first
      | exact k.calls
      | exact calls _ k.calls
      | (simp only [toAsk, thens, hp, ho]
         have := dropAll_length s.pending
         weigh
         simp only [List.countP_map, Function.comp_def, Event.isAsk, ite_true]
         omega)
  · rw [returned, ite_eq_left hp]
    exact ⟨k, Nat.le_refl _⟩

theorem toAsk_held (s : State) (h : Option Held) :
    s.toAsk h = s.toAsk none + h.toList.countP (·.request.isSome) := by
  simp [toAsk]; omega

/-- What an input does after the stop asks for no more than there was to ask for, but for what the
input itself requests. -/
theorem take_winds (k : Cut s) (g : Good s) (fresh : ¬ s.Stale i) :
    Cut ((s.arrive i).take i) ∧ asks ((s.arrive i).take i).log + ((s.arrive i).take i).toAsk none ≤
      asks s.log + s.toAsk none + requests [.input i] := by
  have ha : asks (s.arrive i).log = asks s.log := by simp [State.arrive, asks_append, Event.isAsk]
  have q : Sound (s.arrive i) := g.sound.arrive _ _
  have ka : Cut (s.arrive i) := ⟨k.stop, k.resume, k.calls⟩
  have kt : (s.arrive i).toAsk none = s.toAsk none := rfl
  by_cases h1 : ∃ op, i = .record op
  · obtain ⟨op, rfl⟩ := h1
    rw [← ha, ← kt]
    generalize s.arrive (.record op) = t at *
    simp only [State.take, record]
    have hr : requests [.input (.record op)] = 1 := rfl
    rw [hr]
    repeat' split
    · exact ⟨⟨ka.stop, ka.resume, ka.calls⟩, by
        simp [tell, say, asks_append, Event.isAsk, toAsk, thens]⟩
    · exact ⟨⟨ka.stop, ka.resume, ka.calls⟩, by
        simp [tell, say, asks_append, Event.isAsk, toAsk, thens]⟩
    · refine ⟨⟨ka.stop, ka.resume, ka.calls⟩, ?_⟩
      simp only [toAsk, enqueue, thens]
      weigh
      omega
  by_cases h2 : i = .returned
  · subst h2
    obtain ⟨h1, h2⟩ := returned_winds ka q
    exact ⟨h1, by rw [ha] at h2; exact Nat.le_trans h2 (Nat.le_add_right _ _)⟩
  · obtain ⟨n, m, a⟩ := take_acts g fresh
    obtain ⟨h3, h4⟩ := a.winds ka q (by simpa using h1) h2
    refine ⟨h3, Nat.le_trans h4 ?_⟩
    rw [ha]
    have : (s.arrive i).toAsk i.held ≤ s.toAsk none + requests [.input i] := by
      have e := (s.arrive i).toAsk_held i.held
      rw [kt] at e
      rw [e]
      refine Nat.add_le_add_left ?_ _
      cases i <;> simp [Input.held, requests, Event.isRequest, Pending.held]
    omega

theorem settle_winds (k : Cut s) (g : Good s) :
    Cut s.settle ∧ asks s.settle.log + s.settle.toAsk none ≤ asks s.log + s.toAsk none :=
  (walk_settle g).winds k g.sound (by simp) (by simp)

/-! ### The stop -/

theorem asks_stopped {cause : Cause} (h1 : s.stop = none) (h2 : ¬ s.Ending) (q : Sound s) :
    Cut (s.stopped cause) ∧ asks (s.stopped cause).log = asks s.log ∧
      (s.stopped cause).toAsk none ≤ s.toAsk none := by
  simp only [Ending, not_or] at h2
  unfold stopped
  rw [ite_eq_right (by simp [h1, h2])]
  have calls : (∀ op max, s.op ≠ .dispatch op max) → s.calls = [] := fun hn =>
    Classical.byContradiction fun h => by
      obtain ⟨op, max, ho⟩ := q.calls h; exact hn op max ho
  have hc : ∀ c ∈ s.calls.map (fun c => { c with cut := c.cut || !c.ended }), c.ended = false →
      c.cut = true := by
    intro c hc he
    obtain ⟨d, -, rfl⟩ := List.mem_map.mp hc
    simp_all
  have cut : ∀ op : Op, asks (match op with
      | .context op false | .call op false => [.effect (.abort op cause)]
      | _ => []) = 0 := by intro op; split <;> simp [isAsk_eq]
  simp only [endWaits_eq, abort, abortSamples, abortOp, abortCalls_eq, forgetInterrupts,
    forgetInterrupt, say, sayAll, over, tell]
  cases ho : s.op <;> cases hr : s.resume <;> simp only
  all_goals
    refine ⟨⟨rfl, by first | exact hr | rfl, ?_⟩, ?_, ?_⟩
    · first
      | exact hc
      | (rw [calls (by simp [ho])]; simp)
    · weigh
      try exact Nat.add_eq_left.mpr (cut _)
    · simp only [toAsk, thens, ho, opDue_eq, List.countP_map, Function.comp_def, endDue_eq]
      omega

/-- There is no more to ask for than the state weighs. -/
theorem toAsk_le (q : Sound s) : s.toAsk none ≤ s.load 0 none + s.live.length + 3 := by
  have h1 : s.thens.countP (·.lands) ≤ s.thens.length := List.countP_le_length
  have h0 := pending_load s.pending
  have h2 : s.thens.length = s.writing.toList.length + s.queue.length := by
    simp [thens]; cases s.writing <;> rfl
  have h3 : endDue (s.thens.count .finished) s.phase ≤ 2 := by
    cases s.phase <;> simp [endDue]; omega
  have h4 : opDue s.op ≤ s.op.load := by cases s.op <;> simp [opDue, Op.load]
  have h5 : s.landed.toList.length ≤ 1 := by cases s.landed <;> simp
  have h6 : s.calls.countP (!·.ended) = s.live.length := by
    unfold live
    split
    · simp [List.countP_eq_length_filter]
    · rename_i hn
      have : s.calls = [] := Classical.byContradiction fun h => by
        obtain ⟨op, max, ho⟩ := q.calls h; exact hn op max ho
      simp [this]
  simp only [toAsk, load, held, Option.toList_none, List.countP_nil, Option.isSome_none,
    Bool.false_eq_true, ite_false]
  omega

/-- What the kernel asked for since the stop, and may still ask for. -/
def Winding (s : State) : Prop := s.stop.isSome → ∃ past cause rest,
  s.log = past ++ .effect (.stopped cause) :: rest ∧ (∀ e ∈ past, e.isStopped = false) ∧
    (∀ e ∈ rest, e.isStopped = false) ∧ s.Cut ∧
      asks rest + s.toAsk none ≤ 26 * steps past + (running past).length + requests rest

theorem Winding.new (keepParked : Bool) : Winding (.new keepParked) := by
  simp [Winding, State.new]

theorem steps_append (a b : List Event) : steps (a ++ b) = steps a + steps b := by
  induction a with
  | nil => simp [steps]
  | cons e a ih => cases e <;> simp [steps, ih]; omega

theorem Winding.step (k : Winding s) (kept : Kept s) (t : Tracked s none) (cl : Closing s)
    (c : i.Counted) : Winding (s.step i) := by
  have g := kept.good
  have q : Sound (s.arrive i) := g.sound.arrive _ _
  rcases step_eq s i with ⟨-, h⟩ | ⟨fresh, h⟩ <;> rw [h]
  · intro hs
    obtain ⟨past, cause, rest, h1, h2, h3, h4, h5⟩ := k hs
    refine ⟨past, cause, rest ++ [.input i, .effect (.refused .usedTicket)], by simp [say, h1], h2,
      ?_, ⟨h4.stop, h4.resume, h4.calls⟩, ?_⟩
    · intro e he
      rcases List.mem_append.mp he with he | he
      · exact h3 e he
      · simp at he; rcases he with rfl | rfl <;> rfl
    · rw [asks_append, requests_append]
      show asks rest + 0 + s.toAsk none ≤ _
      omega
  have us := (walk_settle (g.take c fresh)).unstopped (by simp)
  obtain ⟨u1, es2, u2, u3⟩ := us
  intro hs
  rw [u1] at hs
  cases hst : s.stop with
  | some cause0 =>
    obtain ⟨past, cause, rest, h1, h2, h3, h4, h5⟩ := k (by simp [hst])
    obtain ⟨h6, h7⟩ := take_winds h4 g fresh
    obtain ⟨h8, h9⟩ := settle_winds h6 (g.take c fresh)
    have more : ∃ es, ((s.arrive i).take i).log = (s.arrive i).log ++ es ∧
        ∀ e ∈ es, e.isEffect = true ∧ e.isStopped = false := by
      by_cases hi : ∃ c, i = .stop c
      · obtain ⟨x, rfl⟩ := hi
        have : (s.arrive (.stop x)).stop.isSome := by simp [State.arrive, hst]
        exact ⟨[], by simp [take, stopped, this], by simp⟩
      · obtain ⟨n, m, a⟩ := take_acts g fresh
        exact (a.unstopped (by simpa using hi)).2
    obtain ⟨es1, l1, l2⟩ := more
    have hl : ((s.arrive i).take i).settle.log = s.log ++ .input i :: (es1 ++ es2) := by
      rw [u2, l1]; simp [State.arrive]
    refine ⟨past, cause, rest ++ .input i :: (es1 ++ es2), by rw [hl, h1]; simp, h2, ?_, h8, ?_⟩
    · intro e he
      rcases List.mem_append.mp he with he | he
      · exact h3 e he
      · rcases List.mem_cons.mp he with rfl | he
        · rfl
        · rcases List.mem_append.mp he with he | he
          · exact (l2 e he).2
          · exact (u3 e he).2
    · have h10 := Nat.le_trans h9 h7
      rw [hl, asks_append] at h10
      have h11 : requests (.input i :: (es1 ++ es2)) ≥ requests [.input i] := by
        rw [← List.singleton_append, requests_append]; omega
      rw [asks_append, requests_append]
      omega
  | none =>
    by_cases hi : ∃ c, i = .stop c
    · obtain ⟨cause, rfl⟩ := hi
      by_cases he : s.Ending
      · have : ((s.arrive (.stop cause)).take (.stop cause)).stop = none := by
          have : (s.arrive (.stop cause)).phase = .closing ∨
            (s.arrive (.stop cause)).phase = .over := he
          rw [take, stopped, ite_eq_left (.inr this)]
          exact hst
        rw [this] at hs
        simp at hs
      · obtain ⟨-, es1, l1, l2⟩ := stopped_log (s := s.arrive (.stop cause)) (cause := cause) hst he
        obtain ⟨c1, c2, c3⟩ := asks_stopped (s := s.arrive (.stop cause)) (cause := cause) hst he q
        obtain ⟨h8, h9⟩ := settle_winds (s := (s.arrive (.stop cause)).take (.stop cause)) c1
          (g.take c fresh)
        have hl : ((s.arrive (.stop cause)).take (.stop cause)).settle.log =
            s.log ++ [.input (.stop cause)] ++ .effect (.stopped cause) :: (es1 ++ es2) := by
          rw [u2]
          simp only [take]
          rw [l1]; simp [State.arrive]
        refine ⟨_, cause, es1 ++ es2, hl, ?_, ?_, h8, ?_⟩
        · intro e he
          rcases List.mem_append.mp he with he | he
          · refine Bool.eq_false_iff.mpr fun hc => ?_
            unfold Event.isStopped at hc
            split at hc
            · rename_i c'
              have h1 := cl.stop
              rw [hst] at h1
              have := List.findSome?_eq_none_iff.mp h1.symm _ he
              simp at this
            · simp at hc
          · cases List.mem_singleton.mp he; rfl
        · intro e he
          rcases List.mem_append.mp he with he | he
          · exact (l2 e he).2
          · exact (u3 e he).2
        · have h1 := toAsk_le g.sound
          have h2 := kept.load
          have h3 : (running (s.log ++ [.input (.stop cause)])).length = s.live.length := by
            rw [← t.live]; simp [running]
          have h4 : steps (s.log ++ [.input (.stop cause)]) = steps s.log + 1 := by
            rw [steps_append]; rfl
          rw [hl, asks_append] at h9
          have h5 : (s.arrive (.stop cause)).toAsk none = s.toAsk none := rfl
          have h6 : asks (s.arrive (.stop cause)).log =
              asks (s.log ++ [.input (.stop cause)]) := rfl
          have h7 : asks (.effect (.stopped cause) :: (es1 ++ es2)) = asks (es1 ++ es2) := by
            simp [Event.isAsk]
          rw [h7] at h9
          simp only [take] at h9 ⊢
          rw [h3, h4]
          omega
    · obtain ⟨n, m, a⟩ := take_acts g fresh
      have := (a.unstopped (by simpa using hi)).1
      rw [this] at hs
      simp [State.arrive, hst] at hs

end State
end Machine
