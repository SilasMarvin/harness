import Machine.Hears

/-!
# A dropped dispatch

The state remembers that the driver dropped it, for as long as its calls run.
-/

namespace Machine

open History

theorem asked_mem {log : List Event} {op : Nat} (h : (asked log op).isSome) :
    ∃ request, .input (.begin op request) ∈ log := by
  refine Classical.byContradiction fun hn => ?_
  have : asked log op = none := by
    simp only [asked, List.findSome?_eq_none_iff]
    intro e he
    split
    · split
      · rename_i ho; exact absurd ⟨_, ho ▸ he⟩ hn
      · rfl
    · rfl
  simp [this] at h

theorem WasDropped.append {log : List Event} {op : Nat} (more : List Event)
    (h : WasDropped log op) : WasDropped (log ++ more) op := by
  obtain ⟨past, rest, rfl, h⟩ := h
  exact ⟨past, rest ++ more, by simp, h⟩

/-- What was dropped by the end was before, or an event since dropped it. -/
theorem WasDropped.split {log more : List Event} {op : Nat} (h : WasDropped (log ++ more) op) :
    WasDropped log op ∨ .input (.drop op) ∈ more := by
  obtain ⟨past, rest, h, ha⟩ := h
  rcases State.split_append h with ⟨more', h1, -⟩ | ⟨mid, -, h2⟩
  · exact .inl ⟨past, more', h1, ha⟩
  · exact .inr (h2 ▸ by simp)

namespace State

variable {i : Input} {n m : Nat} {s t s' : State} {h h' : Option Held}

/-- What was dropped is marked so while it waits or runs its calls, except what `but` names. -/
structure Marked (but : Option Nat) (s : State) (h : Option Held) : Prop where
  op : ∀ d max, s.op = .dispatch d max → WasDropped s.log d → s.dropped = true ∨ but = some d
  pending : ∀ p ∈ s.pending, WasDropped s.log p.op → p.dropped = true ∨ but = some p.op
  held : ∀ x, h = some x → x.request.isSome → WasDropped s.log x.op → but = some x.op

theorem Marked.new (keepParked : Bool) : Marked none (.new keepParked) none := by
  constructor <;> simp [State.new]

theorem _root_.Machine.Act.undropped (a : Act i n m s h s' h') : ∀ p ∈ s'.pending,
    p.dropped = false → (∃ q ∈ s.pending, q.op = p.op ∧ q.dropped = false) ∨
      ∃ x, h = some x ∧ x.request.isSome ∧ x.op = p.op := by
  acts a
  case dropWaiting =>
    intro p hp hd
    obtain ⟨q, hq, rfl⟩ := List.mem_map.mp (List.mem_filter.mp hp).1
    refine .inl ⟨q, hq, ?_⟩
    unfold Pending.drop at hd ⊢
    split <;> simp_all
  case returned =>
    intro p hp hd
    simp [dropAll_dropped p hp] at hd
  all_goals grind [Pending.held]

theorem _root_.Machine.Act.takes (a : Act i n m s h s' h') : ∀ x, h' = some x →
    x.request.isSome → h = some x ∨ ∃ p ∈ s.pending, p.dropped = false ∧ p.op = x.op := by
  acts a <;> grind [Pending.held]

theorem Marked.act {but : Option Nat} (k : Marked but s h) (a : Act i n m s h s' h') :
    Marked but s' h' := by
  obtain ⟨es, hl, he⟩ := a.returns
  have back : ∀ {op}, WasDropped s'.log op → WasDropped s.log op := fun hw => by
    rw [hl] at hw
    exact hw.split.resolve_right fun h => absurd (he _ h) (by simp [Event.isEffect])
  refine ⟨fun d max ho hw => ?_, fun p hp hw => ?_, fun x hx hr hw => ?_⟩
  · cases hd : s'.dropped with
    | true => exact .inl rfl
    | false =>
      right
      rcases a.goes ho hd with ⟨h1, h2⟩ | ⟨x, h1, h2, rfl, -⟩
      · exact (k.op d max h1 (back hw)).resolve_left (by simp [h2])
      · exact k.held x h1 h2 (back hw)
  · cases hd : p.dropped with
    | true => exact .inl rfl
    | false =>
      right
      rcases a.undropped p hp hd with ⟨q, h1, h2, h3⟩ | ⟨x, h1, h2, h3⟩
      · exact h2 ▸ (k.pending q h1 (h2 ▸ back hw)).resolve_left (by simp [h3])
      · exact h3 ▸ k.held x h1 h2 (h3 ▸ back hw)
  · rcases a.takes x hx hr with h1 | ⟨p, h1, h2, h3⟩
    · exact k.held x h1 hr (back hw)
    · exact h3 ▸ (k.pending p h1 (h3 ▸ back hw)).resolve_left (by simp [h2])

/-- What the driver drops is marked so, if it goes on. -/
theorem dropOp_marks (g : Sound s) {op : Nat} (all : (s.owed none).count op ≤ 1) :
    (∀ max, (s.dropOp op).op = .dispatch op max → (s.dropOp op).dropped = true) ∧
      ∀ p ∈ (s.dropOp op).pending, p.op = op → p.dropped = true := by
  have wake : ∀ u : State, u.wakeIfNoneWaits.op = u.op ∧ u.wakeIfNoneWaits.dropped = u.dropped ∧
      u.wakeIfNoneWaits.pending = u.pending := by
    intro u; unfold wakeIfNoneWaits; split <;> exact ⟨rfl, rfl, rfl⟩
  have pending : ∀ p ∈ s.pending, p.op = op → op ∈ s.samples.map Sample.op ∨ op ∈ s.telling →
      p.dropped = true := by
    intro p hp ho h
    cases hd : p.dropped with
    | true => rfl
    | false =>
      have h1 : 0 < (pendingOwed s.pending).count op := List.count_pos_iff.mpr
        (List.mem_map.mpr ⟨p, List.mem_filter.mpr ⟨hp, by simp [hd]⟩, ho⟩)
      simp only [owed, List.count_append] at all
      rcases h with h | h <;> have := List.count_pos_iff.mpr h <;> omega
  by_cases hx : ∃ x ∈ s.samples, x.op = op
  · have ho : s.op = .none ∨ ∃ x, s.op = .reporting x := g.samples (by
      obtain ⟨x, hx, -⟩ := hx; exact List.ne_nil_of_mem hx)
    have h : (s.dropWaiting op) = (true, { s with samples := s.samples.filter (·.op ≠ op) }) := by
      have : s.samples.any (·.op = op) = true := by simpa using hx
      simp [dropWaiting, removeSample, found_isSome, this]
    simp only [dropOp, h, ite_true, wake]
    refine ⟨fun max h => ?_, fun p hp hop => pending p hp hop (.inl (by simpa using hx))⟩
    rcases ho with ho | ⟨_, ho⟩ <;> simp [tell, say, ho] at h
  have h1 : ∀ x ∈ s.samples, x.op ≠ op := by simpa using hx
  by_cases ht : op ∈ s.telling
  · obtain ⟨_, ho⟩ := g.telling (List.ne_nil_of_mem ht)
    have h : (s.dropWaiting op) = (true, { s with telling := St.without s.telling op }) := by
      have : s.samples.any (·.op = op) = false := by simpa using h1
      have hs : s.samples.filter (·.op ≠ op) = s.samples :=
        List.filter_eq_self.mpr (by simpa using h1)
      simp only [dropWaiting, removeSample, found_isSome, this, hs]
      simp [ht]
    simp only [dropOp, h, ite_true, wake]
    exact ⟨by simp [tell, say, ho], fun p hp hop => pending p hp hop (.inr ht)⟩
  have running : ∀ max, s.op = .dispatch op max → s.dropped = false →
      (s.waits.any (·.op = op) || s.pending.any (fun p => p.op = op ∧ ¬ p.dropped)) = false := by
    intro max ho hd
    have := owed_op (t := op) (by simp [hd, ho]) all
    refine Bool.eq_false_iff.mpr fun h => ?_
    rcases Nat.add_pos_iff_pos_or_pos.mp ((count_waiting s op).mp h) with h | h
    · exact this.2 (List.count_pos_iff.mp h)
    · exact this.1 (List.count_pos_iff.mp h)
  have rested : ∀ max, s.op = .dispatch op max → s.dropped = false → op ∉ s.roused :=
    fun max ho hd => by simp [g.unroused (by simp [ho, Op.ticket]) hd]
  have marked : ∀ p ∈ (s.pending.map (Pending.drop op)).filter
      (fun p => !p.dropped || isDispatch p.request), p.op = op → p.dropped = true := by
    intro p hp hop
    obtain ⟨q, -, rfl⟩ := List.mem_map.mp (List.mem_filter.mp hp).1
    unfold Pending.drop at hop ⊢
    split
    · rfl
    · rename_i h; rw [ite_eq_right h] at hop; exact absurd hop h
  simp only [dropOp, dropWaiting_eq h1 ht]
  split
  · rename_i hf
    simp only [wake]
    refine ⟨fun max ho => ?_, marked⟩
    cases hd : s.dropped with
    | true => rfl
    | false => rw [running max ho hd] at hf; simp at hf
  split
  · rename_i hr
    simp only [wake]
    refine ⟨fun max ho => ?_, marked⟩
    cases hd : s.dropped with
    | true => rfl
    | false => exact absurd hr (rested max ho hd)
  · repeat' split
    all_goals first
      | (rw [abortCalls_eq]; exact ⟨fun _ _ => rfl, marked⟩)
      | (refine ⟨fun max ho => ?_, marked⟩; simp [endOp, tell, say, abandon] at ho; done)
      | (refine ⟨fun max ho => ?_, marked⟩; simp_all; done)
      | exact ⟨fun _ _ => rfl, marked⟩

theorem Marked.step (k : Marked none s none) (g : Good s) (ch : Chained s) (w : Answers s none)
    (c : i.Counted) : Marked none (s.step i) none := by
  have unique : ∀ {t : State}, Answers t none → ∀ x, (t.owed none).count x ≤ 1 := by
    intro t a x
    have h1 := a.all x
    have h2 := List.nodup_iff_count.mp (admitted_distinct t.log).1 x
    rw [List.count_append] at h1
    omega
  have stays : ∀ {op : Nat} {ticket : Nat}, i ≠ .drop op →
      WasDropped ({ s with log := s.log ++ [.input i], ticket := ticket } : State).log op →
        WasDropped s.log op := fun hi hw => hw.split.resolve_right (by simpa using hi.symm)
  rcases step_eq s i with ⟨⟨op, ht, -⟩, h⟩ | ⟨hs, h⟩ <;> rw [h]
  · have hi : ∀ op, i ≠ .drop op := by rintro d rfl; simp [Input.ticket] at ht
    exact Marked.act (i := i) (h := none) (h' := none)
      (s := { s with log := s.log ++ [.input i] })
      ⟨fun d max ho hw => k.op d max ho (stays (ticket := s.ticket) (hi _) hw),
        fun p hp hw => k.pending p hp (stays (ticket := s.ticket) (hi _) hw), by simp⟩
      (.refused .usedTicket)
  suffices h : Marked none ((s.arrive i).take i) none from
    (g.take c hs).settle_held h fun _ p a => p.act a
  by_cases hd : ∃ op, i = .drop op
  · obtain ⟨op, rfl⟩ := hd
    have ka : Marked (some op) (s.arrive (.drop op)) none := by
      refine ⟨fun d max ho hw => ?_, fun p hp hw => ?_, by simp⟩
      · by_cases h : op = d
        · exact .inr (by rw [h])
        · exact .inl ((k.op d max ho (stays (by simpa using h) hw)).resolve_right (by simp))
      · by_cases h : op = p.op
        · exact .inr (by rw [h])
        · exact .inl ((k.pending p hp (stays (by simpa using h) hw)).resolve_right (by simp))
    have kt : Marked (some op) ((s.arrive (.drop op)).take (.drop op)) none :=
      g.take_ind (P := Marked (some op)) c hs (fun _ => ka) (fun h => by simp at h)
        fun _ _ p a => p.act a
    obtain ⟨h1, h2⟩ := dropOp_marks (s := s.arrive (.drop op)) (op := op) (g.sound.arrive _ _)
      (unique w op)
    refine ⟨fun d max ho hw => .inl ?_, fun p hp hw => .inl ?_, by simp⟩
    · refine (kt.op d max ho hw).elim id fun h => ?_
      cases h; exact h1 max ho
    · refine (kt.pending p hp hw).elim id fun h => ?_
      cases h; exact h2 p hp rfl
  · have hi : ∀ op, i ≠ .drop op := fun op h => hd ⟨op, h⟩
    have ka : Marked none (s.arrive i) i.held := by
      refine ⟨fun d max ho hw => k.op d max ho (stays (hi _) hw),
        fun p hp hw => k.pending p hp (stays (hi _) hw), fun x hx hr hw => ?_⟩
      obtain ⟨past, rest, h1, h2⟩ := stays (hi _) hw
      obtain ⟨request, h3⟩ := asked_mem h2
      have := ch.dated x.op request (by rw [h1]; simp [h3])
      have := (g.brought hs x hx hr).1
      omega
    exact g.take_ind (P := Marked none) c hs (fun _ => ka)
      (fun hi _ a _ => by subst hi; exact ka.act a) fun _ _ p a => p.act a

/-! ### What the log tells of what runs -/

theorem Hears.aborted (k : Hears s) (w : Told s) (hh : s.Halting) {op : Nat}
    (hr : ChainRuns s.log op) : op ∈ aborted s.log := by
  obtain ⟨h1, h2⟩ := w.chains hh
  refine mem_aborted.mpr ?_
  rcases k.runs op hr with ⟨cut, h⟩ | ⟨cut, h⟩ | ⟨x, hx, rfl, he⟩
  · cases cut with
    | true => exact k.heard.op op (.inl h)
    | false => exact absurd h (h1 op).1
  · cases cut with
    | true => exact k.heard.op op (.inr h)
    | false => exact absurd h (h1 op).2
  · exact k.heard.samples x hx he (h2 x hx he)

theorem Hears.abortedCalls (k : Hears s) (w : Told s) {d id : Nat}
    (hr : (d, id) ∈ s.live) (hh : s.Halting ∨ s.dropped = true) :
    (d, id) ∈ abortedCalls s.log := by
  refine mem_abortedCalls.mpr ?_
  unfold live at hr
  split at hr
  · rename_i op max ho
    simp only [List.mem_map, List.mem_filter, Prod.mk.injEq] at hr
    obtain ⟨c, ⟨hc, he⟩, rfl, rfl⟩ := hr
    have he : c.ended = false := by simpa using he
    exact k.heard.calls _ _ ho c hc he (w.calls hh c hc he)
  · simp at hr

theorem live_op {d id : Nat} (hr : (d, id) ∈ s.live) : ∃ max, s.op = .dispatch d max := by
  unfold live at hr
  split at hr
  · rename_i op max ho
    simp only [List.mem_map, Prod.mk.injEq] at hr
    obtain ⟨_, -, rfl, -⟩ := hr
    exact ⟨max, ho⟩
  · simp at hr

/-- A dispatch goes on after the policy only if it was dropped. -/
theorem Sound.outlives (g : Sound s) {d max : Nat} (ho : s.op = .dispatch d max)
    (hp : s.phase ≠ .running) : s.dropped = true := by
  have := g.phase
  have idle : s.Idle → s.dropped = true := fun h => by simp [h.op] at ho
  cases h : s.phase <;> rw [h] at this <;> simp only [InPhase] at this
  case running => exact absurd h hp
  case finishing =>
    obtain ⟨-, -, -, -, -, -, -, -, h⟩ := this
    simpa [ho] using h
  all_goals exact idle this.1

end State
end Machine
