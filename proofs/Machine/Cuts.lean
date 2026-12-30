import Machine.Accepted
import Machine.Deliveries

/-!
# What an interrupt cut, and who is told of it
-/

namespace Machine

open History

theorem taken_quiet {log es : List Event}
    (h : ∀ e ∈ es, ∃ op cause, e = .effect (.abort op cause)) :
    taken (log ++ es) = taken log ∧ replies (log ++ es) = replies log := by
  have h1 : taken es = 0 := by
    rw [taken, List.countP_eq_zero]
    intro e he
    obtain ⟨op, cause, rfl⟩ := h e he
    simp
  have h2 : replies es = [] := by
    simp only [replies, List.filterMap_eq_nil_iff]
    intro e he
    obtain ⟨op, cause, rfl⟩ := h e he
    rfl
  rw [taken_append, h1, replies_append, h2, List.append_nil]
  exact ⟨rfl, rfl⟩

/-- To tell chains to stop answers no interrupt and accepts none. -/
theorem accepted_aborts {log es : List Event} {t : Nat}
    (h : ∀ e ∈ es, ∃ op cause, e = .effect (.abort op cause)) :
    Accepted (log ++ es) t ↔ Accepted log t := by
  have he : ∀ e ∈ es, e.isEffect := fun e hm => by
    obtain ⟨op, cause, rfl⟩ := h e hm; rfl
  obtain ⟨h1, h2⟩ := taken_quiet (log := log) h
  have h3 := State.admitted_effects (log := log) he
  have h4 := brought_effects (log := log) he t
  constructor <;> rintro ⟨h5, h6, h7⟩
  · exact ⟨h3 ▸ h5, h2 ▸ h6, by simpa only [h4, h1] using h7⟩
  · exact ⟨h3.symm ▸ h5, h2.symm ▸ h6, by simpa only [h4, h1] using h7⟩

theorem Cut.append {log : List Event} {a t : Nat} (k : Cut log a t) (es : List Event) :
    Cut (log ++ es) a t := by
  obtain ⟨past, cause, rest, rfl, h⟩ := k
  exact ⟨past, cause, rest ++ es, by simp, h⟩

/-- What tells no chain to stop cuts nothing. -/
theorem cut_other {log es : List Event} (h : ∀ op cause, .effect (.abort op cause) ∉ es)
    {a t : Nat} : Cut (log ++ es) a t ↔ Cut log a t := by
  refine ⟨?_, fun k => k.append es⟩
  rintro ⟨past, cause, rest, hl, ha⟩
  rcases State.split_append hl with ⟨more, h1, -⟩ | ⟨mid, -, h2⟩
  · exact ⟨past, cause, more, h1, ha⟩
  · exact absurd (h2 ▸ List.mem_append_right _ (List.mem_cons_self ..)) (h t cause)

/-- Chains are cut by the interrupt that is accepted when they are told to stop. -/
theorem cut_aborts {log : List Event} {cause : Cause} {ops : List Nat} {a t : Nat} :
    Cut (log ++ ops.map fun op => .effect (.abort op cause)) a t ↔
      Cut log a t ∨ t ∈ ops ∧ Accepted log a := by
  constructor
  · rintro ⟨past, cause', rest, hl, ha⟩
    rcases State.split_append hl with ⟨more, h1, -⟩ | ⟨mid, rfl, h2⟩
    · exact .inl ⟨past, cause', more, h1, ha⟩
    · refine .inr ⟨?_, (accepted_aborts fun e he => ?_).mp ha⟩
      · have : .effect (.abort t cause') ∈ ops.map fun op => Event.effect (.abort op cause) :=
          h2 ▸ by simp
        obtain ⟨op, h3, h4⟩ := List.mem_map.mp this
        cases h4
        exact h3
      · have : e ∈ ops.map fun op => Event.effect (.abort op cause) := h2 ▸ by simp [he]
        obtain ⟨op, -, rfl⟩ := List.mem_map.mp this
        exact ⟨op, cause, rfl⟩
  · rintro (h | ⟨h, ha⟩)
    · exact h.append _
    · obtain ⟨x, y, rfl⟩ := List.append_of_mem h
      refine ⟨log ++ x.map fun op => .effect (.abort op cause), cause,
        y.map fun op => .effect (.abort op cause), by simp, (accepted_aborts ?_).mpr ha⟩
      intro e he
      obtain ⟨op, -, rfl⟩ := List.mem_map.mp he
      exact ⟨op, cause, rfl⟩

theorem Cut.aborted {log : List Event} {a t : Nat} (k : Cut log a t) : t ∈ aborted log := by
  obtain ⟨past, cause, rest, rfl, -⟩ := k
  simp [Machine.aborted]

namespace State

variable {i : Input} {n n' m : Nat} {s s' u : State} {h h' : Option Held}

/-- What ran, and what did not: the chains that run did, and so did what was told to stop. What
waits to begin did not, and neither did what waits for input or came just now. -/
structure Ran (i : Input) (s : State) (h : Option Held) : Prop where
  chains : ∀ t, s.Chains t → .effect (.run t) ∈ s.log
  aborted : ∀ t ∈ aborted s.log, .effect (.run t) ∈ s.log
  dated : ∀ t, .effect (.run t) ∈ s.log → t ≤ s.ticket
  pending : ∀ p ∈ s.pending, .effect (.run p.op) ∉ s.log
  held : ∀ x, h = some x → x.request.isSome → .effect (.run x.op) ∉ s.log ∧ x.op ≤ s.ticket ∧
    ∀ p ∈ s.pending, p.op ≠ x.op
  waits : ∀ w ∈ s.waits, .effect (.run w.op) ∉ s.log
  brings : ∀ t, i.ticket = some t → .effect (.run t) ∉ s.log
  /-- Neither did a dispatch, but one that takes over the calls of a dropped operation. -/
  dispatch : ∀ t max, s.op = .dispatch t max → s.dropped = false → .effect (.run t) ∉ s.log
  starts : s.phase = .new ∨ s.phase = .starting → ∀ t, .effect (.run t) ∉ s.log

theorem _root_.Machine.Input.goesOn_ticket (hi : i.goesOn = true) : i.ticket = none := by
  cases i <;> simp [Input.goesOn, Input.ticket] at hi ⊢

/-- What is told to stop runs. -/
theorem _root_.Machine.Act.aborts (a : Act i n m s h s' h') {t : Nat} {cause : Cause}
    (ht : .effect (.abort t cause) ∈ s'.log) : .effect (.abort t cause) ∈ s.log ∨ s.Chains t := by
  unfold Chains
  acts a
  case abortOp =>
    rcases List.mem_append.mp ht with ht | ht
    · exact .inl ht
    · split at ht <;> simp at ht <;> simp [*]
  all_goals try grind

theorem Ran.act (k : Ran i s h) (w' : Answers s h) (p : Apart s) (a : Act i n m s h s' h') :
    Ran i s' h' := by
  obtain ⟨es, hl, he, hc⟩ := a.chains
  have up : ∀ {t}, .effect (.run t) ∈ s.log → .effect (.run t) ∈ s'.log := fun h =>
    hl ▸ List.mem_append_left _ h
  have key : ∀ t, .effect (.run t) ∈ s'.log → .effect (.run t) ∈ s.log ∨
      ∃ x, h = some x ∧ x.request.isSome ∧ x.op = t ∧ h' = none ∧ s'.pending = s.pending :=
    fun t => a.runs
  obtain ⟨d1, d2, d3⟩ := a.dates (B := fun t => .effect (.run t) ∈ s.log)
    (B' := fun t => .effect (.run t) ∈ s'.log) key p.pendingDistinct k.dated k.pending k.held
      fun q hq => (p.pending q hq).1
  have k1 := k.held
  have k2 := k.dispatch
  have k3 := k.starts
  refine ⟨fun t ht => ?_, fun t ht => ?_, d1, d2, d3, ?_, ?_, ?_, ?_⟩
  · rcases hc t ht with h | h
    · exact up (k.chains t h)
    · exact hl ▸ List.mem_append_right _ h
  · obtain ⟨cause, ht⟩ := mem_aborted.mp ht
    rcases a.aborts ht with h | h
    · exact up (k.aborted t (mem_aborted.mpr ⟨cause, h⟩))
    · exact up (k.chains t h)
  · have fresh : ∀ x, h = some x → i.ticket = some x.op → .effect (.run x.op) ∉ s'.log := by
      intro x hx ht hr
      obtain ⟨es', h1, h2⟩ := a.starting
      rw [h1] at hr
      rcases List.mem_append.mp hr with hr | hr
      · exact k.brings _ ht hr
      · rw [Input.goesOn_ticket (h2 _ hr).1] at ht
        simp at ht
    have old : ∀ w ∈ s.waits, .effect (.run w.op) ∉ s'.log := by
      intro w hw hr
      rcases key _ hr with h1 | ⟨x, hx, -, h1, -⟩
      · exact k.waits w hw h1
      · have h2 := w'.all x.op
        have h3 := List.nodup_iff_count.mp (admitted_distinct s.log).1 x.op
        have h4 : 0 < (s.waits.map Wait.op).count x.op :=
          List.count_pos_iff.mpr (h1 ▸ List.mem_map_of_mem hw)
        simp only [owed, hx, Option.toList_some, List.map_cons, List.map_nil, List.count_append,
          List.count_singleton_self] at h2
        omega
    generalize s'.log = log at fresh old
    clear d1 d2 d3 key up hc he hl
    acts a
    case wait x how hi _ _ _ _ =>
      have := fresh x rfl (by rw [hi]; rfl)
      grind
    all_goals try grind
  · intro t ht hr
    obtain ⟨es', h1, h2⟩ := a.starting
    rw [h1] at hr
    rcases List.mem_append.mp hr with hr | hr
    · exact k.brings _ ht hr
    · rw [Input.goesOn_ticket (h2 _ hr).1] at ht
      simp at ht

  · clear d1 d2 d3 key up hc he hl k3 k w'
    acts a <;> try grind
  · clear d1 d2 d3 key up hc he hl k2 k1 k w'
    acts a <;> try grind

/-- Nothing ends the work for good. -/
def Goes (s : State) : Prop := s.stop = none ∧ s.failed = false

/-- The log and the state name the same interrupt for what one cut. -/
structure Linked (i : Input) (s : State) (h : Option Held) : Prop where
  samples : s.Goes → ∀ x ∈ s.samples, x.ended = false → ∀ a, Cut s.log a x.op ↔ x.by_ = some a
  op : s.Goes → ∀ t cut, s.op = .context t cut ∨ s.op = .call t cut → ∀ a, Cut s.log a t →
    s.interrupt.map (·.op) = some a
  uncut : s.Goes → s.interrupt.isSome → ∀ t, s.op ≠ .context t false ∧ s.op ≠ .call t false
  held : s.Goes → ∀ x, h = some x → (∀ a, x.by_ = some a → Cut s.log a x.op) ∧
    (i.drops = false → ∀ a, Cut s.log a x.op →
      x.by_ = some a ∨ x.by_ = none ∧ s.interrupt.map (·.op) = some a)
  telling : ∀ t ∈ s.telling, ∀ a, Cut s.log a t → s.op = .reporting a

/-- `s'` is `s` after an action that tells chains to stop. -/
def Cuts (i : Input) (s s' : State) : Prop :=
  (∃ cause, s.Halts cause ∧ (s' = s.abortOp cause ∨ s' = s.abortSamples cause)) ∨
    ∃ m before after, (∃ op, i = .receive op .take) ∧ s.marks = before ++ m :: after ∧
      m.delivery = s.taken ∧ s.interrupt = none ∧ s.phase = .running ∧
        s' = ((({ s with marks := before ++ after, interrupt := some m.interrupt } :
          State).abortOp .cancelled).abortSamples .cancelled)

/-- No other action changes what was cut. -/
theorem _root_.Machine.Act.cuts (a : Act i n m s h s' h') (hi : i.isInterrupt = false) :
    (∀ b t, Cut s'.log b t ↔ Cut s.log b t) ∨ h' = none ∧ Cuts i s s' := by
  cases a
  case abortOp hc => exact .inr ⟨rfl, .inl ⟨_, hc, .inl rfl⟩⟩
  case abortSamples hc => exact .inr ⟨rfl, .inl ⟨_, hc, .inr rfl⟩⟩
  case markHit => exact .inr ⟨rfl, .inr ⟨_, _, _, ‹_›, ‹_›, ‹_›, ‹_›, ‹_›, rfl⟩⟩
  case interrupt =>
    rcases ‹_ ∨ _› with ⟨h, -⟩ | ⟨_, h, -⟩ <;> simp [h, Input.isInterrupt] at hi
  all_goals
    left
    try cases ‹Lost _ _ _ _›
  all_goals
    try forms
    intro b t
    (try simp only [List.append_assoc]) <;> first
      | exact Iff.rfl
      | (refine cut_other ?_; simp; done)
      | (refine cut_other ?_; intro op cause hm; grind)

theorem Sound.starting (k : Sound s) {u : Then} (h : u ∈ s.thens) (hu : u.isStart = true) :
    s.phase = .starting := by
  have hp := k.phase
  cases h1 : s.phase <;> rw [h1] at hp <;> simp only [InPhase] at hp
  case new => simp [hp.2.1] at h
  case running => have := hp.2 u h; simp_all
  case finishing => have := hp.2.1 u h; simp_all
  case over => simp [hp.2.2.1] at h
  case closing =>
    rcases hp.2.2 with h2 | ⟨-, h2⟩
    · rw [h2.starts u h] at hu; simp at hu
    · have := h2 u h; cases u <;> simp_all [Then.isRecord, Then.isStart]

theorem Goes.back (a : Act i n m s h s' h') (hg : s'.Goes) : s.Goes := by
  unfold Goes at *
  acts a <;> first | exact hg | simp_all

theorem Linked.act_other (k : Linked i s h) (r : Ran i s h) (g : Sound s)
    (a : Act i n m s h s' h') (hi : i.isInterrupt = false) (hn : h' = none → ¬ Cuts i s s') :
    Linked i s' h' := by
  have hc := (a.cuts hi).resolve_right fun h => hn h.1 h.2
  have ran : ∀ {b t}, Cut s.log b t → .effect (.run t) ∈ s.log := fun h => r.aborted _ h.aborted
  have r1 : ∀ p ∈ s.pending, ∀ b, ¬ Cut s.log b p.op := fun p hp b h => r.pending p hp (ran h)
  have r2 : ∀ x, h = some x → x.request.isSome → ∀ b, ¬ Cut s.log b x.op := fun x hx hr b h =>
    (r.held x hx hr).1 (ran h)
  have r3 : ∀ w ∈ s.waits, ∀ b, ¬ Cut s.log b w.op := fun p hp b h => r.waits p hp (ran h)
  have r4 : ∀ t, i.ticket = some t → ∀ b, ¬ Cut s.log b t := fun p hp b h => r.brings p hp (ran h)
  have r5 : ∀ t max, s.op = .dispatch t max → s.dropped = false → ∀ b, ¬ Cut s.log b t :=
    fun t m h1 h2 b h => r.dispatch t m h1 h2 (ran h)
  have r6 : ∀ w, s.writing = some w → w.next.isStart = true → ∀ b t, ¬ Cut s.log b t :=
    fun w h1 h2 b t h => r.starts (.inr (g.starting (u := w.next) (by simp [thens, h1]) h2)) t
      (ran h)
  have back := Goes.back a
  have not : h' = none → ¬ Cuts i s s' := hn
  obtain ⟨k1, k2, k3, k4, k5⟩ := k
  constructor <;> (try simp only [hc]) <;> generalize Cut s.log = C at * <;> clear hc ran r
  · intro hg
    replace k1 := k1 (back hg)
    clear k2 k3 k4 k5 r1 r3 r4 r5 r6 back
    unfold Goes at hg
    cases a
    case abortSamples hc => exact absurd (.inl ⟨_, hc, .inr rfl⟩) (not rfl)
    case markHit => exact absurd (.inr ⟨_, _, _, ‹_›, ‹_›, ‹_›, ‹_›, ‹_›, rfl⟩) (not rfl)
    case interrupt =>
      rcases ‹_ ∨ _› with ⟨h, -⟩ | ⟨_, h, -⟩ <;> simp [h, Input.isInterrupt] at hi
    all_goals
      clear not hn
      try cases ‹Lost _ _ _ _›
    all_goals
      try forms
      first | exact k1 | try grind
  · intro hg
    replace k2 := k2 (back hg)
    clear k1 k3 k4 k5 r1 r3 r4 r5 r6 back
    unfold Goes at hg
    have g1 := g.idle_writing
    have g4 := @Sound.idle_of _ g
    have g2 := g.phase
    have g3 := g.dropped
    cases a
    case abortOp hc => exact absurd (.inl ⟨_, hc, .inl rfl⟩) (not rfl)
    case markHit => exact absurd (.inr ⟨_, _, _, ‹_›, ‹_›, ‹_›, ‹_›, ‹_›, rfl⟩) (not rfl)
    case interrupt =>
      rcases ‹_ ∨ _› with ⟨h, -⟩ | ⟨_, h, -⟩ <;> simp [h, Input.isInterrupt] at hi
    all_goals
      clear not hn
      try cases ‹Lost _ _ _ _›
    all_goals
      try forms
      first | exact k2 | try grind [isEngaged, canBeInterrupted, InPhase, Idle, Then.isStart]
  · intro hg
    replace k3 := k3 (back hg)
    clear k1 k2 k4 k5 r1 r3 r4 r5 r6 back hn not
    unfold Goes at hg
    acts a <;> first | exact k3 | try grind
  · intro hg
    replace k4 := k4 (back hg)
    replace k2 := k2 (back hg)
    replace k1 := k1 (back hg)
    clear k3 k5 back
    unfold Goes at hg
    cases a
    case interrupt => rintro _ ⟨⟩
    case markHit => rintro _ ⟨⟩
    all_goals
      clear not hn
      try cases ‹Lost _ _ _ _›
    all_goals
      try forms
      try grind [Input.ticket, Input.drops, Pending.held, Then.isStart]
  · clear k1 k2 k3 r1 r3 r4 r5 r6 back hn not
    unfold Goes at k4
    have g1 := g.telling
    have g2 := g.done
    have g3 : i.reports = true → i.drops = false := Input.reports_drops
    acts a <;> try grind [St.without]

/-- The chains that run and were not told to stop. -/
def uncut (s : State) : List Nat :=
  (match s.op with
    | .context op false | .call op false => [op]
    | _ => []) ++ (s.samples.filter fun x => !x.cut && !x.ended).map (·.op)

theorem mem_uncut {t : Nat} : t ∈ s.uncut ↔ (s.op = .context t false ∨ s.op = .call t false) ∨
    ∃ x ∈ s.samples, x.cut = false ∧ x.ended = false ∧ x.op = t := by
  unfold uncut
  rw [List.mem_append]
  refine or_congr ?_ (by simp [and_assoc])
  split <;> simp_all [eq_comm]

/-- What runs while something may still be interrupted, and was not told to stop, runs with no
interrupt pending and none being reported. -/
theorem Linked.idle (k : Linked i s h) (g : Sound s) (p : Apart s) (hg : s.Goes) {t : Nat}
    (ht : t ∈ s.uncut) : s.interrupt = none ∧ ∀ a, s.op ≠ .reporting a := by
  rcases mem_uncut.mp ht with ht | ⟨x, hx, h1, h2, -⟩
  · refine ⟨?_, fun a h => by rw [h] at ht; simp at ht⟩
    have := k.uncut hg
    cases hi : s.interrupt with
    | none => rfl
    | some y =>
      have := this (by simp [hi]) t
      rcases ht with ht | ht
      · exact absurd ht this.1
      · exact absurd ht this.2
  · have hb : x.by_ = none := by
      cases hb : x.by_ with
      | none => rfl
      | some a => have := p.cut x hx (by simp [hb]); simp [h1] at this
    have hc : s.canBeInterrupted = true := by
      have := g.sampling (List.ne_nil_of_mem hx)
      simp [canBeInterrupted, this, hg.1, hg.2]
    obtain ⟨-, h3, h4⟩ := g.uncut hc x hx h2 hb
    exact ⟨h3, fun a h => by simp [h4] at h⟩

theorem abortOp_none (cause : Cause) (h : s.uncut = []) : s.abortOp cause = s := by
  unfold uncut at h
  have h := (List.append_eq_nil_iff.mp h).1
  have same : ∀ o l, o = s.op → l = s.log → ({ s with op := o, log := l } : State) = s := by
    rintro _ _ rfl rfl; rfl
  unfold abortOp
  refine same _ _ ?_ ?_
  · cases ho : s.op with
    | context op cut => cases cut <;> simp_all
    | call op cut => cases cut <;> simp_all
    | _ => rfl
  · split <;> simp_all

theorem abortSamples_none (cause : Cause) (h : s.uncut = []) : s.abortSamples cause = s := by
  unfold uncut at h
  have h := List.map_eq_nil_iff.mp (List.append_eq_nil_iff.mp h).2
  unfold abortSamples
  rw [h]
  simp only [sayAll, List.map_nil, List.append_nil]
  have : s.samples.map (fun x => if !x.cut && !x.ended then
      { x with cut := true, by_ := s.interrupt.map (·.op) } else x) = s.samples := by
    refine (List.map_congr_left fun x hx => ?_).trans (List.map_id _)
    have := List.filter_eq_nil_iff.mp h x hx
    rw [ite_eq_right this]; rfl
  rw [this]

theorem uncut_owed {t : Nat} (g : Sound s) (w : Answers s h) (ht : t ∈ s.uncut) :
    t ∉ s.telling := by
  intro hm
  have h1 := w.all t
  have h2 := List.nodup_iff_count.mp (admitted_distinct s.log).1 t
  have h3 := List.count_pos_iff.mpr hm
  have h4 := g.telling (List.ne_nil_of_mem hm)
  rcases mem_uncut.mp ht with ht | ⟨x, hx, -, -, rfl⟩
  · obtain ⟨x, h4⟩ := h4
    simp [h4] at ht
  · have h5 : 0 < (s.samples.map Sample.op).count x.op :=
      List.count_pos_iff.mpr (List.mem_map_of_mem hx)
    simp only [owed, List.count_append] at h1
    omega

/-- What is cut by telling the chains that run to stop. -/
theorem cut_abort (cause : Cause) {a t : Nat} :
    Cut ((s.abortOp cause).abortSamples cause).log a t ↔
      Cut s.log a t ∨ t ∈ s.uncut ∧ Accepted s.log a := by
  have h1 : (s.abortOp cause).log = s.log ++ (match s.op with
      | .context op false | .call op false => [op]
      | _ => []).map fun op => .effect (.abort op cause) := by
    unfold abortOp
    simp only
    congr 1
    cases s.op with
    | context op cut => cases cut <;> rfl
    | call op cut => cases cut <;> rfl
    | _ => rfl
  have h2 : ((s.abortOp cause).abortSamples cause).log = (s.abortOp cause).log ++
      ((s.samples.filter fun x => !x.cut && !x.ended).map (·.op)).map fun op =>
        .effect (.abort op cause) := by
    simp [abortSamples, sayAll, abortOp]
  rw [h2, h1, List.append_assoc, ← List.map_append]
  exact cut_aborts

theorem abortOp_cut (cause : Cause) {a t : Nat} (h : Cut (s.abortOp cause).log a t) :
    Cut s.log a t ∨ t ∈ s.uncut := by
  have := (cut_abort (s := s) cause (a := a) (t := t)).mp (by
    simp only [abortSamples, sayAll]; exact h.append _)
  exact this.imp_right (·.1)

theorem abortSamples_cut (cause : Cause) {a t : Nat} (h : Cut (s.abortSamples cause).log a t) :
    Cut s.log a t ∨ t ∈ s.uncut := by
  have h1 : (s.abortSamples cause).log = s.log ++
      ((s.samples.filter fun x => !x.cut && !x.ended).map (·.op)).map fun op =>
        .effect (.abort op cause) := by
    simp [abortSamples, sayAll]
  rw [h1] at h
  exact (cut_aborts.mp h).imp_right fun h => List.mem_append_right _ h.1

/-- The interrupt `x`, which nothing stands before, cuts what runs. -/
theorem Linked.hit {j : Input} (k : Linked i s h) (g : Sound s) (p : Apart s) (w : Answers s h')
    (ms : List Mark) {x : Interrupt} (hc : s.canBeInterrupted = true) (h0 : s.interrupt = none)
    (acc : Accepted s.log x.op)
    (sole : ∀ a, Accepted s.log a → a = x.op ∨ .reported a ∈ s.thens) :
    Linked j ((({ s with marks := ms, interrupt := some x } : State).abortOp
      .cancelled).abortSamples .cancelled) none := by
  have hg : s.Goes := by
    unfold canBeInterrupted at hc; constructor <;> simp_all
  have hcut : ∀ {a t}, Cut ((({ s with marks := ms, interrupt := some x } : State).abortOp
      .cancelled).abortSamples .cancelled).log a t ↔ Cut s.log a t ∨ t ∈ s.uncut ∧
        Accepted s.log a := fun {a t} =>
    cut_abort (s := { s with marks := ms, interrupt := some x }) .cancelled
  have hx : ∀ {a t}, t ∈ s.uncut → Accepted s.log a → a = x.op := fun ht ha =>
    (sole _ ha).resolve_right fun h => (k.idle g p hg ht).2 _ (g.reported _ h)
  constructor
  · intro _ y hy he a
    rw [hcut]
    simp only [abortSamples, abortOp, sayAll] at hy
    obtain ⟨z, hz, rfl⟩ := List.mem_map.mp hy
    by_cases hu : z.cut = false ∧ z.ended = false
    · simp only [hu, Bool.not_false, Bool.and_self, ite_true, Option.map_some,
        Option.some.injEq] at he ⊢
      have hm : z.op ∈ s.uncut := mem_uncut.mpr (.inr ⟨z, hz, hu.1, hu.2, rfl⟩)
      constructor
      · rintro (h | ⟨-, h⟩)
        · have := (k.samples hg z hz hu.2 a).mp h
          have := p.cut z hz (by simp [this])
          simp [hu.1] at this
        · exact (hx hm h).symm
      · rintro rfl
        exact .inr ⟨hm, acc⟩
    · have hu' : ¬ (!z.cut && !z.ended) = true := by simpa using hu
      rw [ite_eq_right hu'] at he ⊢
      rw [← k.samples hg z hz he a]
      refine ⟨fun h => h.resolve_right ?_, .inl⟩
      rintro ⟨hm, -⟩
      rcases mem_uncut.mp hm with ho | ⟨y, hy, h1, h2, h3⟩
      · rcases g.samples (List.ne_nil_of_mem hz) with h | ⟨_, h⟩ <;> simp [h] at ho
      · have := p.samplesDistinct
        obtain rfl := List.inj_on_of_nodup_map this hy hz h3
        exact hu ⟨h1, h2⟩
  · intro _ t cut ho a ha
    rcases hcut.mp ha with h | ⟨h, ha⟩
    · have ho' : ∃ c, s.op = .context t c ∨ s.op = .call t c := by
        simp only [abortSamples, abortOp, sayAll] at ho
        cases h : s.op <;> simp_all
      obtain ⟨c, ho'⟩ := ho'
      have := k.op hg t c ho' a h
      simp [h0] at this
    · simp [abortSamples, abortOp, sayAll, hx h ha]
  · intro _ _ t
    simp only [abortSamples, abortOp, sayAll]
    cases s.op <;> simp
  · rintro _ _ ⟨⟩
  · intro t ht a ha
    have ht : t ∈ s.telling := by simpa [abortSamples, abortOp, sayAll] using ht
    have ho := k.telling t ht a ((hcut.mp ha).resolve_right fun h => uncut_owed g w h.1 ht)
    simp [abortSamples, abortOp, sayAll, ho]

/-- To tell what runs to stop once more changes nothing, but after a stop or a failed write. -/
theorem Linked.abort (k : Linked i s h) (g : Sound s) (p : Apart s) (w : Answers s h)
    {cause : Cause} (hc : s.Halts cause)
    (hs : u = s.abortOp cause ∨ u = s.abortSamples cause) : Linked i u none := by
  by_cases hg : s.Goes
  · have hi : s.interrupt ≠ none := by
      rcases hc with h | ⟨-, h | h⟩
      · simp [hg.1] at h
      · simp [hg.2] at h
      · exact fun h' => by simp [h'] at h
    have h0 : s.uncut = [] := List.eq_nil_iff_forall_not_mem.mpr fun t ht =>
      hi (k.idle g p hg ht).1
    have hu : u = s := by
      rcases hs with rfl | rfl
      · exact abortOp_none cause h0
      · exact abortSamples_none cause h0
    subst hu
    exact ⟨k.samples, k.op, k.uncut, fun _ _ hx => by simp at hx, k.telling⟩
  · have hu : ¬ u.Goes := by
      rcases hs with rfl | rfl <;> exact hg
    refine ⟨fun h => absurd h hu, fun h => absurd h hu, fun h => absurd h hu,
      fun h => absurd h hu, ?_⟩
    intro t ht a ha
    rcases hs with rfl | rfl
    · have ho := k.telling t ht a
        ((abortOp_cut cause ha).resolve_right fun h => uncut_owed g w h ht)
      simp [abortOp, ho]
    · exact k.telling t ht a
        ((abortSamples_cut cause ha).resolve_right fun h => uncut_owed g w h ht)

theorem Linked.act (k : Linked i s h) (r : Ran i s h) (g : Sound s) (p : Apart s)
    (w : Answers s h) (z : Posted i s h) (n : s.taken = Machine.taken s.log)
    (a : Act i n' m s h s' h') (hi : i.isInterrupt = false) : Linked i s' h' := by
  by_cases hn : h' = none ∧ Cuts i s s'
  · obtain ⟨rfl, ⟨cause, hc, hs⟩ | ⟨x, before, after, -, hm, hd, h0, hp, rfl⟩⟩ := hn
    · exact k.abort g p w hc hs
    by_cases hg : s.Goes
    · have hx : x ∈ s.marks := by simp [hm]
      refine k.hit g p w (before ++ after) (by simp [canBeInterrupted, hg.1, hg.2, hp]) h0 ?_ ?_
      · obtain ⟨h1, h2⟩ := w.owes (t := x.interrupt.op) (by
          simp only [owed, List.mem_append]
          exact .inl (.inr (List.mem_map_of_mem (f := fun m : Mark => m.interrupt.op) hx)))
        exact ⟨h1, h2, .inr ⟨_, _, z.marks x hx, by omega⟩⟩
      · intro a ha
        rcases z.holds w n ha with h | h | ⟨y, hy, rfl, h⟩
        · simp [h0] at h
        · exact .inr h
        · have : y.delivery = x.delivery := by
            rcases z.ahead y hy with h' | ⟨_, -, -, h'⟩ <;> omega
          rw [List.inj_on_of_nodup_map z.distinct hy hx this]
          exact .inl rfl
    · refine ⟨fun h => absurd h hg, fun h => absurd h hg, fun h => absurd h hg,
        fun h => absurd h hg, ?_⟩
      intro t ht a ha
      have ht : t ∈ s.telling := by simpa [abortSamples, abortOp, sayAll] using ht
      have ho := k.telling t ht a (((cut_abort (s := { s with
        marks := before ++ after, interrupt := some x.interrupt }) .cancelled).mp
          ha).resolve_right fun h => uncut_owed g w h.1 ht)
      simp [abortSamples, abortOp, sayAll, ho]
  · exact k.act_other r g a hi fun h1 h2 => hn ⟨h1, h2⟩

end State
end Machine
