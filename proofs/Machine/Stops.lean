import Machine.Writes

/-!
# What becomes of a stop
-/

namespace Machine

open History

def Event.isStopped : Event → Bool
  | .effect (.stopped _) => true
  | _ => false

theorem recorded_append {a b : List Event} : recorded (a ++ b) = (recorded a).or (recorded b) := by
  simp [recorded, List.findSome?_append]

theorem recorded_none {es : List Event} (h : ∀ e ∈ es, e.isStopped = false) :
    recorded es = none := by
  rw [recorded, List.findSome?_eq_none_iff]
  intro e he
  have := h e he
  unfold Event.isStopped at this
  split at this <;> simp_all

namespace State

variable {i : Input} {n m : Nat} {s s' : State} {h h' : Option Held}

/-- The agent's work is over, or its last write is due. -/
def Ending (s : State) : Prop := s.phase = .closing ∨ s.phase = .over

/-- What an action adds to the log beside a recorded stop. -/
theorem _root_.Machine.Act.stopping (a : Act i n m s h s' h') :
    (s'.stop = s.stop ∧ ∃ es, s'.log = s.log ++ es ∧
      ∀ e ∈ es, e.isEffect = true ∧ e.isStopped = false) ∨
      ∃ cause, i = .stop cause ∧ s.Fresh i ∧ s.stop = none ∧ ¬ s.Ending ∧
        s'.stop = some cause ∧ s'.log = s.log ++ [.effect (.stopped cause)] := by
  acts a
  case stop h1 h2 h3 h4 h5 =>
    exact .inr ⟨_, h1, h2, h3, by simp [Ending, h4, h5], rfl, rfl⟩
  all_goals
    refine .inl ⟨by trivial, ?_⟩
    first
    | exact ⟨[], (List.append_nil _).symm, by simp⟩
    | (refine ⟨_, by (try simp only [List.append_assoc]); rfl, ?_⟩
       simp [Event.isEffect, Event.isStopped]; done)
    | (refine ⟨_, by (try simp only [List.append_assoc]); rfl, ?_⟩
       grind [Event.isEffect, Event.isStopped])

theorem Closes.starts {ts : List Then} (c : Closes ts) : ∀ t ∈ ts, t.isStart = false := by
  induction ts with
  | nil => simp
  | cons t ts ih =>
    unfold Closes at c
    split at c
    · subst t c; simp [Then.isStart]
    · intro u hu
      rcases List.mem_cons.mp hu with rfl | hu
      · have := c.1; cases u <;> simp_all [Then.isRecord, Then.isStart]
      · exact ih c.2 u hu

theorem _root_.Machine.Act.ending (a : Act i n m s h s' h') (k : Sound s) (he : s.Ending) :
    s'.Ending := by
  have h1 := k.phase
  unfold Ending at he ⊢
  have h4 : s.op = .none := by
    rcases he with h | h <;> rw [h] at h1 <;> exact h1.1.op
  have h5 : s.resume = none := by
    rcases he with h | h <;> rw [h] at h1 <;> exact h1.2.1
  have h6 : ∀ t ∈ s.thens, t.isStart = true → False := by
    intro t ht hs
    rcases he with h | h <;> rw [h] at h1 <;> simp only [InPhase] at h1
    · rcases h1.2.2 with h2 | ⟨-, h2⟩
      · simp [h2.starts t ht] at hs
      · have := h2 t ht
        cases t <;> simp_all [Then.isRecord, Then.isStart]
    · simp [h1.2.2.1] at ht
  acts a
  case started ho _ hw =>
    rename_i next _ _
    exact (h6 next (by simp [hw]) (by rcases ho with rfl | rfl <;> rfl)).elim
  all_goals grind

/-- Why the agent ends, as the log shows it. -/
structure Begun (s : State) : Prop where
  closed : s.childrenClosed = true → .input .childrenClosed ∈ s.log
  closing : s.phase = .closing → .input .childrenClosed ∈ s.log ∨ s.failed = true
  over : s.phase = .over → ∃ journaled, .effect (.over journaled) ∈ s.log

theorem Begun.act (b : Begun s) (a : Act i n m s h s' h') : Begun s' := by
  obtain ⟨b1, b2, b3⟩ := b
  obtain ⟨es, hl, -⟩ := a.returns
  have mem : ∀ e ∈ s.log, e ∈ s'.log := fun e he => by rw [hl]; simp [he]
  refine ⟨fun hc => ?_, fun hp => ?_, fun hp => ?_⟩
  · have : s.childrenClosed = true ∨ .input .childrenClosed ∈ s.log := by
      clear hl mem
      acts a <;> grind
    exact mem _ (this.elim b1 id)
  · have : s.phase = .closing ∧ (s.failed = true → s'.failed = true) ∨
        s.childrenClosed = true ∨ s'.failed = true := by
      clear hl mem
      acts a <;> grind
    rcases this with ⟨h1, h2⟩ | h1 | h1
    · exact (b2 h1).imp (mem _) h2
    · exact .inl (mem _ (b1 h1))
    · exact .inr h1
  · have : s.phase = .over ∨ ∃ j, .effect (.over j) ∈ s'.log := by
      clear hl mem
      acts a <;> grind
    rcases this with h1 | h1
    · obtain ⟨j, h1⟩ := b3 h1; exact ⟨j, mem _ h1⟩
    · exact h1

/-- After any other input nothing records a stop. -/
theorem _root_.Machine.Acts.unstopped (a : Acts i n m s h s' h') (hi : ∀ c, i ≠ .stop c) :
    s'.stop = s.stop ∧ ∃ es, s'.log = s.log ++ es ∧
      ∀ e ∈ es, e.isEffect = true ∧ e.isStopped = false := by
  induction a with
  | refl => exact ⟨rfl, [], by simp⟩
  | snoc _ b ih =>
    obtain ⟨h1, es, h2, h3⟩ := ih
    rcases b.stopping with ⟨g1, es', g2, g3⟩ | ⟨c, hc, -⟩
    · exact ⟨g1.trans h1, es ++ es', by rw [g2, h2, List.append_assoc],
        fun e he => (List.mem_append.mp he).elim (h3 e) (g3 e)⟩
    · exact absurd hc (hi c)
  | weaken _ _ _ ih => exact ih

/-- What a stop does first, unless there was one or the agent is ending. -/
theorem stopped_log {cause : Cause} (h1 : s.stop = none) (h2 : ¬ s.Ending) :
    (s.stopped cause).stop = some cause ∧ ∃ es,
      (s.stopped cause).log = s.log ++ .effect (.stopped cause) :: es ∧
        ∀ e ∈ es, e.isEffect = true ∧ e.isStopped = false := by
  simp only [Ending, not_or] at h2
  unfold stopped
  rw [ite_eq_right (by simp [h1, h2])]
  have a := ((walk_abort (i := .deliver)
    (s := ({ s with stop := some cause } : State).say (.stopped cause)) cause).trans
    Act.forgetInterrupts.one).trans (Act.endWaits (.stopped cause)).one
  have key : ∀ {t n m}, Acts .deliver n m
      (({ s with stop := some cause } : State).say (.stopped cause)) none t none →
      t.stop = some cause ∧ ∃ es, t.log = s.log ++ .effect (.stopped cause) :: es ∧
        ∀ e ∈ es, e.isEffect = true ∧ e.isStopped = false := by
    intro t n m a
    obtain ⟨h1, es, h2, h3⟩ := a.unstopped (by simp)
    exact ⟨h1, es, by simp [h2, say], h3⟩
  simp only
  split
  · exact key a
  · exact key (a.trans (Act.stopResume ‹_› (key a).1).one)

/-- The input `i` records its stop. -/
def Stopping (s : State) (i : Input) (cause : Cause) : Prop :=
  i = .stop cause ∧ s.stop = none ∧ ¬ s.Ending

/-- What a step does about stops. -/
theorem Good.stops (g : Good s) (c : i.Counted) :
    ∃ es, (s.step i).log = s.log ++ .input i :: es ∧ (∀ e ∈ es, e.isEffect = true) ∧
      ((∃ cause es', s.Stopping i cause ∧ es = .effect (.stopped cause) :: es' ∧
          (∀ e ∈ es', e.isStopped = false) ∧ (s.step i).stop = some cause) ∨
        (∀ cause, ¬ s.Stopping i cause) ∧ (∀ e ∈ es, e.isStopped = false) ∧
          (s.step i).stop = s.stop) := by
  rcases step_eq s i with ⟨⟨op, ht, -⟩, h⟩ | ⟨-, h⟩ <;> rw [h]
  · refine ⟨[.effect (.refused .usedTicket)], by simp [State.say], by simp [Event.isEffect],
      .inr ⟨?_, by
      simp [Event.isStopped], rfl⟩⟩
    rintro cause ⟨rfl, -⟩
    simp [Input.ticket] at ht
  · obtain ⟨h1, es, h2, h3⟩ := (walk_settle (g.take c)).unstopped (by simp)
    by_cases hi : ∃ cause, i = .stop cause
    · obtain ⟨cause, rfl⟩ := hi
      by_cases hs : s.stop = none ∧ ¬ s.Ending
      · obtain ⟨g1, es', g2, g3⟩ := stopped_log (s := s.arrive (.stop cause)) (cause := cause)
          hs.1 hs.2
        refine ⟨.effect (.stopped cause) :: (es' ++ es), ?_, ?_, .inl ⟨cause, es' ++ es, ⟨rfl, hs⟩,
          rfl, ?_, ?_⟩⟩
        · rw [h2]
          show (s.arrive _ |>.stopped cause).log ++ es = _
          rw [g2]
          simp [State.arrive]
        · simp only [List.mem_cons, List.mem_append]
          rintro e (rfl | he | he)
          · rfl
          · exact (g3 e he).1
          · exact (h3 e he).1
        · intro e he
          exact (List.mem_append.mp he).elim (fun he => (g3 e he).2) fun he => (h3 e he).2
        · rw [h1]; exact g1
      · have he : (s.arrive (.stop cause)).take (.stop cause) = s.arrive (.stop cause) := by
          show stopped _ _ = _
          unfold stopped
          rw [ite_eq_left]
          simp only [State.arrive, Ending, not_and, Decidable.not_not] at hs ⊢
          cases hc : s.stop with
          | none => exact .inr (hs hc)
          | some _ => simp
        rw [he] at h1 h2 ⊢
        refine ⟨es, by rw [h2]; simp [State.arrive], fun e he => (h3 e he).1, .inr ⟨?_, fun e he =>
          (h3 e he).2, h1⟩⟩
        rintro cause ⟨-, h⟩
        exact hs h
    · have hi : ∀ c, i ≠ .stop c := fun c hc => hi ⟨c, hc⟩
      have key : ((s.arrive i).take i).stop = s.stop ∧
          ∃ es, ((s.arrive i).take i).log = s.log ++ .input i :: es ∧
            ∀ e ∈ es, e.isEffect = true ∧ e.isStopped = false := by
        have key : ∀ {n m h t h'}, Acts i n m (s.arrive i) h t h' → t.stop = s.stop ∧
            ∃ es, t.log = s.log ++ .input i :: es ∧
              ∀ e ∈ es, e.isEffect = true ∧ e.isStopped = false := by
          intro n m h t h' a
          obtain ⟨h1, es, h2, h3⟩ := a.unstopped hi
          exact ⟨h1, es, by simp [h2, State.arrive], h3⟩
        rcases walk_take (i := i) (g.sound.arrive _ _ : Sound (s.arrive i))
          (by simp [State.arrive, Fresh]) with ⟨-, a⟩ | ⟨u, h, n, m, a, -, hu, -, b⟩
        · exact key a
        · exact key (a.one.trans b)
      obtain ⟨g1, es', g2, g3⟩ := key
      refine ⟨es' ++ es, by rw [h2, g2]; simp, ?_, .inr ⟨fun c hc => hi c hc.1, ?_, h1.trans g1⟩⟩
      · exact fun e he => (List.mem_append.mp he).elim (fun h => (g3 e h).1) fun h => (h3 e h).1
      · exact fun e he => (List.mem_append.mp he).elim (fun h => (g3 e h).2) fun h => (h3 e h).2

theorem Begun.input (b : Begun s) (i : Input) (ticket : Nat) :
    Begun { s with log := s.log ++ [.input i], ticket := ticket } where
  closed hc := List.mem_append_left _ (b.closed hc)
  closing hp := (b.closing hp).imp_left (List.mem_append_left _)
  over hp := (b.over hp).imp fun _ => List.mem_append_left _

theorem Begun.step (b : Begun s) (g : Good s) (c : i.Counted) :
    Begun (s.step i) ∧ (s.Ending → (s.step i).Ending) :=
  g.step_ind (P := fun t => Begun t ∧ (s.Ending → t.Ending)) c
    (fun ticket _ => ⟨b.input i ticket, id⟩)
    (fun hi _ a _ => by
      subst hi
      exact ⟨(b.input _ _).act a, a.ending (g.sound.arrive _ _ : Sound (s.arrive _))⟩)
    (fun g _ p a => ⟨p.1.act a, fun h => a.ending g.sound (p.2 h)⟩)

/-- What holds of the stops between two steps. -/
structure Stops (s : State) : Prop where
  begun : Begun s
  recorded : s.stop = recorded s.log
  seen : (∃ c, .input (.stop c) ∈ s.log) → s.stop.isSome = true ∨ s.Ending
  /-- A stop is recorded when it comes, if it is the first. -/
  told : ∀ past cause rest, s.log = past ++ .effect (.stopped cause) :: rest →
    ∃ before, past = before ++ [.input (.stop cause)] ∧ ∀ c, .input (.stop c) ∉ before
  /-- The first is recorded, unless the agent is ending. -/
  first : ∀ past cause rest, s.log = past ++ .input (.stop cause) :: rest →
    (∀ c, .input (.stop c) ∉ past) → (∃ more, rest = .effect (.stopped cause) :: more) ∨
      .input .childrenClosed ∈ past ∨ Failed past ∨ ∃ journaled, .effect (.over journaled) ∈ past

theorem Stops.new (keepParked : Bool) : Stops (.new keepParked) := by
  refine ⟨⟨?_, ?_, ?_⟩, rfl, ?_, ?_, ?_⟩ <;> simp [State.new]

/-- Where an event of a log that grew is. -/
theorem split_append {log es past rest : List Event} {e : Event}
    (h : log ++ es = past ++ e :: rest) :
    (∃ more, log = past ++ e :: more ∧ rest = more ++ es) ∨
      ∃ mid, past = log ++ mid ∧ es = mid ++ e :: rest := by
  rcases List.append_eq_append_iff.mp h with ⟨a, h1, h2⟩ | ⟨a, h1, h2⟩
  · exact .inr ⟨a, h1, h2⟩
  · cases a with
    | nil => exact .inr ⟨[], by simpa using h1.symm, by simpa using h2.symm⟩
    | cons x a =>
      simp only [List.cons_append, List.cons.injEq] at h2
      exact .inl ⟨a, by rw [h1, h2.1], h2.2⟩

theorem Stops.step (k : Stops s) (o : Ordered s) (g : Good s) (c : i.Counted) :
    Stops (s.step i) := by
  obtain ⟨b, he⟩ := k.begun.step g c
  obtain ⟨es, hl, hes, hs⟩ := g.stops c
  have unseen : ∀ c, s.Stopping i c → ∀ c, .input (.stop c) ∉ s.log := by
    rintro c ⟨-, h1, h2⟩ c hc
    rcases k.seen ⟨c, hc⟩ with h | h
    · simp [h1] at h
    · exact h2 h
  have input : ∀ {x}, .input x ∈ (s.step i).log → .input x ∈ s.log ∨ x = i := by
    intro x hx
    rw [hl] at hx
    rcases List.mem_append.mp hx with hx | hx
    · exact .inl hx
    · rcases List.mem_cons.mp hx with hx | hx
      · cases hx; exact .inr rfl
      · simpa [Event.isEffect] using hes _ hx
  refine ⟨b, ?_, ?_, ?_, ?_⟩
  · have h1 : Machine.recorded (.input i :: es) = Machine.recorded es := rfl
    rw [hl, recorded_append, ← k.recorded, h1]
    rcases hs with ⟨c, es', h2, rfl, -, h3⟩ | ⟨-, h2, h3⟩
    · rw [h3, h2.2.1]; rfl
    · rw [h3, recorded_none h2, Option.or_none]
  · rintro ⟨cause, hc⟩
    have kept : s.stop.isSome = true ∨ s.Ending →
        (s.step i).stop.isSome = true ∨ (s.step i).Ending := by
      rintro (h | h)
      · rcases hs with ⟨c, es', h2, -⟩ | ⟨-, -, h3⟩
        · simp [h2.2.1] at h
        · exact .inl (h3 ▸ h)
      · exact .inr (he h)
    rcases input hc with hc | rfl
    · exact kept (k.seen ⟨cause, hc⟩)
    · rcases hs with ⟨c, es', -, -, -, h3⟩ | ⟨h2, -⟩
      · exact .inl (by simp [h3])
      · refine kept ?_
        have := h2 cause
        simp only [Stopping, true_and, not_and, Classical.not_not] at this
        cases hc : s.stop with
        | none => exact .inr (this hc)
        | some _ => exact .inl rfl
  · intro past cause rest h
    rw [hl] at h
    rcases split_append h with ⟨more, h1, -⟩ | ⟨mid, h1, h2⟩
    · exact k.told past cause more h1
    · cases mid with
      | nil => cases h2
      | cons x mid =>
        simp only [List.cons_append, List.cons.injEq] at h2
        obtain ⟨rfl, h2⟩ := h2
        rcases hs with ⟨c, es', h3, rfl, h4, -⟩ | ⟨-, h3, -⟩
        · cases mid with
          | nil =>
            cases h2
            exact ⟨s.log, by rw [h1, h3.1], unseen _ h3⟩
          | cons y mid =>
            simp only [List.cons_append, List.cons.injEq] at h2
            simpa [Event.isStopped] using h4 (.effect (.stopped cause)) (by simp [h2.2])
        · simpa [Event.isStopped] using h3 (.effect (.stopped cause)) (by simp [h2])
  · intro past cause rest h hn
    rw [hl] at h
    rcases split_append h with ⟨more, h1, rfl⟩ | ⟨mid, h1, h2⟩
    · exact (k.first past cause more h1 hn).imp_left fun ⟨m, hm⟩ =>
        ⟨m ++ .input i :: es, by simp [hm]⟩
    · cases mid with
      | nil =>
        simp only [List.append_nil] at h1
        cases h2
        subst h1
        rcases hs with ⟨c, es', h3, rfl, -⟩ | ⟨h2, -⟩
        · cases h3.1; exact .inl ⟨es', rfl⟩
        · right
          have h3 := h2 cause
          simp only [Stopping, true_and, not_and, Classical.not_not] at h3
          have hstop : s.stop = none := by
            cases hc : s.stop with
            | none => rfl
            | some c =>
              have h4 := k.recorded
              rw [hc] at h4
              obtain ⟨e, he, h5⟩ := List.exists_of_findSome?_eq_some h4.symm
              obtain ⟨before, more, hm⟩ := List.append_of_mem he
              split at h5 <;> cases h5
              obtain ⟨b, rfl, -⟩ := k.told before c more hm
              exact absurd (by rw [hm]; simp) (hn c)
          rcases h3 hstop with h4 | h4
          · exact (k.begun.closing h4).imp_right fun h => .inl (o.disciplined.failure h)
          · exact .inr (.inr (k.begun.over h4))
      | cons x mid =>
        simp only [List.cons_append, List.cons.injEq] at h2
        simpa [Event.isEffect] using hes (.input (.stop cause)) (by simp [h2.2])

end State
end Machine
