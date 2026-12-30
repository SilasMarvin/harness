import Machine.Finding

/-!
# What a dispatch found holds from one step to the next
-/

namespace Machine

open History

theorem book_unwritten {log : List Event} (h : ∀ items, .effect (.write items) ∉ log) :
    book log = ⟨[], none⟩ := by
  induction log using snoc_induction with
  | nil => rfl
  | snoc log e ih =>
    simp only [List.mem_append, List.mem_singleton, not_or] at h
    rw [book_snoc, ih fun items => (h items).1]
    cases e with
    | effect e => cases e <;> first | rfl | exact absurd rfl (h _).2
    | input i =>
      cases i with
      | written d => cases d <;> rfl
      | _ => rfl

namespace State

variable {i : Input} {n m : Nat} {s s' u : State} {h h' : Option Held}

theorem returned_phase (g : Sound s) : s.returned.phase ≠ .running := by
  by_cases hp : s.phase = .running
  · rw [returned_eq g hp]
    repeat' split
    all_goals simp [abortCalls_eq, forgetInterrupts, forgetInterrupt, sayAll, say, leave]
  · unfold returned
    rwa [ite_eq_left hp]

/-- Before an agent began, nothing was found: so it is known whatever journal it resumes from. -/
theorem Finding.rebase {base : List Entry} (k : Finding [] i s h) (hp : s.phase = .new)
    (hw : ∀ items, .effect (.write items) ∉ s.log) (p : Placing i s) : Finding base i s h := by
  have none : ∀ {past rest : List Event} {t : Nat}, s.log = past ++ rest →
      ¬ FoundOpen [] past t := by
    rintro past rest t hl ⟨before, after, rfl, -, h⟩
    refine h ?_
    have := book_unwritten (log := before) fun items hm => hw items (by simp [hl, hm])
    unfold Machine.durable
    rw [this]
    rfl
  refine ⟨fun t max h1 h2 => ?_, k.spares, k.runs, k.gone, k.reported,
    fun past t r rest max h1 h2 => ?_⟩
  · exact absurd (k.found t max h1 h2) (none (rest := []) (by simp))
  · rcases k.log past t r rest max h1 h2 with h | h | h | ⟨h, -⟩ | ⟨rfl, -⟩
    · exact .inl h
    · exact .inr (.inl h)
    · exact .inr (.inr (.inl h))
    · exact absurd h (none h1)
    · exact absurd (h1 ▸ by simp) (p.early (.inl hp) t)

theorem Passed.brought {r : Prop} {t : Nat} (h : s.Passed r none t)
    (p : Placed (brought s.log) .deliver s none) : ∃ j, brought s.log t = some j := by
  rcases h with ⟨h, -⟩ | h | ⟨-, _, h, -⟩
  · obtain ⟨q, h⟩ := p.op t h
    exact ⟨_, h⟩
  · rcases p.telling t h with ⟨q, h⟩ | ⟨h, -⟩ <;> exact ⟨_, h⟩
  · cases h

/-- What passes without an action, and answers no operation, finds nothing. -/
theorem Finding.extend {base : List Entry} (k : Finding base .deliver s none)
    (own : ∀ {r t}, s.Passed r none t → ∃ j, brought s.log t = some j) {es : List Event}
    (hl : u.log = s.log ++ es) (mute : ∀ e ∈ es, e.isMute = true)
    (hr : ∀ t r, .effect (.reply t r) ∈ es → NoBegin (brought s.log) t)
    (queue : u.queue = s.queue) (dropped : u.dropped = s.dropped) (telling : u.telling = s.telling)
    (phase : u.phase = s.phase) (landed : u.landed = s.landed) (pending : u.pending = s.pending)
    (op : u.op.ticket = s.op.ticket) (held : i.reports = true → h = none) :
    Finding base i u h := by
  have back : ∀ {t q r}, s.Passed r none t → brought u.log t = some (.begin t q) →
      brought s.log t = some (.begin t q) := fun {t q r} h1 h2 => by
    obtain ⟨j, h⟩ := own h1
    rwa [h, ← brought_more h es, ← hl]
  have forsaken : Forsaken .deliver s → Forsaken i u := fun k => by
    refine ⟨fun h1 t h2 => ?_, fun t h1 => ?_, fun p h1 h2 => ?_⟩ <;> rw [hl]
    · obtain ⟨h3, h4⟩ := k.op (dropped ▸ h1) t (op ▸ h2)
      exact ⟨admitted_append h3 es, .inl (List.mem_append_left _ (h4.resolve_right (by simp)))⟩
    · exact admitted_append (k.landed t (landed ▸ h1)) es
    · obtain ⟨h3, h4⟩ := k.pending p (pending ▸ h1) h2
      exact ⟨admitted_append h3 es, .inl (List.mem_append_left _ (h4.resolve_right (by simp)))⟩
  refine ⟨fun t max h1 h2 => ?_, fun before items rest h1 t max h2 h3 => ?_, fun t h1 => ?_,
    fun h => forsaken (k.gone (phase ▸ h)), queue ▸ k.reported, fun past t r rest max h1 h2 => ?_⟩
  · have h3 : s.Passed (Input.deliver.reports = true) none t := by
      rcases h2 with ⟨h2, h3⟩ | h2 | ⟨h2, x, h3, -⟩
      · exact .inl ⟨op ▸ h2, dropped ▸ h3⟩
      · exact .inr (.inl (telling ▸ h2))
      · rw [held h2] at h3; cases h3
    rw [hl]
    exact (k.found t max (back h3 h1) h3).append es
  · rw [hl] at h1
    rcases split_append h1 with ⟨more, h4, -⟩ | ⟨mid, -, h4⟩
    · rcases k.spares before items more h4 t max h2 h3 with h5 | h5 | h5 | h5 | ⟨-, _, h5, -⟩
      · exact .inl h5
      · rw [hl, replies_append]; exact .inr (.inl (List.mem_append_left _ h5))
      · exact .inr (.inr (.inl ⟨op ▸ h5.1, dropped ▸ h5.2⟩))
      · exact .inr (.inr (.inr (.inl (telling ▸ h5))))
      · cases h5
    · have := mute (.effect (.write items)) (h4 ▸ by simp); simp [Event.isMute] at this
  · rw [hl] at h1 ⊢
    rcases List.mem_append.mp h1 with h1 | h1
    · obtain ⟨j, h2, h3⟩ := k.runs t h1
      exact ⟨j, brought_more h2 es, h3⟩
    · have := mute _ h1; simp [Event.isMute] at this
  · rw [hl] at h1
    rcases split_append h1 with ⟨more, h3, -⟩ | ⟨mid, rfl, h3⟩
    · exact k.log past t r more max h3 h2
    · obtain ⟨j, h4, h5⟩ := (hr t r (h3 ▸ by simp)).more mid
      exact absurd (Option.some.inj (h4.symm.trans h2)) (h5 _)

theorem Finding.arrive {base : List Entry} (k : Finding base .deliver s none) (o : Outside s) :
    Finding base i (s.arrive i) i.held :=
  k.extend (·.brought o.placed) (es := [.input i]) rfl (by simp [Event.isMute]) (by simp) rfl
    rfl rfl rfl rfl rfl rfl fun h => by cases i <;> first | rfl | cases h

theorem Finding.meet {base : List Entry} (k : Finding base .deliver s none) (o : Outside s)
    (hs : ¬ s.Stale i) (a : Met i (s.arrive i) u) (hi : i.isInterrupt = true) :
    Finding base .deliver u none := by
  have own := (o.placed.arrive o.ledger.posted hs).own
  have ka : Finding base .deliver (s.arrive i) none :=
    k.extend (·.brought o.placed) (es := [.input i]) rfl (by simp [Event.isMute]) (by simp) rfl rfl
      rfl rfl rfl rfl rfl (by simp)
  have there : ∀ {r t}, (s.arrive i).Passed r none t →
      ∃ j, brought (s.arrive i).log t = some j := fun {r t} h => by
    obtain ⟨j, h⟩ := Passed.brought (s := s) (r := r) (t := t) h o.placed
    exact ⟨j, brought_more h _⟩
  cases a with
  | @told op r ht hr =>
    refine ka.extend there (es := [.effect (.reply op r)]) rfl (by simp [Event.isMute]) ?_ rfl rfl
      rfl rfl rfl rfl rfl (by simp)
    intro t r' h
    obtain ⟨rfl, rfl⟩ : t = op ∧ r' = r := by simpa using h
    exact ⟨i, own t ht, by rintro q rfl; cases hi⟩
  | noted =>
    exact ka.extend there (es := []) (by simp) (by simp) (by simp) rfl rfl rfl rfl rfl rfl rfl
      (by simp)
  | accepted =>
    simp only [abort, abortSamples, abortOp, abortCalls_eq, sayAll, List.append_assoc]
    refine ka.extend there rfl ?_ ?_ rfl rfl rfl rfl rfl rfl ?_ (by simp)
    · grind [Event.isMute]
    · grind
    · grind [Op.ticket]

/-- The journal that the agent continues once an input is taken. -/
theorem Journaled.take (g : Good s) (c : i.Counted) (hs : ¬ s.Stale i)
    {base : List Entry} (j : Journaled base s) :
    ∃ base', Journaled base' ((s.arrive i).take i) ∧ (base' = base ∨ s.phase = .new) := by
  refine (g.take_ind (P := fun t _ => (s.phase ≠ .new → t.phase ≠ .new) ∧
    ∃ base', Journaled base' t ∧ (base' = base ∨ s.phase = .new)) c hs ?_ ?_ ?_).2
  · exact fun hw => ⟨id, base, j.arrive i _ hw, .inl rfl⟩
  · intro d v n m t h hi hw a ht
    subst hi
    exact ⟨a.begun, base, (j.answer hw d _).act a (g.sound.arrive _ _).new_writing ht, .inl rfl⟩
  · intro n m t t' h h' g _ ⟨p1, base', j', hb⟩ a
    refine ⟨fun h => a.begun (p1 h), ?_⟩
    obtain ⟨base'', j'', hb'⟩ := j'.act g.counted g.given a g.sound
    refine ⟨base'', j'', Classical.or_iff_not_imp_right.mpr fun hn => ?_⟩
    exact (hb'.resolve_right (p1 hn)).trans (hb.resolve_right hn)

/-- `base` is the journal the agent continues, and what each dispatch found in it is known. -/
def Founds (i : Input) (s : State) (h : Option Held) : Prop :=
  ∃ base, Journaled base s ∧ Finding base i s h

theorem Founds.act (k : Founds i s h) (f : Fair s) (g : Weighs i s h) (g' : Weighs i s' h')
    (w : Within i s h) (w' : Within i s' h') (a : Act i n m s h s' h') : Founds i s' h' := by
  obtain ⟨base, j, k⟩ := k
  obtain ⟨base', j', hb⟩ := j.act f.counted f.given a f.sound
  refine ⟨base', j', ?_⟩
  by_cases hp : s.phase = .new
  · obtain ⟨rfl, -, hw⟩ := j.new hp
    exact (k.rebase hp hw w.placing).act g g' w w' (fun _ h => absurd hp h) a
  · obtain rfl := hb.resolve_right hp
    exact k.act g g' w w' (fun _ _ => j) a

/-- What holds between two steps. -/
structure Founding (s : State) : Prop where
  concluding : Concluding s
  founds : Founds .deliver s none

theorem Founding.new (keepParked : Bool) : Founding (.new keepParked) := by
  refine ⟨.new _, [], .empty _, ?_⟩
  constructor <;> simp [State.new, State.Passed, Op.ticket]

theorem Finding.turn {base : List Entry} (k : Finding base i s none)
    (hr : i = .returned → s.phase ≠ .running) : Finding base .deliver s none :=
  { k with
    found := fun t max h1 h2 =>
      k.found t max h1 (h2.imp id (.imp id fun ⟨_, _, h, _⟩ => by cases h))
    gone := fun h => by
      have ne := fun hi => hr hi h
      obtain ⟨k1, k2, k3⟩ := k.gone h
      exact ⟨fun h1 t h2 => (k1 h1 t h2).imp id (.imp id fun h => absurd h ne), k2,
        fun p h1 h2 => (k3 p h1 h2).imp id (.imp id fun h => absurd h ne)⟩ }

theorem Founding.take (k : Founding s) (g : Good s) (c : i.Counted) (hs : ¬ s.Stale i) :
    Founds .deliver ((s.arrive i).take i) none := by
  have o := k.concluding.turning.outside
  have hr : i = .returned → ((s.arrive i).take i).phase ≠ .running := by
    rintro rfl; exact returned_phase (g.sound.arrive _ _)
  have ki := k.concluding.arrive hs
  obtain ⟨base, j, f⟩ := k.founds
  by_cases hi : i.isInterrupt = true
  · obtain ⟨base', j', hb⟩ := j.take g c hs
    refine ⟨base', j', Finding.meet ?_ o hs (take_met _ hi) hi⟩
    by_cases hp : s.phase = .new
    · obtain ⟨rfl, -, hw⟩ := j.new hp
      exact f.rebase hp hw o.placing
    · rwa [hb.resolve_right hp]
  simp only [Bool.not_eq_true] at hi
  by_cases hw : ∀ d, i ≠ .written d
  · obtain ⟨base', j', f'⟩ := (o.take_ind (P := fun t h => Weighs i t h ∧ Founds i t h) g c hs hi
      ⟨ki, base, j.arrive i _ (.inr hw), f.arrive o⟩ fun w w' f p a =>
        have p' := p.1.act w w' a
        ⟨p', p.2.act (f hw) p.1 p' w w' a⟩).2.2
    exact ⟨base', j', f'.turn hr⟩
  · simp only [Classical.not_forall, Decidable.not_not] at hw
    obtain ⟨d, rfl⟩ := hw
    obtain ⟨base', j', hb⟩ := j.take g c hs
    have f : Finding base' .deliver s none := by
      by_cases hp : s.phase = .new
      · obtain ⟨rfl, -, hw⟩ := j.new hp
        exact f.rebase hp hw o.placing
      · rwa [hb.resolve_right hp]
    exact ⟨base', j', ((o.take_ind (P := fun t h => Weighs (.written d) t h ∧
      Finding base' (.written d) t h) g c hs hi ⟨ki, f.arrive o⟩ fun w w' _ p a =>
        have p' := p.1.act w w' a
        ⟨p', p.2.act p.1 p' w w' (by simp [Input.goesOn]) a⟩).2.2).turn hr⟩

theorem Founding.step (k : Founding s) (g : Good s) (c : i.Counted) : Founding (s.step i) := by
  have o := k.concluding.turning.outside
  refine ⟨k.concluding.step g c, ?_⟩
  rcases step_eq s i with ⟨⟨op, ht, hop⟩, h⟩ | ⟨hs, h⟩ <;> rw [h]
  · obtain ⟨base, j, f⟩ := k.founds
    refine ⟨base, (j.arrive i s.ticket (.inr ?_)).say rfl,
      f.extend (·.brought o.placed) (es := [.input i, .effect (.refused .usedTicket)])
        (by simp [say]) (by simp [Event.isMute]) (by simp) rfl rfl rfl rfl rfl rfl rfl (by simp)⟩
    rintro d rfl
    cases ht
  · exact ((g.take c hs).settle_held (P := fun t h => Disciplined t ∧ Within .deliver t h ∧
      Weighs .deliver t h ∧ Founds .deliver t h) ⟨(o.ordered.take g c hs).disciplined,
        o.take g c hs, k.concluding.take g c hs, k.take g c hs⟩ fun g ⟨d, w, p, q⟩ a =>
          have d' := d.act w.drained g (by simp) a
          have w' := w.act rfl (g.act a) d' a
          have p' := p.act w w' a
          ⟨d', w', p', q.act g p p' w w' a⟩).2.2.2

end State
end Machine
