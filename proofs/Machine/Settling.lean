import Machine.Founded
import Machine.Paid

/-!
# What is told to be done is done, from one step to the next
-/

namespace Machine

open History

namespace State

variable {i : Input} {n m : Nat} {s s' u : State} {h h' : Option Held}

theorem take_unwriting (g : Good s) (c : i.Counted) (hs : ¬ s.Stale i) {d : Written}
    (hi : i = .written d) : ((s.arrive i).take i).writing = none :=
  g.take_ind (P := fun t _ => ∀ d, i = .written d → t.writing = none) c hs
    (fun hw d hd => hw.elim id fun h => absurd hd (h d)) (fun _ _ _ ht _ _ => ht)
    (fun _ hw _ a d hd => a.unwriting (by simp [hd]) (hw d hd)) d hi

theorem Paying.turn (k : Paying i s none) (hw : ∀ d, i = .written d → s.writing = none) :
    Paying .deliver s none :=
  { k with
    held := by simp
    writing := fun w h => by
      obtain ⟨items, h1, -, h2⟩ := k.writing w h
      exact ⟨items, fun _ => h1 fun d hd => by simp [hw d hd] at h, by simp, h2⟩ }

/-- `base` is the journal the agent continues, and what was told to be done was done with it. -/
def Pledged (s : State) : Prop := ∃ base, Journaled base s ∧ Paid base s.log

/-- What holds between two actions. -/
structure Honours (i : Input) (s : State) (h : Option Held) : Prop where
  weighs : Weighs i s h
  paying : Paying i s h
  parking : Parking s

theorem Honours.act (k : Honours i s h) (w : Within i s h) (w' : Within i s' h')
    (a : Act i n m s h s' h') : Honours i s' h' :=
  ⟨k.weighs.act w w' a,
    k.paying.act w.sound w'.sound w.placed (fun hi => by
      obtain ⟨_, _, h, -⟩ := k.weighs.logged hi
      simp [h]) a,
    k.parking.act w.sound w.queued a⟩

/-- Before an agent began nothing was told to be done. -/
theorem _root_.Machine.Paid.rebase {base base' : List Entry} (k : Paid base s.log)
    (h : base' = base ∨ s.phase = .new) (p : Placing i s) : Paid base' s.log := by
  rcases h with rfl | hp
  · exact k
  · exact fun past t rest e => absurd (e ▸ by simp) (p.early (.inl hp) t)

theorem Pledged.act (k : Pledged s) (f : Fair s) (y : Honours i s h) (w : Within i s h)
    (a : Act i n m s h s' h') : Pledged s' := by
  obtain ⟨base, j, k⟩ := k
  obtain ⟨base', j', hb⟩ := j.act f.counted f.given a f.sound
  refine ⟨base', j', (k.rebase hb w.placing).act y.paying y.parking y.weighs w (fun _ hp => ?_) a⟩
  rwa [hb.resolve_right hp]

/-- What holds between two steps. -/
structure Settling (s : State) : Prop where
  concluding : Concluding s
  paying : Paying .deliver s none
  parking : Parking s
  pledged : Pledged s

theorem Settling.new (keepParked : Bool) : Settling (.new keepParked) :=
  ⟨.new _, .new _, by simp [Parking, State.new], [], .empty _, by simp [Paid, State.new]⟩

theorem Settling.arrive (k : Settling s) (hs : ¬ s.Stale i) :
    Honours i (s.arrive i) i.held :=
  ⟨k.concluding.arrive hs, k.paying.arrive, k.parking⟩

theorem Settling.take (k : Settling s) (g : Good s) (c : i.Counted) (hs : ¬ s.Stale i) :
    Honours .deliver ((s.arrive i).take i) none ∧ Pledged ((s.arrive i).take i) := by
  have o := k.concluding.turning.outside
  obtain ⟨base, j, p⟩ := k.pledged
  have there : ∀ {es : List Event}, (∀ t, .effect (.reply t (.ok .completed)) ∉ es) →
      ∀ {base'}, base' = base ∨ s.phase = .new → Paid base' (s.log ++ es) := fun h _ hb =>
    (p.rebase hb o.placing).append h
  by_cases hi : i.isInterrupt = true
  · obtain ⟨base', j', hb⟩ := j.take g c hs
    obtain ⟨y, es, h1, h2⟩ := k.paying.meet hi (take_met _ hi)
    exact ⟨⟨k.concluding.take g c hs, y, k.parking.meet (take_met _ hi)⟩, base', j',
      h1 ▸ there h2 hb⟩
  simp only [Bool.not_eq_true] at hi
  have ka := k.arrive hs
  suffices h : Honours i ((s.arrive i).take i) none ∧ Pledged ((s.arrive i).take i) from
    ⟨⟨k.concluding.take g c hs, h.1.paying.turn fun _ => take_unwriting g c hs, h.1.parking⟩, h.2⟩
  by_cases hw : ∀ d, i ≠ .written d
  · exact (o.take_ind (P := fun t h => Honours i t h ∧ Pledged t) g c hs hi
      ⟨ka, base, j.arrive i _ (.inr hw), there (es := [.input i]) (by simp) (.inl rfl)⟩
      fun w w' f p a => ⟨p.1.act w w' a, p.2.act (f hw) p.1 w a⟩).2
  · simp only [Classical.not_forall, Decidable.not_not] at hw
    obtain ⟨d, rfl⟩ := hw
    obtain ⟨base', j', hb⟩ := j.take g c hs
    have h := (o.take_ind (P := fun t h => Honours (.written d) t h ∧ Paid base' t.log) g c hs hi
      ⟨ka, there (es := [.input (.written d)]) (by simp) hb⟩ fun w w' _ p a =>
        ⟨p.1.act w w' a, p.2.act p.1.paying p.1.parking p.1.weighs w
          (fun h => absurd rfl (h d)) a⟩).2
    exact ⟨h.1, base', j', h.2⟩

theorem Settling.step (k : Settling s) (g : Good s) (c : i.Counted) : Settling (s.step i) := by
  have o := k.concluding.turning.outside
  rcases step_eq s i with ⟨⟨op, ht, hop⟩, h⟩ | ⟨hs, h⟩
  · have hc := k.concluding.step g c
    rw [h] at hc ⊢
    have hn : ∀ d, i ≠ .written d := by rintro d rfl; cases ht
    obtain ⟨base, j, p⟩ := k.pledged
    refine ⟨hc, ?_, k.parking, base, (j.arrive i s.ticket (.inr hn)).say rfl, ?_⟩
    · refine k.paying.extend (es := [.input i, .effect (.refused .usedTicket)]) (by simp [say])
        rfl rfl rfl rfl (.inl rfl) (fun x hx => ⟨x, hx, rfl⟩)
        (fun items h1 => ⟨fun _ => ?_, by simp⟩) (by simp)
      simp only [say]
      rw [inFlight_aside (by simp [Event.aside]), ← h1, inFlight_aside]
      cases i <;> simp [Event.aside]
      exact absurd rfl (hn _)
    · simpa [say] using p.append (es := [.input i, .effect (.refused .usedTicket)]) (by simp)
  · rw [h]
    have hc := k.concluding.step g c
    rw [h] at hc
    have ht := k.take g c hs
    have := ((g.take c hs).settle_held (P := fun t h => Disciplined t ∧ Within .deliver t h ∧
      Honours .deliver t h ∧ Pledged t) ⟨(o.ordered.take g c hs).disciplined,
        o.take g c hs, ht.1, ht.2⟩ fun g ⟨d, w, p, q⟩ a =>
          have d' := d.act w.drained g (by simp) a
          have w' := w.act rfl (g.act a) d' a
          ⟨d', w', p.act w w' a, q.act g p w a⟩).2.2
    exact ⟨hc, this.1.paying, this.1.parking, this.2⟩

end State
end Machine
