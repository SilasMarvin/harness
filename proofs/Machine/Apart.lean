import Machine.Keep

/-!
# No two things that wait go by one ticket
-/

namespace Machine

open History

namespace State

variable {i : Input} {n m : Nat} {s s' : State} {h h' : Option Held}

/-- The operations that wait and the samples have tickets of their own, and so have the interrupts,
those that cut a sample included. -/
structure Apart (s : State) : Prop where
  pending : ∀ p ∈ s.pending, p.op ≤ s.ticket ∧ ∀ x ∈ s.samples, x.op ≠ p.op
  pendingDistinct : (s.pending.map (·.op)).Nodup
  samples : ∀ x ∈ s.samples, x.op ≤ s.ticket ∧ ∀ n, x.by_ = some n → n ≤ s.ticket
  samplesDistinct : (s.samples.map (·.op)).Nodup
  marks : ∀ m ∈ s.marks, m.interrupt.op ≤ s.ticket ∧
    s.interrupt.map (·.op) ≠ some m.interrupt.op ∧ ∀ x ∈ s.samples, x.by_ ≠ some m.interrupt.op
  marksDistinct : (s.marks.map (·.interrupt.op)).Nodup
  interrupt : ∀ x ∈ s.interrupt, x.op ≤ s.ticket
  cut : ∀ x ∈ s.samples, x.by_.isSome → x.cut = true
  /-- The interrupt that is pending cut no sample that a report of another leaves. -/
  cutter : s.canBeInterrupted = true → ∀ x ∈ s.samples, ∀ n, x.by_ = some n →
    s.interrupt.map (·.op) = some n → s.op = .none

theorem Apart.new (keepParked : Bool) : Apart (.new keepParked) := by
  constructor <;> simp [State.new]

/-- `Apart` does not read the log, and no ticket is newer than those that are admitted later. -/
theorem Apart.arrive (p : Apart s) (log : List Event) {ticket : Nat} (h : s.ticket ≤ ticket) :
    Apart { s with log := log, ticket := ticket } where
  pending := fun x hx => ⟨Nat.le_trans (p.pending x hx).1 h, (p.pending x hx).2⟩
  pendingDistinct := p.pendingDistinct
  samples := fun x hx =>
    ⟨Nat.le_trans (p.samples x hx).1 h, fun n hn => Nat.le_trans ((p.samples x hx).2 n hn) h⟩
  samplesDistinct := p.samplesDistinct
  marks := fun m hm => ⟨Nat.le_trans (p.marks m hm).1 h, (p.marks m hm).2⟩
  marksDistinct := p.marksDistinct
  interrupt := fun x hx => Nat.le_trans (p.interrupt x hx) h
  cut := p.cut
  cutter := p.cutter

/-- A ticket that is newer names nothing yet. -/
theorem Apart.unnamed (p : Apart s) (log : List Event) {ticket : Nat} (h : s.ticket < ticket) :
    Unnamed { s with log := log, ticket := ticket } ticket := by
  refine ⟨⟨Nat.le_refl _, fun x hx e => ?_, fun x hx e => ?_⟩, fun x hx e => ?_,
    fun m hm e => ?_, fun e => ?_⟩
  · have := (p.pending x hx).1; omega
  · have := (p.samples x hx).1; omega
  · have := (p.samples x hx).2 _ e; omega
  · have := (p.marks m hm).1; omega
  · obtain ⟨x, hx, e⟩ := Option.map_eq_some_iff.mp e
    have := p.interrupt x hx; omega

theorem Apart.pending_act (p : Apart s) (a : Act i n m s h s' h') :
    ∀ p ∈ s'.pending, p.op ≤ s'.ticket ∧ ∀ x ∈ s'.samples, x.op ≠ p.op := by
  have k1 := p.pending
  have k3 := p.samples
  acts a
  case returned =>
    intro p hp
    obtain ⟨q, hq, -, rfl⟩ := mem_dropAll hp
    exact ⟨(k1 q hq).1, by simp⟩
  all_goals grind [Pending.drop, Unnamed, Unasked]

theorem Apart.pendingDistinct_act (p : Apart s) (a : Act i n m s h s' h') :
    (s'.pending.map (·.op)).Nodup := by
  have k1 := p.pending
  have k2 := p.pendingDistinct
  acts a
  case returned => exact k2.sublist (dropAll_ops _)
  all_goals grind [Pending.drop, Unnamed, Unasked]

theorem Apart.samples_act (p : Apart s) (a : Act i n m s h s' h') : ∀ x ∈ s'.samples,
    x.op ≤ s'.ticket ∧ ∀ n, x.by_ = some n → n ≤ s'.ticket := by
  have k1 := p.samples
  have k2 := p.interrupt
  have k3 := p.marks
  acts a
  case abortSamples =>
    intro x hx
    obtain ⟨y, hy, rfl⟩ := List.mem_map.mp hx
    have := k1 y hy
    split
    · refine ⟨this.1, fun n hn => ?_⟩
      obtain ⟨z, hz, rfl⟩ := Option.map_eq_some_iff.mp hn
      exact k2 z hz
    · exact this
  all_goals grind [Unnamed, Unasked]

theorem Apart.samplesDistinct_act (p : Apart s) (a : Act i n m s h s' h') :
    (s'.samples.map (·.op)).Nodup := by
  have k1 := p.samplesDistinct
  acts a <;> grind [Unnamed, Unasked]

theorem Apart.marks_act (p : Apart s) (a : Act i n m s h s' h') : ∀ m ∈ s'.marks,
    m.interrupt.op ≤ s'.ticket ∧ s'.interrupt.map (·.op) ≠ some m.interrupt.op ∧
      ∀ x ∈ s'.samples, x.by_ ≠ some m.interrupt.op := by
  have k1 := p.marks
  have k2 := p.marksDistinct
  acts a <;> grind [Unnamed, Unasked]

theorem Apart.marksDistinct_act (p : Apart s) (a : Act i n m s h s' h') :
    (s'.marks.map (·.interrupt.op)).Nodup := by
  have k1 := p.marks
  have k2 := p.marksDistinct
  acts a <;> grind [Unnamed, Unasked]

theorem Apart.interrupt_act (p : Apart s) (a : Act i n m s h s' h') :
    ∀ x ∈ s'.interrupt, x.op ≤ s'.ticket := by
  have k1 := p.marks
  have k2 := p.interrupt
  acts a <;> grind [Unnamed, Unasked]

theorem Apart.cut_act (p : Apart s) (a : Act i n m s h s' h') :
    ∀ x ∈ s'.samples, x.by_.isSome → x.cut = true := by
  have k1 := p.cut
  acts a <;> grind

/-- An interrupt with a new ticket cuts samples only while no operation is in progress. -/
theorem Apart.cuts (p : Apart s) (k : Sound s) {t : Nat} (hc : s.canBeInterrupted = true)
    (hn : ∀ x ∈ s.samples, x.by_ ≠ some t) : ∀ x ∈ s.samples.map fun x =>
      if !x.cut && !x.ended then { x with cut := true, by_ := some t } else x,
        x.by_ = some t → s.op = .none := by
  intro x hx hb
  obtain ⟨y, hy, rfl⟩ := List.mem_map.mp hx
  have h1 := p.cut y hy
  have h2 := k.uncut hc y hy
  have h3 := hn y hy
  cases h4 : y.cut <;> cases h5 : y.ended <;> cases h6 : y.by_ <;> simp_all

theorem Apart.cutter_act (p : Apart s) (k : Sound s) (a : Act i n m s h s' h') :
    s'.canBeInterrupted = true → ∀ x ∈ s'.samples, ∀ n, x.by_ = some n →
      s'.interrupt.map (·.op) = some n → s'.op = .none := by
  have k1 := p.marks
  have k2 := p.cutter
  have k3 := k.uncut
  have k4 := k.samples
  have k5 := k.landed
  acts a
  case interrupt hc _ _ hn =>
    rintro - x hx _ hb ⟨⟩
    have := p.cuts k hc hn.2.1 x hx hb
    simp [this]
  case markHit t before after _ hm hp _ hr hi =>
    rintro hc x hx _ hb ⟨⟩
    have hc : s.canBeInterrupted = true := hc
    have := p.cuts k hc (k1 t (by simp [hm])).2.2 x hx hb
    simp [this]
  case abortSamples hh =>
    intro hc x hx n hb hi
    have hc : s.canBeInterrupted = true := hc
    obtain ⟨y, hy, rfl⟩ := List.mem_map.mp hx
    have h1 := p.cut y hy
    have h2 := k3 hc y hy
    have h3 := k2 hc y hy n
    cases h4 : y.cut <;> cases h5 : y.ended <;> cases h6 : y.by_ <;> simp_all
  case nextDropped =>
    have := k.kept _ (by rw [‹s.pending = _ :: _›]; exact List.mem_cons_self ..) ‹_›
    rcases ‹s.op = .none ∧ _› with ⟨-, hs | hs⟩
    · simp [hs]
    · simp [hs, isDispatch] at this
  case started after op next _ hn _ hw =>
    have := (k.idle_of (t := next) (by simp [thens, hw])
      (.inl (by rcases hn with h | h <;> rw [h] <;> rfl))).samples
    simp [this]
  case landedUnheard =>
    have := k.done _ _ _ (by rw [thens, ‹s.writing = _›]; simp; exact .inl ⟨rfl, rfl, rfl⟩)
    have hs : s.samples = [] := Classical.byContradiction fun hs => by
      rcases k4 hs with h | ⟨x, h⟩ <;> simp [h] at this
    simp [hs]
  all_goals grind [Unnamed, Unasked, canBeInterrupted]

theorem Apart.act (p : Apart s) (k : Sound s) (a : Act i n m s h s' h') : Apart s' where
  pending := p.pending_act a
  pendingDistinct := p.pendingDistinct_act a
  samples := p.samples_act a
  samplesDistinct := p.samplesDistinct_act a
  marks := p.marks_act a
  marksDistinct := p.marksDistinct_act a
  interrupt := p.interrupt_act a
  cut := p.cut_act a
  cutter := p.cutter_act k a

end State
end Machine
