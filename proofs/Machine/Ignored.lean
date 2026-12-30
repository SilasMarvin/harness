import Machine.Excused

/-!
# What an accepted interrupt is answered
-/

namespace Machine

open History

namespace State

variable {i j : Input} {n m : Nat} {s s' t u : State} {h h' : Option Held}

/-- The policy comes to rest, with an interrupt pending. -/
structure Resting (i : Input) (s : State) (h : Option Held) (op : Nat) (s' : State) : Prop where
  engaged : s.isEngaged = false
  inbox : s.inboxClosed = false
  held : ∀ x, h = some x → i = .receive x.op .ready
  waits : h.isSome ∨ i.goesOn = true ∧ s.waitsForInput = true
  log : s'.log = s.log ++ [.effect (.reply op (.ok .ignored))]

/-- What an action answers to an interrupt. `P` holds of the other tickets that wait. -/
theorem _root_.Machine.Act.ignores {P : Nat → Prop} (a : Act i n m s h s' h') (g : Sound s)
    (p : Others P s h) {op : Nat} {r : Reply} (hr : .effect (.reply op r) ∈ s'.log) :
    .effect (.reply op r) ∈ s.log ∨ P op ∨ r = .ok .reported ∨
      (∃ m ∈ s.marks, m.interrupt.op = op) ∨
      r = .ok .ignored ∧ (s.canBeInterrupted = false ∨ s'.failed = true ∨ s'.Ends ∨
        i = .returned ∨ Resting i s h op s') := by
  obtain ⟨p1, p2, p3, p4, p5, p6, p7, p8⟩ := p
  have h1 := g.done
  have h2 := g.dropped
  have h3 : ∀ w, s.writing = some w → w.next ∈ s.thens := fun w hw => by simp [thens, hw]
  have h4 : ∀ w rest, s.queue = w :: rest → w.next ∈ s.thens := fun w rest hw => by
    simp [thens, hw]
  have q1 : ∀ x, .recorded x ∈ s.thens → P x := fun x h => p3 _ h rfl x (by simp)
  have q2 : ∀ c x, .call c (some x) ∈ s.thens → P x := fun c x h => p3 _ h rfl x (by simp)
  have q3 : ∀ x, .spawned x ∈ s.thens → P x := fun x h => p3 _ h rfl x (by simp)
  have q4 : ∀ x, .resumed x ∈ s.thens → P x := fun x h => p3 _ h rfl x (by simp)
  clear p3
  generalize s.thens = l at *
  by_cases hrest : ∃ x, s.interrupt = some x ∧ s.isEngaged = false ∧ s.keepsInterrupt = false ∧
      (∀ x, h = some x → i = .receive x.op .ready) ∧
      (h.isSome ∨ i.goesOn = true ∧ s.waitsForInput = true) ∧
      s'.log = s.log ++ [.effect (.reply x.op (.ok .ignored))]
  · obtain ⟨x, h3, h4, h5, h6, h7, h8⟩ := hrest
    rw [h8] at hr
    rcases List.mem_append.mp hr with hr | hr
    · exact .inl hr
    · simp only [List.mem_singleton, Event.effect.injEq, Effect.reply.injEq] at hr
      obtain ⟨rfl, rfl⟩ := hr
      refine .inr (.inr (.inr (.inr ⟨rfl, .inr (.inr (.inr (.inr ⟨h4, ?_, h6, h7, h8⟩)))⟩)))
      simpa [keepsInterrupt, h3] using h5
  · unfold Ends
    acts a
    case rest hp he hk hh hw =>
      cases hx : s.interrupt with
      | none => simp [hx] at hr; exact .inl hr
      | some x => exact absurd ⟨x, hx, he, hk, hh, hw, by simp [hx]⟩ hrest
    all_goals (clear hrest; try grind [Then.isEnd, Then.owed, Op.ticket])

theorem Answers.waiting (k : Answers s h) {t : Nat} (h1 : t ∈ admitted s.log)
    (h2 : t ∉ replies s.log) : t ∈ s.owed h := by
  have h3 := k.all t
  rw [List.count_append, List.count_eq_zero.mpr h2] at h3
  exact List.count_pos_iff.mp (by have := List.count_pos_iff.mpr h1; omega)

/-- A ticket that is answered was not answered before. -/
theorem Answers.fresh (k : Answers s h) {past rest : List Event} {op : Nat} {r : Reply}
    (hl : s.log = past ++ .effect (.reply op r) :: rest) : op ∉ replies past := by
  intro hp
  have h1 := k.all op
  have h2 := List.nodup_iff_count.mp (admitted_distinct s.log).1 op
  have h3 := List.count_pos_iff.mpr hp
  have h4 : (replies s.log).count op = (replies past).count op +
      ((replies [.effect (.reply op r)]).count op + (replies rest).count op) := by
    rw [hl, List.append_cons, replies_append, replies_append, List.count_append,
      List.count_append, Nat.add_assoc]
  have h5 : (replies [.effect (.reply op r)]).count op = 1 := by simp [replies]
  rw [List.count_append] at h1
  omega

/-- What the policy asked for and has no answer to is in progress, or in hand. -/
theorem Within.engaged (k : Within i s h) (hp : InProgress s.log) : s.isEngaged = true ∨
    ∃ x request, h = some x ∧ brought s.log x.op = some (.begin x.op request) := by
  obtain ⟨op, request, h1, h2, h3⟩ := hp
  rcases k.placed.engaged k.sound (k.ledger.answers.waiting h2 h3) ⟨request, h1⟩ with
    h | ⟨x, hx, rfl⟩
  · exact .inl h
  · exact .inr ⟨x, request, hx, h1⟩

theorem Within.rests (k : Within i s h) {op : Nat} (r : Resting i s h op s') : AtRest s.log := by
  have own := k.placed.own
  refine ⟨?_, fun hp => ?_, fun hc => ?_⟩
  · rcases r.waits with hw | ⟨-, hw⟩
    · obtain ⟨x, rfl⟩ := Option.isSome_iff_exists.mp hw
      have hi := r.held x rfl
      obtain ⟨h1, h2⟩ := k.ledger.answers.held rfl
      exact ⟨x.op, by rw [own x.op (by rw [hi]; rfl), hi], h1, h2⟩
    · simp only [waitsForInput, List.any_eq_true, decide_eq_true_eq] at hw
      obtain ⟨w, hw, h1⟩ := hw
      obtain ⟨h2, h3⟩ := k.ledger.answers.owes (t := w.op) (by
        simp only [owed, List.mem_append]
        exact .inl (.inl (.inl (.inr (List.mem_map_of_mem hw)))))
      exact ⟨w.op, by rw [(k.placed.waits w hw).1, h1], h2, h3⟩
  · rcases k.engaged hp with h1 | ⟨x, request, hx, h1⟩
    · simp [r.engaged] at h1
    · have hi := r.held x hx
      rw [own x.op (by rw [hi]; rfl), hi] at h1
      cases h1
  · rcases k.placing.shut hc with h1 | h1
    · simp [r.inbox] at h1
    · rcases r.waits with hw | ⟨hw, -⟩
      · obtain ⟨x, hx⟩ := Option.isSome_iff_exists.mp hw
        have := r.held x hx
        simp [h1] at this
      · simp [h1, Input.goesOn] at hw

/-- Once `start` has passed, `a` is answered `Reported`, or `Ignored` for a reason. -/
def Excuses (a : Nat) (start : List Event) (s : State) : Prop :=
  ∀ more r rest, s.log = start ++ more ++ .effect (.reply a r) :: rest →
    r = .ok .reported ∨ r = .ok .ignored ∧ WorkEnded (start ++ more)

theorem _root_.Machine.Halted.worked {log : List Event} (k : Halted log) : WorkEnded log := by
  rcases k with k | k | k
  · exact .inl k
  · exact .inr (.inl k)
  · exact .inr (.inr (.inl k))

theorem Excuses.act {a : Nat} {start : List Event} (e : Excuses a start s) (k : Within i s h)
    (k' : Within i s' h') (ha : IsInterrupt s.log a) (um : ∀ m ∈ s.marks, m.interrupt.op ≠ a)
    (x : Act i n m s h s' h') : Excuses a start s' := by
  obtain ⟨es, hl, he⟩ := x.returns
  intro more r rest h1
  rcases split_append (hl.symm.trans h1) with ⟨more', h2, -⟩ | ⟨mid, h2, h3⟩
  · exact e more r more' h2
  have hn : .effect (.reply a r) ∉ s.log := fun h => by
    refine k'.ledger.answers.fresh h1 ?_
    rw [h2, replies_append]
    refine List.mem_append_left _ ?_
    simp only [replies, List.mem_filterMap]
    exact ⟨_, h, rfl⟩
  have hf : s'.failed = true → Failed s.log := fun h => by
    have := k'.failure h; rwa [hl, failed_effects he] at this
  have halted : Halted s.log → WorkEnded (start ++ more) := fun h =>
    h2 ▸ Halted.worked (h.append mid)
  rcases x.ignores k.sound k.ledger.posted.others (op := a) (r := r) (by rw [h1]; simp) with
    h | ⟨j, h4, h5⟩ | h | ⟨m, hm, h⟩ | ⟨rfl, h⟩
  · exact absurd h hn
  · obtain ⟨j', h6, h7⟩ := ha
    rw [h4] at h6
    cases h6
    simp [h5] at h7
  · exact .inl h
  · exact absurd h (um m hm)
  refine .inr ⟨rfl, ?_⟩
  rcases h with h | h | h | h | h
  · have hc : s.stop.isSome ∨ s.failed = true ∨ s.Ends := by
      unfold canBeInterrupted at h
      unfold Ends
      cases hp : s.phase <;> simp_all [Option.isSome_iff_ne_none] <;> grind
    rcases hc with h | h | h
    · refine halted (.inr (.inl ?_))
      rw [← k.placing.stop]; rintro h'; simp [h'] at h
    · exact halted (.inr (.inr (k.failure h)))
    · exact halted (k.placing.ends h)
  · exact halted (.inr (.inr (hf h)))
  · exact halted (k.placing.halts k.sound hf k.fails x h)
  · exact halted (.inl (k.placing.returned h))
  · have h4 : mid = [] := by
      have h5 := h.log
      rw [hl, List.append_cancel_left_eq, h3] at h5
      cases mid with
      | nil => rfl
      | cons y mid => simp at h5
    rw [h2, h4, List.append_nil]
    exact .inr (.inr (.inr (k.rests h)))

theorem Excuses.start {a : Nat} (hl : u.log = s.log) : Excuses a s.log u := by
  intro more r rest h
  rw [hl, List.append_assoc] at h
  simp at h

theorem _root_.Machine.IsInterrupt.effects {log es : List Event} {a : Nat}
    (he : ∀ e ∈ es, e.isEffect) (h : IsInterrupt log a) : IsInterrupt (log ++ es) a := by
  obtain ⟨j, h1, h2⟩ := h
  exact ⟨j, by rw [brought_effects he]; exact h1, h2⟩

/-- What the step answers to an interrupt that was accepted before. -/
theorem Outside.excuses (k : Outside s) (g : Good s) (c : i.Counted) {a : Nat}
    (ha : Accepted s.log a) : Excuses a (s.log ++ [.input i]) (s.step i) := by
  rcases step_eq s i with ⟨-, h⟩ | ⟨hs, h⟩ <;> rw [h]
  · intro more r rest h1
    simp only [say, List.append_assoc, List.append_cancel_left_eq] at h1
    cases more with
    | nil => simp at h1
    | cons x more => simp at h1
  have ho : a ≤ s.ticket := k.ledger.answers.dated ha.taken
  have hb : IsInterrupt (s.arrive i).log a := by
    obtain ⟨j, h1, h2⟩ := ha.isInterrupt
    exact ⟨j, by simp only [State.arrive]; rw [brought_append, h1]; rfl, h2⟩
  have um : ∀ m ∈ s.marks, m.interrupt.op ≠ a := by
    rintro m hm rfl
    have h1 := (k.ledger.posted.ahead m hm).resolve_right (by simp)
    have h2 := k.ledger.posted.marks m hm
    have h3 := k.ledger.numbered.taken
    rcases ha.interrupt with ⟨_, h⟩ | ⟨d, _, h, hd⟩ <;> rw [h2] at h <;> cases h
    omega
  have key : ∀ {j : Input} {n m : Nat} {t t' : State} {h h' : Option Held}, j.isInterrupt = false →
      Within j t h → Within j t' h' → (IsInterrupt t.log a ∧
        (∀ m ∈ t.marks, m.interrupt.op ≠ a) ∧ Excuses a (s.log ++ [.input i]) t) →
      Act j n m t h t' h' → (IsInterrupt t'.log a ∧
        (∀ m ∈ t'.marks, m.interrupt.op ≠ a) ∧ Excuses a (s.log ++ [.input i]) t') := by
    intro j n m t t' h h' hj w w' p x
    refine ⟨?_, ?_, p.2.2.act w w' p.1 p.2.1 x⟩
    · obtain ⟨es, hl, he⟩ := x.returns
      exact hl ▸ p.1.effects he
    · have := p.2.1
      clear p w w'
      cases x
      case interrupt =>
        rcases ‹_ ∨ _› with ⟨h, -⟩ | ⟨_, h, -⟩ <;> simp [h, Input.isInterrupt] at hj
      case mark hi _ _ _ _ _ _ _ => simp [hi, Input.isInterrupt] at hj
      all_goals (try cases ‹Lost _ _ _ _›)
      all_goals
        try forms
        first | exact this | grind
  have taken : IsInterrupt ((s.arrive i).take i).log a ∧
      (∀ m ∈ ((s.arrive i).take i).marks, m.interrupt.op ≠ a) ∧
        Excuses a (s.log ++ [.input i]) ((s.arrive i).take i) := by
    by_cases hi : i.isInterrupt = true
    · have hne : i.ticket ≠ some a := fun ht => by
        have := Stale.newer hs ht
        omega
      have hm := take_met (s.arrive i) hi
      generalize (s.arrive i).take i = u at hm
      cases hm with
      | @told op r ht hr =>
        refine ⟨hb.effects (by simp [Event.isEffect]), um, fun more r' rest h1 => ?_⟩
        rw [List.append_assoc] at h1
        have h1 := List.append_cancel_left
            (show (s.arrive i).log ++ _ = (s.arrive i).log ++ _ from h1)
        cases more with
        | nil => simp at h1; exact absurd (h1.1 ▸ ht) hne
        | cons x more => simp at h1
      | @noted op d note hi' =>
        refine ⟨hb, fun m hm => ?_, .start rfl⟩
        rcases List.mem_append.mp hm with hm | hm
        · exact um m hm
        · cases List.mem_singleton.mp hm
          rintro rfl
          exact hne (by rw [hi']; rfl)
      | @accepted op note =>
        have key : ∃ es, (({ s.arrive i with interrupt := some ⟨op, note⟩ } : State).abort
            .cancelled).log = (s.arrive i).log ++ es ∧ ∀ e ∈ es, e.isEffect ∧
              ∀ op r, e ≠ .effect (.reply op r) := by
          simp only [abort, abortSamples, abortOp, abortCalls_eq, sayAll, List.append_assoc]
          refine ⟨_, rfl, ?_⟩
          grind [Event.isEffect]
        obtain ⟨es, hl, he⟩ := key
        refine ⟨hl ▸ hb.effects fun e h => (he e h).1, ?_, fun more r rest h1 => ?_⟩
        · rw [(abort_keeps _).1]; exact um
        · rw [hl, List.append_assoc] at h1
          have h1 := List.append_cancel_left
            (show (s.arrive i).log ++ _ = (s.arrive i).log ++ _ from h1)
          exact absurd rfl ((he (.effect (.reply a r)) (by rw [h1]; simp)).2 a r)
    · simp only [Bool.not_eq_true] at hi
      exact (k.take_ind (P := fun t _ => IsInterrupt t.log a ∧
        (∀ m ∈ t.marks, m.interrupt.op ≠ a) ∧ Excuses a (s.log ++ [.input i]) t) g c hs hi
        ⟨hb, um, .start (s := s.arrive i) rfl⟩ fun w w' _ => key hi w w').2
  exact ((k.take g c hs).settle_ind (P := fun t _ => IsInterrupt t.log a ∧
    (∀ m ∈ t.marks, m.interrupt.op ≠ a) ∧ Excuses a (s.log ++ [.input i]) t) (g.take c hs)
    (k.ordered.take g c hs) taken (key rfl)).2.2.2

/-- An accepted interrupt stays one until it is answered. -/
theorem _root_.Machine.Accepted.later {log : List Event} {a : Nat} (k : Accepted log a)
    (es : List Event) (hr : a ∉ replies (log ++ es)) : Accepted (log ++ es) a := by
  refine ⟨admitted_append k.taken es, hr, ?_⟩
  obtain ⟨x, hx⟩ := brought_admitted k.taken
  have h := k.interrupt
  rw [brought_append, hx, taken_append]
  rw [hx] at h
  exact h.imp id fun ⟨d, note, h3, h4⟩ => ⟨d, note, h3, by omega⟩

/-- An interrupt that was accepted before an input is answered `Reported`, or `Ignored` for a
reason. -/
def Dismissing (s : State) : Prop := ∀ first i more a r rest,
  s.log = first ++ .input i :: more ++ .effect (.reply a r) :: rest → Accepted first a →
    r = .ok .reported ∨ r = .ok .ignored ∧ WorkEnded (first ++ .input i :: more)

theorem Dismissing.new (keepParked : Bool) : Dismissing (.new keepParked) := by
  intro first i more a r rest h
  simp [State.new] at h

theorem Dismissing.step (k : Dismissing s) (o : Outside s) (g : Good s) (c : i.Counted) :
    Dismissing (s.step i) := by
  intro first j more a r rest h ha
  obtain ⟨es, hl, he⟩ := g.logs c
  have fresh := (o.step g c).ledger.answers.fresh h
  rcases split_append (hl.symm.trans h) with ⟨more', h1, -⟩ | ⟨mid, h1, h2⟩
  · exact k first j more a r more' h1 ha
  cases mid with
  | nil => simp at h2
  | cons x mid =>
    obtain ⟨rfl, h5⟩ := List.cons.inj h2
    have hf : ∃ m, s.log = first ++ m := by
      rcases split_append h1.symm with ⟨m, h3, -⟩ | ⟨m, h3, h4⟩
      · exact ⟨_, h3⟩
      · cases m with
        | nil => exact ⟨[], by rw [h3]; simp⟩
        | cons y m =>
          have := he (.input j) (by
            rw [h5, (List.cons.inj h4).2]
            exact List.mem_append_left _ (List.mem_append_right _ (List.mem_cons_self ..)))
          simp [Event.isEffect] at this
    obtain ⟨m, hm⟩ := hf
    have hr : a ∉ replies (first ++ m) := fun hr => fresh (by
      rw [h1, replies_append, hm]; exact List.mem_append_left _ hr)
    have := o.excuses g c (hm ▸ ha.later m hr) mid r rest (by rw [h, h1]; simp)
    rw [h1]
    simpa using this

end State
end Machine
