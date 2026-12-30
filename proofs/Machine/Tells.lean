import Machine.Heard

/-!
# Every step tells what is to stop, and nothing twice
-/

namespace Machine

open History

namespace State

variable {i : Input} {n m : Nat} {s t s' : State} {h h' : Option Held}

/-- What each step keeps of what is told to stop. -/
structure Quits (s : State) : Prop where
  stop : s.stop = recorded s.log
  told : Told s
  once : Once s none

theorem Quits.new (keepParked : Bool) : Quits (.new keepParked) := by
  refine ⟨rfl, ⟨fun _ => ⟨by simp [State.new], by simp [State.new]⟩, by simp [State.new, CallsCut]⟩,
    ?_⟩
  constructor <;> simp [State.new, AllRight, aborted, abortedCalls]

theorem Told.arrive (k : Told s) (log : List Event) (ticket : Nat) :
    Told { s with log := log, ticket := ticket } :=
  ⟨fun h => ⟨(k.chains h).op, (k.chains h).samples⟩, k.calls⟩

/-- An input that comes, with what is said of it at once. -/
theorem Once.input (k : Once s none) (p : Apart s) {ticket : Nat} (hs : s.ticket ≤ ticket)
    (stop : Option Cause) {es : List Event}
    (he : ∀ e ∈ es, e.isEffect = true ∧ e.tells = false ∧ ∀ op, e ≠ .effect (.run op))
    (hh : ∀ x, h = some x → x.request.isSome → s.ticket < x.op ∧ x.op ≤ ticket) :
    Once { s with stop := stop, log := s.log ++ .input i :: es, ticket := ticket } h := by
  have h0 : ∀ e ∈ Event.input i :: es, e.tells = false := by
    intro e h
    rcases List.mem_cons.mp h with rfl | h
    · rfl
    · exact (he e h).2.1
  have h1 : aborted (s.log ++ .input i :: es) = aborted s.log := by
    rw [aborted_append, (aborted_other h0).1, List.append_nil]
  have h2 : abortedCalls (s.log ++ .input i :: es) = abortedCalls s.log := by
    rw [abortedCalls_append, (aborted_other h0).2, List.append_nil]
  have h3 : ∀ op, .effect (.run op) ∈ s.log ++ .input i :: es → .effect (.run op) ∈ s.log := by
    intro op h
    refine (List.mem_append.mp h).resolve_right fun h => ?_
    rcases List.mem_cons.mp h with h | h
    · cases h
    · exact (he _ h).2.2 op rfl
  refine ⟨k.right.other h0, ?_, ?_, ?_, ?_, ?_, ?_, fun p hp h => k.pending p hp (h3 _ h), ?_⟩ <;>
    simp only [h1, h2]
  · exact fun op hm => List.mem_append_left _ (k.chains op hm)
  · exact fun x hx => by rw [started_append]; exact List.mem_append_left _ (k.calls x hx)
  · exact k.op
  · exact k.samples
  · exact k.live
  · exact fun op h => Nat.le_trans (k.dated op (h3 op h)) hs
  · intro x hx hr
    obtain ⟨h4, h5⟩ := hh x hx hr
    refine ⟨fun h => ?_, h5, fun q hq e => ?_⟩
    · have := k.dated _ (h3 _ h); omega
    · have := (p.pending q hq).1; omega

/-- An input that ends no chain comes while the chains and calls of the log run. -/
theorem Good.traced (g : Good s) (ch : Chained s) (tr : Tracked s none) (hs : ¬ s.Stale i)
    (stop : Option Cause) {es : List Event} (he : ∀ e ∈ es, e.isEffect = true ∧ e.isStart = false)
    (hc : ∀ op, s.Chains op → ¬ (Event.input i).EndsChain s.log op) (hi : i.endsCall = false) :
    Traced { s with
      stop := stop, log := s.log ++ .input i :: es, ticket := i.ticket.getD s.ticket } := by
  have hr : running (s.log ++ [.input i]) = running s.log := by
    rw [running_append]
    cases i <;> simp only [Input.endsCall, Bool.true_eq_false] at hi <;> rfl
  refine ⟨fun op h => ?_, fun d max ho c hc he' => ?_, fun h => ?_, g.apart.samplesDistinct,
    g.sound.callsDistinct⟩
  · have h : s.Chains op := h
    obtain ⟨r, ha⟩ := h.asked ch.kinds
    rw [List.append_cons]
    refine ChainRuns.effects ?_ fun e h => (he e h).1
    refine Open.append (ch.chains op h) (fun e hm h' => ?_) fun e h' => (ends_append ha).mp h'
    cases List.mem_singleton.mp hm
    exact hc op h ((ends_append ha).mp h')
  · rw [List.append_cons, running_effects he, hr, tr.live]
    simp only at ho
    simp only [State.live, ho]
    exact List.mem_map.mpr ⟨c, List.mem_filter.mpr ⟨hc, by simp [he']⟩, rfl⟩
  · rcases g.sound.samples h with ho | ⟨x, ho⟩ <;> simp [Restful, ho]

theorem Lists.nodup (k : Lists s h) (d : Nat) : (started d s.log).Nodup := by
  obtain ⟨-, base, -, l⟩ := k
  by_cases h : started d s.log = []
  · simp [h]
  · obtain ⟨calls, ⟨-, -, -, -, -, -, h2⟩, h3⟩ := l.lists d h
    exact h3.sublist.nodup h2

theorem nodup_prefix {a b : List Event} (h : a <+: b) {d : Nat} (hn : (started d b).Nodup) :
    (started d a).Nodup := by
  obtain ⟨es, rfl⟩ := h
  rw [started_append] at hn
  exact (List.nodup_append.mp hn).1

/-- What `Once` and `Told` take through actions that end no work, as long as the log is that of a
step. -/
def Fine (last : List Event) (s : State) (h : Option Held) : Prop :=
  s.log <+: last → Told s ∧ Drained s ∧ Once s h

theorem _root_.Machine.Input.halts_fails (hi : i.halts = false) : i.fails = false := by
  unfold Input.fails
  split <;> simp_all [Input.halts]

theorem Fine.act {last : List Event} (hl : ∀ d, (started d last).Nodup) (k : Fine last s h)
    (g : Sound s) (q : Queued s) (p : Apart s) (a : Act i n m s h s' h') (hi : i.halts = false) :
    Fine last s' h' := by
  intro hp
  obtain ⟨es, he, -⟩ := a.returns
  obtain ⟨w, d, o⟩ := k ((List.prefix_append _ _).trans (he ▸ hp))
  exact ⟨w.act d q g a hi, d.act q g a (Input.halts_fails hi),
    o.act w g p a hi fun d => nodup_prefix hp (hl d)⟩

/-- What the input does, if it ends the work. -/
theorem Quits.halt (k : Quits s) (g : Good s) (c : i.Counted) (ch : Chained s)
    (tr : Tracked s none) (hs : ¬ s.Stale i) (hi : i.halts = true) :
    Told ((s.arrive i).take i) ∧ Once ((s.arrive i).take i) none := by
  have gs : Sound (s.arrive i) := g.sound.arrive _ _
  have hr : (s.arrive i).stop = recorded (s.arrive i).log := by
    show s.stop = recorded (s.log ++ [_])
    rw [recorded_append, ← k.stop]; simp [recorded]
  have w : Told (s.arrive i) := k.told.arrive _ _
  have o : Once (s.arrive i) none :=
    k.once.input (es := []) g.apart (Stale.grows hs) s.stop (by simp) (by simp)
  have r : (∀ op, s.Chains op → ¬ (Event.input i).EndsChain s.log op) → Traced (s.arrive i) :=
    fun h => g.traced (es := []) ch tr hs s.stop (by simp) h
      (by cases i <;> first | rfl | simp [Input.halts] at hi)
  have downs : ∀ {t : State}, Downs (s.arrive i) t ∧ Told t →
      (∀ op, s.Chains op → ¬ (Event.input i).EndsChain s.log op) → Told t ∧ Once t none :=
    fun d h => ⟨d.2, (d.1.once o (r h)).1⟩
  have drops : ∀ {t : State}, Drops (s.arrive i) t ∧ Told t → Told t ∧ Once t none := by
    intro t d
    refine ⟨d.2, ?_⟩
    by_cases ho : ∃ op max, s.op = .dispatch op max
    · obtain ⟨op, max, ho⟩ := ho
      refine (d.1.1.once o (r fun x hx => absurd hx (chains_none (by simp [ho]) (by simp [ho]) ?_
        x))).1
      simp [g.sound.no_samples (by simp [ho])]
    · exact o.fades (d.1.2 fun op max h => ho ⟨op, max, h⟩)
  have told : ∀ op r, Told ((s.arrive i).tell op r) ∧ Once ((s.arrive i).tell op r) none :=
    fun op r => ⟨w.fades (fades_tell _ _) id .inl, o.fades (fades_tell _ _)⟩
  have interrupts : ∀ x, s.canBeInterrupted = true → i ≠ .returned → (∀ op, i ≠ .drop op) →
      (∀ op, s.Chains op → ¬ (Event.input i).EndsChain s.log op) →
        Told ((s.arrive i).interruptWork x) ∧ Once ((s.arrive i).interruptWork x) none := by
    intro x hc _ _ h
    have hn : s.stop = none := by
      simp only [canBeInterrupted, Bool.and_eq_true, Option.isNone_iff_eq_none] at hc
      exact hc.1.1
    have u : Unstopped (s.arrive i) := ⟨hn, by rw [← hr]; exact hn, gs.calls⟩
    obtain ⟨a, b, -⟩ := u.interruptWork w x
    exact downs ⟨a, b⟩ h
  cases i with
  | stop cause =>
    simp only [State.take]
    by_cases h : s.stop = none ∧ ¬ s.Ending
    · obtain ⟨a, b⟩ := stopped_downs (cause := cause) gs h.1 h.2 hr
      refine ⟨b.told, (a.once ?_ ?_).1⟩
      · have := k.once.input (i := .stop cause) (es := [.effect (.stopped cause)]) (h := none)
          g.apart (Stale.grows hs) (some cause)
          (by simp [Event.isEffect, Event.tells]) (by simp)
        simpa [State.arrive, State.say] using this
      · have := g.traced (es := [.effect (.stopped cause)]) ch tr hs (some cause)
          (by simp [Event.isEffect, Event.isStart]) (by simp [Event.EndsChain]) rfl
        simpa [State.arrive, State.say] using this
    · have : (s.arrive (.stop cause)).stopped cause = s.arrive (.stop cause) := by
        unfold stopped
        rw [ite_eq_left]
        simp only [State.arrive, Ending, not_and, Decidable.not_not] at h ⊢
        cases hc : s.stop with
        | none => exact .inr (h hc)
        | some _ => simp
      rw [this]; exact ⟨w, o⟩
  | written how =>
    have hf : (s.arrive (.written how)).Fresh (.written how) := by simp [State.arrive, Fresh]
    cases how with
    | durable => simp [Input.halts] at hi
    | failed =>
      exact downs (writeFailed_downs (refused := false) gs w hr rfl hf) (by simp [Event.EndsChain])
    | refused =>
      exact downs (writeFailed_downs (refused := true) gs w hr rfl hf) (by simp [Event.EndsChain])
  | interrupt op note =>
    simp only [State.take]
    split
    · exact told _ _
    split
    · exact told _ _
    · rename_i h
      simp only [not_or, Decidable.not_not] at h
      exact interrupts _ h.2.2.1 (by simp) (by simp) (by simp [Event.EndsChain])
  | interruptDelivery op delivery note =>
    simp only [State.take, State.interruptDelivery]
    split
    · exact told _ _
    split
    · exact told _ _
    split
    · exact told _ _
    rename_i h
    simp only [not_or, Decidable.not_not] at h
    split
    · exact interrupts _ h.1 (by simp) (by simp) (by simp [Event.EndsChain])
    · refine ⟨w.fades ?_ id .inl, o.fades ?_⟩ <;> exact .same rfl rfl rfl rfl rfl rfl
  | receive op how =>
    cases how <;> simp only [Input.halts, Bool.false_eq_true] at hi
    simp only [State.take, State.receive, State.receiveQueued]
    split
    · exact told _ _
    rw [ite_eq_right (by simp)]
    split
    · exact downs (takeDelivery_downs gs g.calm w hr op) (by simp [Event.EndsChain])
    split
    · exact told _ _
    · exact told _ _
  | drop op => exact drops (dropOp_drops gs w hr op)
  | returned => exact drops (returned_drops gs w hr)
  | _ => simp [Input.halts] at hi

theorem Quits.step (k : Quits s) (g : Good s) (o : Ordered s) (l : Listing s) (c : i.Counted) :
    Quits (s.step i) := by
  have hn := (l.step g c).2.2.2.nodup
  have hstop : (s.step i).stop = recorded (s.step i).log := by
    obtain ⟨es, h1, -, h2⟩ := g.stops c
    rw [h1, recorded_append, ← k.stop]
    rcases h2 with ⟨cause, es', ⟨-, h3, -⟩, rfl, -, h4⟩ | ⟨-, h3, h4⟩
    · rw [h4, h3]; rfl
    · rw [h4, show recorded (.input i :: es) = recorded es from rfl, recorded_none h3,
        Option.or_none]
  suffices h : Told (s.step i) ∧ Once (s.step i) none from ⟨hstop, h.1, h.2⟩
  rcases step_eq s i with ⟨-, h⟩ | ⟨fresh, h⟩ <;> rw [h] at hn ⊢
  · refine ⟨k.told.arrive _ _, ?_⟩
    have := k.once.input (i := i) (es := [.effect (.refused .usedTicket)]) (h := none) g.apart
      (Nat.le_refl _) s.stop (by simp [Event.isEffect, Event.tells]) (by simp)
    simpa [State.say] using this
  · have settled : Told ((s.arrive i).take i) ∧ Once ((s.arrive i).take i) none →
        Told ((s.arrive i).take i).settle ∧ Once ((s.arrive i).take i).settle none := by
      intro h
      have := (g.take c fresh).settle_held (P := Fine ((s.arrive i).take i).settle.log)
        (fun _ => ⟨h.1, o.drained.take g c fresh, h.2⟩)
        fun g p a => p.act hn g.sound g.queued g.apart a rfl
      have := this (List.prefix_refl _)
      exact ⟨this.1, this.2.2⟩
    refine settled ?_
    cases hi : i.halts with
    | true => exact k.halt g c l.2.2.1 l.2.1 fresh hi
    | false =>
      have hl : ((s.arrive i).take i).log <+: ((s.arrive i).take i).settle.log := by
        obtain ⟨es, he, -⟩ := (walk_settle (g.take c fresh)).returns
        exact he ▸ List.prefix_append _ _
      have ka : Fine ((s.arrive i).take i).settle.log (s.arrive i) i.held := fun _ =>
        ⟨k.told.arrive _ _, o.drained, k.once.input (es := []) g.apart (Stale.grows fresh) s.stop
          (by simp) fun x hx hr => have h := g.brought fresh x hx hr; ⟨h.1, h.2.1⟩⟩
      have := g.take_ind (P := Fine ((s.arrive i).take i).settle.log) c fresh (fun _ => ka)
        (fun {d w n m t h} hi' _ a hu => by
          subst hi'
          exact Fine.act (s := s.arrive (.written d)) hn ka (g.sound.arrive _ _)
            (g.queued.arrive _ _) (g.apart.arrive _ (Stale.grows fresh)) a hi)
        (fun g _ p a => p.act hn g.sound g.queued g.apart a hi) hl
      exact ⟨this.1, this.2.2⟩

end State
end Machine
