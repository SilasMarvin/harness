import Machine.Ignored
import Machine.Settled

/-!
# Between the two operations of a step
-/

namespace Machine

open History

namespace State

variable {i j : Input} {n m : Nat} {s s' t u : State} {h h' : Option Held}
  {b : Nat → Option Input}

/-- The operation that landed was answered, and what was asked for was so before, but for what `Q`
holds of. It was not dropped since, unless `R` holds of it. -/
def Lands (Q R : Nat → Prop) (s : State) : Prop := ∀ t, s.landed = some t →
  s.history.opened ≠ [] ∧ ∃ before after,
    s.log = before ++ .effect (.reply t (.ok .completed)) :: after ∧
      (.input (.drop t) ∈ after → R t) ∧ ∀ other request,
        brought s.log other = some (.begin other request) → other ∈ admitted s.log →
          other ∈ admitted before ∨ Q other

/-- The operation waits to begin. -/
def Awaits (s : State) (op : Nat) : Prop := ∃ p ∈ s.pending, p.op = op ∧ p.dropped = false

theorem Lands.mono {Q R Q' R' : Nat → Prop} (k : Lands Q R s)
    (hq : ∀ t, s.landed = some t → ∀ o, Q o → Q' o) (hr : ∀ t, s.landed = some t → R t → R' t) :
    Lands Q' R' s := by
  intro t ht
  obtain ⟨h1, before, after, h2, h3, h4⟩ := k t ht
  exact ⟨h1, before, after, h2, fun h => hr t ht (h3 h), fun o r a b =>
    (h4 o r a b).imp id (hq t ht o)⟩

/-- More in the log that asks for nothing. -/
theorem Lands.quiet {Q R : Nat → Prop} (k : Lands Q R s) {es : List Event}
    (hl : s'.log = s.log ++ es) (he : ∀ e ∈ es, e.isEffect) (h1 : s'.landed = s.landed)
    (h2 : s.landed.isSome → s'.history = s.history) : Lands Q R s' := by
  intro t ht
  obtain ⟨h3, before, after, h4, h5, h6⟩ := k t (h1 ▸ ht)
  refine ⟨h2 (by simp [← h1, ht]) ▸ h3, before, after ++ es, by rw [hl, h4]; simp,
    fun h => h5 ?_, fun o r a b => h6 o r ?_ ?_⟩
  · exact (List.mem_append.mp h).resolve_right fun h => by simpa [Event.isEffect] using he _ h
  · rwa [hl, brought_effects he] at a
  · rwa [hl, admitted_effects he] at b

/-- What an action does to the operation that landed. -/
theorem _root_.Machine.Act.landing (a : Act i n m s h s' h') (g : Sound s) :
    s'.landed = none ∨ (s'.landed = s.landed ∧ (s.landed.isSome → s'.history = s.history)) ∨
      (∃ t r, .done t r true ∈ s.thens ∧ s'.landed = some t ∧ s'.history.opened ≠ [] ∧
        s'.log = s.log ++ [.effect (.reply t r)]) := by
  have h1 := g.landed
  have h2 := g.done
  have h3 := g.recording
  have h4 := g.reported
  have h5 := g.writesCalled
  have h6 := @Sound.idle_of _ g
  have h7 := g.calls
  have h8 : ∀ w, s.writing = some w → w.next ∈ s.thens := fun w hw => by simp [thens, hw]
  have h9 : ∀ w, s.writing = some w → w.next.isStart = true ∨ w.next = .finished →
      s.landed = none := fun w hw h => (h6 (h8 w hw) h).landed
  have h10 : s.phase = .new → s.landed = none := fun h => by
    have := g.phase; rw [h] at this; exact this.1.landed
  have h11 : ∀ w id op, s.writing = some w → w.next = .call id op → s.landed = none := by
    intro w id op hw hn
    have h12 := h5 id op (hn ▸ h8 w hw)
    obtain ⟨op', max, ho⟩ := h7 (by rintro h; simp [h] at h12)
    cases hl : s.landed with
    | none => rfl
    | some t => simp [ho] at h1; simp [h1] at hl
  clear h6 h5 h7 g
  acts a <;> try grind [Then.isStart, Then.isRecord]

theorem Lands.act {Q R : Nat → Prop} (k : Lands Q R s) (w : Within i s h)
    (a : Act i n m s h s' h') : Lands Q R s' := by
  obtain ⟨es, hl, he⟩ := a.returns
  rcases a.landing w.sound with h1 | ⟨h1, h2⟩ | ⟨t, r, h1, h2, h3, h4⟩
  · intro t ht; simp [h1] at ht
  · exact k.quiet hl he h1 h2
  · intro t' ht
    obtain rfl := Option.some.inj (h2.symm.trans ht)
    obtain ⟨-, rfl, -⟩ := w.placed.landing t r h1
    refine ⟨h3, s.log, [], h4, by simp, fun o r _ hb => .inl ?_⟩
    rwa [hl, admitted_effects he] at hb

theorem Awaits.act {op : Nat} (k : Awaits s op) (a : Act .deliver n m s h s' h') :
    Awaits s' op ∨ s'.landed = none := by
  unfold Awaits at *
  acts a <;> first | exact .inl k | (simp [Input.drops] at *; done) | grind

theorem Lands.settling (k : Lands s.Awaits (fun _ => False) s) (w : Within .deliver s h)
    (a : Act .deliver n m s h s' h') : Lands s'.Awaits (fun _ => False) s' := by
  refine (k.act w a).mono (fun t ht o h => ?_) fun _ _ h => h
  exact (h.act a).resolve_right (by simp [ht])

/-- What holds between two steps of the operation that landed. -/
structure Landing (s : State) : Prop where
  settled : Settled s
  lands : Lands (fun _ => False) (fun _ => False) s

theorem Landing.new (keepParked : Bool) : Landing (.new keepParked) :=
  ⟨.new _, fun t h => by simp [State.new] at h⟩

/-- What the input itself changes. -/
theorem Landing.arrive (k : Landing s) (o : Outside s) (hs : ¬ s.Stale i) :
    Lands (fun t => ∃ request, i = .begin t request) (fun t => i = .drop t) (s.arrive i) := by
  intro t ht
  obtain ⟨h1, before, after, h2, h3, h4⟩ := k.lands t ht
  refine ⟨h1, before, after ++ [.input i], ?_, fun h => ?_, fun other r a b => ?_⟩
  · simp [State.arrive, h2]
  · rcases List.mem_append.mp h with h | h
    · exact (h3 h).elim
    · simp only [List.mem_singleton, Event.input.injEq] at h; exact h.symm
  simp only [State.arrive] at a b
  rw [brought_append] at a
  cases ho : brought s.log other with
  | none =>
    rw [ho, Option.none_or] at a
    obtain ⟨h5, -⟩ := brought_mem a
    simp only [List.mem_singleton, Event.input.injEq] at h5
    exact .inr ⟨r, h5.symm⟩
  | some j =>
    rw [ho, Option.some_or] at a
    refine .inl ((h4 other r (ho.trans a) ?_).resolve_right id)
    rw [admitted_snoc] at b
    by_cases hm : other ∈ admitted s.log
    · exact hm
    cases hi : i.ticket with
    | none => simp only [hi] at b; exact absurd b hm
    | some op =>
      simp only [hi] at b
      split at b
      · rcases List.mem_append.mp b with b | b
        · exact absurd b hm
        obtain rfl := List.mem_singleton.mp b
        obtain ⟨h5, h6⟩ := brought_mem ho
        have := o.ledger.posted.dated _ h5 _ h6
        have := Stale.newer hs hi
        omega
      · exact absurd b hm

theorem dropWaiting_landed (op : Nat) : (s.dropWaiting op).2.landed = s.landed := by
  unfold dropWaiting removeSample
  simp only
  repeat' split
  all_goals rfl

theorem wakeIfNoneWaits_landed : s.wakeIfNoneWaits.landed = s.landed := by
  unfold wakeIfNoneWaits
  split <;> rfl

/-- An operation that landed is no longer so once it is dropped. -/
theorem dropOp_landed (g : Sound s) (p : Placed b i s none)
    (hq : s.landed.isSome → s.pending = []) (op : Nat) : (s.dropOp op).landed ≠ some op := by
  by_cases hl : s.landed = some op
  · obtain ⟨h1, h2⟩ := g.landed (by simp [hl])
    have h3 := hq (by simp [hl])
    have h4 : s.telling = [] := Classical.byContradiction fun h => by
      obtain ⟨x, h⟩ := g.telling h
      simp [h1] at h
    obtain ⟨r, h5⟩ := (p.landed op hl).1
    have h6 : s.waits.any (·.op = op) = false := by
      rw [List.any_eq_false]
      intro w hw h
      have h := of_decide_eq_true h
      subst h
      simp [(p.waits w hw).1] at h5
    have h7 : op ∉ s.roused := fun h => by
      obtain ⟨how, h⟩ := p.roused op h
      simp [h] at h5
    simp [dropOp, dropWaiting, removeSample, h1, h2, h3, h4, h6, h7, hl, abandon]
  · have h1 := dropWaiting_landed (s := s) op
    unfold dropOp
    generalize s.dropWaiting op = d at h1
    obtain ⟨found, t⟩ := d
    replace h1 : t.landed ≠ some op := by rw [show t.landed = s.landed from h1]; exact hl
    simp only
    repeat' split
    all_goals simp_all [wakeIfNoneWaits_landed, tell, say, endOp, abandon, abortCalls_eq]

theorem Settled.landed (k : Settled s) (g : Sound s) (h : s.landed.isSome) : s.pending = [] :=
  Classical.byContradiction fun hp => by
    obtain ⟨h1, h2⟩ := g.landed h
    exact (k.pending hp).elim (· h1) (· h2)

/-- Once the input is taken, what it asks for waits to begin, and what it drops has not landed. -/
theorem Landing.take (k : Landing s) (o : Outside s) (g : Good s) (c : i.Counted)
    (hs : ¬ s.Stale i) :
    Lands ((s.arrive i).take i).Awaits (fun _ => False) ((s.arrive i).take i) := by
  have ka := k.arrive o hs
  have key : Lands (fun t => ∃ request, i = .begin t request) (fun t => i = .drop t)
      ((s.arrive i).take i) := by
    by_cases hi : i.isInterrupt = true
    · obtain ⟨es, hl, he⟩ : ∃ es, ((s.arrive i).take i).log = (s.arrive i).log ++ es ∧
          ∀ e ∈ es, e.isEffect := by
        obtain ⟨n, m, a⟩ := take_acts g hs
        obtain ⟨es, h1, h2, -⟩ := a.chains
        exact ⟨es, h1, h2⟩
      have hm := take_met (s.arrive i) hi
      refine ka.quiet hl he ?_ fun _ => ?_ <;>
        generalize (s.arrive i).take i = u at hm <;> cases hm <;> first | rfl | skip
      all_goals simp [abort, abortSamples, abortOp, abortCalls_eq, sayAll]
    · simp only [Bool.not_eq_true] at hi
      exact (o.take_ind (P := fun t _ => Lands (fun t => ∃ request, i = .begin t request)
        (fun t => i = .drop t) t) g c hs hi ka fun w _ _ p a => p.act w a).2
  have gs : Sound (s.arrive i) := g.sound.arrive _ _
  refine key.mono (fun t ht other h => ?_) fun t ht h => ?_
  · obtain ⟨r, rfl⟩ := h
    simp only [State.take] at ht ⊢
    split at ht
    · rw [ite_eq_left ‹_›]
      exact ⟨⟨other, r, false⟩, by simp, rfl, rfl⟩
    · exfalso
      have hp := gs.phase
      have ht : (s.arrive (.begin other r)).landed = some t := ht
      cases h1 : (s.arrive (.begin other r)).phase <;> rw [h1] at hp
      case running => exact ‹¬ _› h1
      case finishing => simp [hp.2.2.2.2.2.2.1] at ht
      all_goals simp [hp.1.landed] at ht
  · subst h
    exact dropOp_landed gs (o.placed.arrive o.ledger.posted hs)
      (fun h => k.settled.landed g.sound h) t ht

theorem Landing.step (k : Landing s) (o : Outside s) (g : Good s) (c : i.Counted) :
    Landing (s.step i) := by
  have st := k.settled.step o.ordered g c
  refine ⟨st, ?_⟩
  rcases step_eq s i with ⟨⟨op, ht, hop⟩, h⟩ | ⟨hs, h⟩
  · rw [h]
    intro t hl
    obtain ⟨h1, before, after, h2, h3, h4⟩ := k.lands t hl
    have ha : admitted (s.log ++ [.input i]) = admitted s.log := by
      rw [admitted_snoc]
      simp only [ht]
      rw [ite_eq_right (by rw [← o.ledger.answers.ticket]; omega)]
    refine ⟨h1, before, after ++ [.input i, .effect (.refused .usedTicket)], by simp [say, h2],
      fun h => ?_, fun other r a b => h4 other r ?_ ?_⟩
    · rcases List.mem_append.mp h with h | h
      · exact h3 h
      · simp only [List.mem_cons, Event.input.injEq, reduceCtorEq, List.not_mem_nil,
          or_self, or_false] at h
        rw [← h] at ht; simp [Input.ticket] at ht
    all_goals
      simp only [say] at a b
      rw [admitted_effects (by simp [Event.isEffect]), ha] at b
    · obtain ⟨x, hx⟩ := brought_admitted b
      rw [brought_append, brought_append, hx] at a
      rw [hx]; exact a
    · exact b
  · have gt := g.take c hs
    have := ((o.take g c hs).settle_ind (P := fun t _ => Lands t.Awaits (fun _ => False) t) gt
      (o.ordered.take g c hs) (k.take o g c hs) fun w _ p a => p.settling w a).2
    rw [← h] at this
    refine this.mono (fun t ht other h => ?_) fun _ _ h => h
    obtain ⟨p, hp, -⟩ := h
    rw [st.landed (g.step c).sound (by simp [ht])] at hp
    simp at hp

end State
end Machine
