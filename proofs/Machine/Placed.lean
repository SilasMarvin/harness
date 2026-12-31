import Machine.Window

/-!
# What each ticket was brought for
-/

namespace Machine

open History

/-- The ticket `t` was brought for an operation. -/
def Begins (b : Nat → Option Input) (t : Nat) : Prop := ∃ request, b t = some (.begin t request)

/-- The ticket `t` was brought for something other than an operation or a wait for input. -/
def Beside (b : Nat → Option Input) (t : Nat) : Prop :=
  ∃ j, b t = some j ∧ (∀ request, j ≠ .begin t request) ∧ ∀ how, j ≠ .receive t how

namespace State

variable {i j : Input} {n m : Nat} {s s' u : State} {h h' : Option Held}
  {b : Nat → Option Input}

/-- Where the state holds which tickets. `b` says which input brought each. -/
structure Placed (b : Nat → Option Input) (i : Input) (s : State) (h : Option Held) : Prop where
  own : ∀ t, i.ticket = some t → b t = some i
  op : ∀ t, s.op.ticket = some t → Begins b t
  call : ∀ t cut, s.op = .call t cut → s.stepping = true → b t = some (.begin t .step)
  context : ∀ t cut, s.op = .context t cut → s.stepping = false
  dispatch : ∀ t max, s.op = .dispatch t max → s.dropped = false → s.stepping = false
  landing : ∀ t r, .done t r true ∈ s.thens → Begins b t ∧ r = .ok .completed ∧
    (s.stepping = true → b t = some (.begin t .step))
  landed : ∀ t, s.landed = some t → Begins b t ∧
    (s.stepping = true → b t = some (.begin t .step))
  pending : ∀ p ∈ s.pending, b p.op = some (.begin p.op p.request)
  samples : ∀ x ∈ s.samples, Begins b x.op ∧ (x.ended = false → s.stepping = false)
  waits : ∀ w ∈ s.waits, b w.op = some (.receive w.op w.how) ∧ w.how ≠ .take ∧
    (s.inboxClosed = true → s.phase = .running → w.how = .ready)
  thens : ∀ x ∈ s.thens, ∀ t ∈ x.owed, Beside b t
  resume : ∀ r, s.resume = some r → Beside b r.op
  interrupt : ∀ x, s.interrupt = some x → Beside b x.op
  marks : ∀ m ∈ s.marks, Beside b m.interrupt.op
  telling : ∀ t ∈ s.telling, Begins b t ∨
    b t = some (.receive t .ready) ∧ s.inboxClosed = true
  roused : ∀ t ∈ s.roused, ∃ how, b t = some (.receive t how)
  asked : ∀ x, h = some x → ∀ request, x.request = some request →
    b x.op = some (.begin x.op request) ∧
      (i.goesOn = true → s.stepping = decide (request = .step))
  ended : ∀ x, h = some x → i.ends x.op →
    Begins b x.op ∧ (s.stepping = true → b x.op = some (.begin x.op .step))
  learns : ∀ x, h = some x → i.reports = true →
    Begins b x.op ∨ b x.op = some (.receive x.op .ready) ∧ s.inboxClosed = true

theorem Input.ends_begins {op : Nat} (h : i.ends op) (g : i.goesOn = true) : False := by
  cases i <;> simp [Input.ends, Input.goesOn] at h g

theorem Placed.op_act (k : Placed b i s h)
    (a : Act i n m s h s' h') : ∀ t, s'.op.ticket = some t → Begins b t := by
  obtain ⟨-, k2, -, -, -, k5, k6, k7, -, -, -, -, -, -, -, -, k15, k16, -⟩ := k
  try simp only [Begins, Beside, thens] at *
  acts a
  case writeLast hc _ _ _ _ _ _ _ _ =>
    rcases hc with ⟨hr, -⟩ | hc
    · obtain ⟨r, hr⟩ := Option.isSome_iff_exists.mp hr
      grind [Op.ticket]
    · grind [Op.ticket]
  all_goals first | exact k2 | try grind [Op.ticket]

theorem Placed.call_act (k : Placed b i s h)
    (a : Act i n m s h s' h') :
    ∀ t cut, s'.op = .call t cut → s'.stepping = true → b t = some (.begin t .step) := by
  obtain ⟨-, -, k3, -, -, -, -, -, -, -, -, -, -, -, -, -, k15, -, -⟩ := k
  try simp only [Begins, Beside, thens] at *
  acts a
  all_goals first | exact k3 | try grind [Op.ticket]

theorem Placed.context_act (k : Placed b i s h)
    (a : Act i n m s h s' h') : ∀ t cut, s'.op = .context t cut → s'.stepping = false := by
  obtain ⟨-, -, -, k4, -, -, -, -, -, -, -, -, -, -, -, -, k15, -, -⟩ := k
  try simp only [Begins, Beside, thens] at *
  acts a
  all_goals first | exact k4 | try grind

theorem Placed.dispatch_act (k : Placed b i s h)
    (a : Act i n m s h s' h') :
    ∀ t max, s'.op = .dispatch t max → s'.dropped = false → s'.stepping = false := by
  obtain ⟨-, -, -, -, k4, -, -, -, -, -, -, -, -, -, -, -, k15, -, -⟩ := k
  try simp only [Begins, Beside, thens] at *
  acts a
  all_goals first | exact k4 | try grind

theorem Placed.landing_act (k : Placed b i s h) (g : Sound s)
    (a : Act i n m s h s' h') : ∀ t r, .done t r true ∈ s'.thens → Begins b t ∧ r = .ok .completed ∧
      (s'.stepping = true → b t = some (.begin t .step)) := by
  obtain ⟨-, -, -, -, -, k5, -, -, -, -, -, -, -, -, -, -, k15, k16, -⟩ := k
  try simp only [Begins, Beside, thens] at *
  have gd := g.done
  acts a
  case writeLast hc _ _ _ _ _ _ _ _ =>
    rcases hc with ⟨hr, _⟩ | hc
    · obtain ⟨r, hr⟩ := Option.isSome_iff_exists.mp hr
      grind
    · grind
  all_goals first | exact k5 | try grind

theorem Placed.landed_act (k : Placed b i s h)
    (a : Act i n m s h s' h') : ∀ t, s'.landed = some t → Begins b t ∧
      (s'.stepping = true → b t = some (.begin t .step)) := by
  obtain ⟨-, -, -, -, -, k5, k6, -, -, -, -, -, -, -, -, -, -, -, -⟩ := k
  try simp only [Begins, Beside, thens] at *
  acts a
  all_goals first | exact k6 | try grind

theorem Placed.pending_act (k : Placed b i s h)
    (a : Act i n m s h s' h') : ∀ p ∈ s'.pending, b p.op = some (.begin p.op p.request) := by
  obtain ⟨k1, -, -, -, -, -, -, k7, -, -, -, -, -, -, -, -, -, -, -⟩ := k
  try simp only [Begins, Beside, thens] at *
  acts a
  all_goals first | exact k7 | try grind [mem_dropAll, Pending.drop, Input.ticket]

theorem Placed.samples_act (k : Placed b i s h)
    (a : Act i n m s h s' h') :
    ∀ x ∈ s'.samples, Begins b x.op ∧ (x.ended = false → s'.stepping = false) := by
  obtain ⟨-, -, -, -, -, -, -, -, k8, -, -, -, -, -, -, -, k15, k16, -⟩ := k
  try simp only [Begins, Beside, thens] at *
  acts a
  all_goals first | exact k8 | try grind

theorem Placed.waits_act (k : Placed b i s h) (g : Sound s)
    (a : Act i n m s h s' h') :
    ∀ w ∈ s'.waits, b w.op = some (.receive w.op w.how) ∧ w.how ≠ .take ∧
      (s'.inboxClosed = true → s'.phase = .running → w.how = .ready) := by
  obtain ⟨k1, -, -, -, -, -, -, -, -, k9, -, -, -, -, -, -, -, -, -⟩ := k
  try simp only [Begins, Beside, thens] at *
  have gi : ∀ t ∈ s.thens, t.isStart = true → s.waits = [] :=
    fun t ht hs => (g.idle_of ht (.inl hs)).waits
  acts a
  case started hn _ hw =>
    have := gi _ (by rw [hw]; exact List.mem_cons_self ..)
      (by rcases hn with rfl | rfl <;> rfl)
    simp [this]
  all_goals first | exact k9 | try grind [Input.ticket, Then.isStart]

theorem Placed.thens_act (k : Placed b i s h)
    (a : Act i n m s h s' h') : ∀ x ∈ s'.thens, ∀ t ∈ x.owed, Beside b t := by
  obtain ⟨k1, -, -, -, -, -, -, -, -, -, k10, k11, k12, -, -, -, -, -, -⟩ := k
  have own : ∀ t, i.ticket = some t → (∀ request, i ≠ .begin t request) →
      (∀ how, i ≠ .receive t how) → Beside b t := fun t h1 h2 h3 => ⟨i, k1 t h1, h2, h3⟩
  generalize Beside b = B at *
  acts a
  all_goals first | exact k10 | try grind [Input.ticket, Then.owed]

theorem Placed.resume_act (k : Placed b i s h)
    (a : Act i n m s h s' h') : ∀ r, s'.resume = some r → Beside b r.op := by
  obtain ⟨k1, -, -, -, -, -, -, -, -, -, -, k11, -, -, -, -, -, -, -⟩ := k
  have own : ∀ t, i.ticket = some t → (∀ request, i ≠ .begin t request) →
      (∀ how, i ≠ .receive t how) → Beside b t := fun t h1 h2 h3 => ⟨i, k1 t h1, h2, h3⟩
  generalize Beside b = B at *
  acts a
  case resume hi _ _ _ hr =>
    have := (planned hr).1
    grind [Input.ticket, thens]
  all_goals first | exact k11 | try grind [Input.ticket, thens]

theorem Placed.interrupt_act (k : Placed b i s h) (hi : i.isInterrupt = false)
    (a : Act i n m s h s' h') : ∀ x, s'.interrupt = some x → Beside b x.op := by
  obtain ⟨-, -, -, -, -, -, -, -, -, -, -, -, k12, k13, -, -, -, -, -⟩ := k
  generalize Beside b = B at *
  acts a
  all_goals first | exact k12 | try grind [Input.isInterrupt]

theorem Placed.marks_act (k : Placed b i s h) (hi : i.isInterrupt = false)
    (a : Act i n m s h s' h') : ∀ m ∈ s'.marks, Beside b m.interrupt.op := by
  obtain ⟨-, -, -, -, -, -, -, -, -, -, -, -, -, k13, -, -, -, -, -⟩ := k
  generalize Beside b = B at *
  acts a
  all_goals first | exact k13 | try grind [Input.isInterrupt]

theorem Placed.telling_act (k : Placed b i s h)
    (a : Act i n m s h s' h') : ∀ t ∈ s'.telling, Begins b t ∨
      b t = some (.receive t .ready) ∧ s'.inboxClosed = true := by
  obtain ⟨-, -, -, -, -, -, -, -, -, -, -, -, -, -, k14, -, -, -, k17⟩ := k
  try simp only [Begins, Beside, thens] at *
  acts a
  all_goals first | exact k14 | try grind [St.without]

theorem Placed.roused_act (k : Placed b i s h) (a : Act i n m s h s' h') :
    ∀ t ∈ s'.roused, ∃ how, b t = some (.receive t how) := by
  have k1 := k.own
  have k9 := fun w hw => (k.waits w hw).1
  have k15 := k.roused
  clear k
  acts a
  case returned =>
    intro t ht
    refine k15 t ?_
    unfold lastRest at ht
    generalize s.op.ticket = o at ht
    cases s.waitsForInput <;> cases o <;> grind [St.without]
  all_goals first | exact k15 | try grind [Input.ticket, St.without]

theorem Placed.asked_act (k : Placed b i s h)
    (a : Act i n m s h s' h') : ∀ x, h' = some x → ∀ request, x.request = some request →
      b x.op = some (.begin x.op request) ∧
        (i.goesOn = true → s'.stepping = decide (request = .step)) := by
  obtain ⟨-, -, -, -, -, -, -, k7, -, -, -, -, -, -, -, -, k15, -, -⟩ := k
  try simp only [Begins, Beside, thens] at *
  acts a
  all_goals first | exact k15 | try grind [Pending.held]

theorem Placed.ended_act (k : Placed b i s h) (hi : i.isInterrupt = false)
    (a : Act i n m s h s' h') : ∀ x, h' = some x → i.ends x.op →
      Begins b x.op ∧ (s'.stepping = true → b x.op = some (.begin x.op .step)) := by
  obtain ⟨-, k2, k3, k4, kd, -, -, k7, k8, -, -, -, -, -, -, -, -, k16, -⟩ := k
  try simp only [Begins, Beside, thens] at *
  have hd : i.drops = true → i.reports = false ∧ ∀ op, ¬ i.ends op := by
    cases i <;> simp [Input.drops, Input.reports, Input.ends, Input.goesOn]
  have hg : ∀ op, i.goesOn = true → ¬ i.ends op := fun op h1 h2 => Input.ends_begins h2 h1
  acts a
  case chainEnded cut ms hm _ ho _ =>
    intro x hx _
    cases hx
    refine ⟨k2 _ (by rcases ho with h | h <;> simp [h, Op.ticket]), fun hs => ?_⟩
    rcases ho with h | h
    · simp [k4 _ _ h] at hs
    · exact k3 _ _ h hs
  case dispatched ho _ hd' _ =>
    intro x hx _
    cases hx
    exact ⟨k2 _ (by simp [ho, Op.ticket]), fun hs => by simp [kd _ _ ho hd'] at hs⟩
  all_goals first | exact k16 | try grind [Input.ends, Input.goesOn, Pending.held, Op.ticket]

theorem Placed.learns_act (k : Placed b i s h) (hi : i.isInterrupt = false)
    (a : Act i n m s h s' h') : ∀ x, h' = some x → i.reports = true →
      Begins b x.op ∨ b x.op = some (.receive x.op .ready) ∧ s'.inboxClosed = true := by
  obtain ⟨-, k2, -, -, -, -, -, k7, k8, k9, -, -, -, -, -, -, -, -, k17⟩ := k
  try simp only [Begins, Beside, thens] at *
  have hd : i.drops = true → i.reports = false ∧ ∀ op, ¬ i.ends op := by
    cases i <;> simp [Input.drops, Input.reports, Input.ends, Input.goesOn]
  have hg : ∀ op, i.goesOn = true → ¬ i.ends op := fun op h1 h2 => Input.ends_begins h2 h1
  acts a
  case chainEnded cut ms hm _ ho _ =>
    intro x hx _
    cases hx
    exact .inl (k2 _ (by rcases ho with h | h <;> simp [h, Op.ticket]))
  case dispatched ho _ _ _ =>
    intro x hx _
    cases hx
    exact .inl (k2 _ (by simp [ho, Op.ticket]))
  all_goals first | exact k17 | try grind [Input.reports, Input.goesOn, Pending.held, Op.ticket]

theorem Placed.act (k : Placed b i s h) (g : Sound s) (hi : i.isInterrupt = false)
    (a : Act i n m s h s' h') : Placed b i s' h' :=
  ⟨k.own, k.op_act a, k.call_act a, k.context_act a, k.dispatch_act a, k.landing_act g a,
    k.landed_act a, k.pending_act a, k.samples_act a, k.waits_act g a, k.thens_act a,
    k.resume_act a, k.interrupt_act hi a, k.marks_act hi a, k.telling_act a, k.roused_act a,
    k.asked_act a, k.ended_act hi a, k.learns_act hi a⟩

/-- Another input, which brings no ticket, takes nothing in hand. -/
theorem Placed.input (k : Placed b i s none) (hj : j.ticket = none) : Placed b j s none :=
  ⟨by simp [hj], k.op, k.call, k.context, k.dispatch, k.landing, k.landed, k.pending, k.samples,
    k.waits, k.thens, k.resume, k.interrupt, k.marks, k.telling, k.roused, by simp, by simp,
    by simp⟩

theorem Placed.mono {b' : Nat → Option Input} (k : Placed b i s none)
    (f : ∀ t x, b t = some x → b' t = some x) (hj : ∀ t, j.ticket = some t → b' t = some j) :
    Placed b' j s none := by
  have f1 : ∀ {t}, Begins b t → Begins b' t := fun ⟨r, h⟩ => ⟨r, f _ _ h⟩
  have f2 : ∀ {t}, Beside b t → Beside b' t := fun ⟨x, h, g⟩ => ⟨x, f _ _ h, g⟩
  exact ⟨hj, fun t h => f1 (k.op t h), fun t c h g => f _ _ (k.call t c h g), k.context,
    k.dispatch, fun t r h => ⟨f1 (k.landing t r h).1, (k.landing t r h).2.1,
      fun g => f _ _ ((k.landing t r h).2.2 g)⟩,
    fun t h => ⟨f1 (k.landed t h).1, fun g => f _ _ ((k.landed t h).2 g)⟩,
    fun p h => f _ _ (k.pending p h), fun x h => ⟨f1 (k.samples x h).1, (k.samples x h).2⟩,
    fun w h => ⟨f _ _ (k.waits w h).1, (k.waits w h).2⟩, fun x h t g => f2 (k.thens x h t g),
    fun r h => f2 (k.resume r h), fun x h => f2 (k.interrupt x h), fun m h => f2 (k.marks m h),
    fun t h => (k.telling t h).imp f1 fun g => ⟨f _ _ g.1, g.2⟩,
    fun t h => (k.roused t h).imp fun _ => f _ _, by simp, by simp, by simp⟩

/-- The input in hand was brought by the ticket it comes with. -/
theorem Placed.arrive (k : Placed (brought s.log) .deliver s none) (p : Posted .deliver s none)
    (hs : ¬ s.Stale i) : Placed (brought (s.arrive i).log) i (s.arrive i) i.held := by
  have h : Placed (brought (s.arrive i).log) i s none := k.mono (fun t x h => by
    simp only [State.arrive]; rw [brought_append, h]; rfl) fun t => p.brings hs
  refine ⟨h.own, h.op, h.call, h.context, h.dispatch, h.landing, h.landed, h.pending, h.samples,
    h.waits, h.thens, h.resume, h.interrupt, h.marks, h.telling, h.roused, ?_, ?_, ?_⟩ <;>
    have own := h.own <;> cases i <;>
    simp_all [Input.held, Pending.held, Input.ends, Input.reports, Input.goesOn, Input.ticket]

theorem Placed.next (k : Placed (brought s.log) i s h) (g : Sound s) (hi : i.isInterrupt = false)
    (a : Act i n m s h s' h') : Placed (brought s'.log) i s' h' := by
  obtain ⟨es, hl, he⟩ := a.returns
  rw [show brought s'.log = brought s.log from funext fun t => by rw [hl, brought_effects he]]
  exact k.act g hi a

theorem Placed.meet (k : Placed (brought s.log) .deliver s none) (p : Posted .deliver s none)
    (hs : ¬ s.Stale i) (a : Met i (s.arrive i) u) : Placed (brought u.log) .deliver u none := by
  have h : Placed (brought (s.arrive i).log) .deliver s none := k.mono (fun t x h => by
    simp only [State.arrive]; rw [brought_append, h]; rfl) (by simp [Input.ticket])
  have own := fun t => p.brings (i := i) hs (t := t)
  obtain ⟨es, hl, he⟩ : ∃ es, u.log = (s.arrive i).log ++ es ∧ ∀ e ∈ es, e.isEffect := by
    cases a
    · exact ⟨_, rfl, by simp [Event.isEffect]⟩
    · exact ⟨[], by simp, by simp⟩
    · simp only [abort, abortSamples, abortOp, abortCalls_eq, sayAll, List.append_assoc]
      refine ⟨_, rfl, ?_⟩
      grind [Event.isEffect]
  rw [show brought u.log = brought (s.arrive i).log from
    funext fun t => by rw [hl, brought_effects he]]
  clear hl he k
  generalize brought (s.arrive i).log = b at *
  cases a with
  | told => exact ⟨h.own, h.op, h.call, h.context, h.dispatch, h.landing, h.landed, h.pending,
      h.samples, h.waits, h.thens, h.resume, h.interrupt, h.marks, h.telling, h.roused, h.asked,
      h.ended, h.learns⟩
  | noted hi =>
    refine ⟨h.own, h.op, h.call, h.context, h.dispatch, h.landing, h.landed, h.pending,
      h.samples, h.waits, h.thens, h.resume, h.interrupt, fun m hm => ?_, h.telling, h.roused,
      h.asked, h.ended, h.learns⟩
    rcases List.mem_append.mp hm with hm | hm
    · exact h.marks m hm
    · cases List.mem_singleton.mp hm
      exact ⟨i, own _ (by rw [hi]; rfl), by simp [hi], by simp [hi]⟩
  | accepted hi =>
    have ho : ∀ t, i.ticket = some t → i.isInterrupt = true → Beside b t := fun t ht hi =>
      ⟨i, own t ht, by rintro _ rfl; simp [Input.isInterrupt] at hi,
        by rintro _ rfl; simp [Input.isInterrupt] at hi⟩
    simp only [abort, abortSamples, abortOp, abortCalls_eq, sayAll]
    refine ⟨h.own, ?_, ?_, ?_, ?_, h.landing, h.landed, h.pending, ?_, h.waits, h.thens,
      h.resume, ?_, h.marks, h.telling, h.roused, h.asked, h.ended, h.learns⟩
    · have := h.op
      simp only [State.arrive]
      cases hq : s.op <;> simp_all [Op.ticket]
    · have := h.call
      simp only [State.arrive]
      cases hq : s.op <;> simp_all
    · have := h.context
      simp only [State.arrive]
      cases hq : s.op <;> simp_all
    · have := h.dispatch
      simp only [State.arrive]
      cases hq : s.op <;> simp_all
    · intro x hx
      obtain ⟨y, hy, rfl⟩ := List.mem_map.mp hx
      split <;> exact h.samples y hy
    · rintro x hx
      cases hx
      rcases hi with ⟨rfl, -⟩ | ⟨d, rfl, -, -⟩ <;> exact ho _ rfl rfl

theorem Placed.take (k : Placed (brought s.log) .deliver s none) (p : Posted .deliver s none)
    (g : Good s) (c : i.Counted) (hs : ¬ s.Stale i) :
    Placed (brought ((s.arrive i).take i).log) .deliver ((s.arrive i).take i) none := by
  by_cases hi : i.isInterrupt = true
  · exact k.meet p hs (take_met _ hi)
  simp only [Bool.not_eq_true] at hi
  have ka := k.arrive p hs
  refine (g.take_ind (P := fun t h => Placed (brought t.log) i t h) c hs (fun _ => ka) ?_
    fun g _ p a => p.next g.sound hi a).input rfl
  intro d w n m t h hd _ a _
  subst hd
  exact ka.next (g.sound.arrive _ _) hi a

theorem Placed.step (k : Placed (brought s.log) .deliver s none) (p : Posted .deliver s none)
    (g : Good s) (c : i.Counted) : Placed (brought (s.step i).log) .deliver (s.step i) none := by
  rcases step_eq s i with ⟨-, h⟩ | ⟨hs, h⟩ <;> rw [h]
  · have h : Placed (brought (s.log ++ [.input i] ++ [.effect (.refused .usedTicket)]))
        .deliver s none := k.mono (fun t x h => by
      rw [brought_append, brought_append, h]; rfl) (by simp [Input.ticket])
    exact ⟨h.own, h.op, h.call, h.context, h.dispatch, h.landing, h.landed, h.pending,
      h.samples, h.waits, h.thens, h.resume, h.interrupt, h.marks, h.telling, h.roused, h.asked,
      h.ended, h.learns⟩
  · exact (g.take c hs).settle_held (P := fun t h => Placed (brought t.log) .deliver t h)
      (k.take p g c hs) fun g p a => p.next g.sound rfl a

theorem Placed.new (keepParked : Bool) :
    Placed (brought (State.new keepParked).log) .deliver (.new keepParked) none := by
  constructor <;> simp [State.new, State.thens, Op.ticket, Input.ticket]

/-- What the policy asked for and has no answer to is in progress, or in hand. -/
theorem Placed.engaged (k : Placed b i s h) (g : Sound s) {t : Nat} (ht : t ∈ s.owed h)
    (hb : Begins b t) : s.isEngaged = true ∨ ∃ x, h = some x ∧ x.op = t := by
  have no : ¬ Beside b t := by
    rintro ⟨j, h1, h2, -⟩
    obtain ⟨r, hb⟩ := hb
    exact h2 r (Option.some.inj (h1.symm.trans hb))
  unfold State.owed at ht
  simp only [List.mem_append] at ht
  rcases ht with ((((((((ht | ht) | ht) | ht) | ht) | ht) | ht) | ht) | ht) | ht
  · simp at ht; exact .inr ht
  · simp at ht; obtain ⟨x, hx, rfl⟩ := ht; exact absurd (k.resume x hx) no
  · obtain ⟨u, hu, ht⟩ := List.mem_flatMap.mp ht
    exact absurd (k.thens u hu t ht) no
  · left
    unfold opOwed at ht
    split at ht <;> simp at ht
    unfold isEngaged
    cases hq : s.op <;> simp_all [Op.ticket]
  · left
    simp only [pendingOwed, List.mem_map, List.mem_filter, Bool.not_eq_eq_eq_not,
      Bool.not_true] at ht
    obtain ⟨p, ⟨h1, h2⟩, -⟩ := ht
    have : s.pending.any (!·.dropped) = true := List.any_eq_true.mpr ⟨p, h1, by simp [h2]⟩
    simp [isEngaged, this]
  · left
    have : s.samples ≠ [] := by rintro h; simp [h] at ht
    simp [isEngaged, this]
  · simp at ht
    obtain ⟨w, hw, rfl⟩ := ht
    obtain ⟨r, hb⟩ := hb
    exact absurd ((k.waits w hw).1.symm.trans hb) (by simp)
  · simp at ht; obtain ⟨x, hx, rfl⟩ := ht; exact absurd (k.interrupt x hx) no
  · simp at ht; obtain ⟨x, hx, rfl⟩ := ht; exact absurd (k.marks x hx) no
  · left
    obtain ⟨x, hx⟩ := g.telling (List.ne_nil_of_mem ht)
    simp [isEngaged, hx, List.ne_nil_of_mem ht]

end State
end Machine
