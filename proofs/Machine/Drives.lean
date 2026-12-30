import Machine.Activates

/-!
# What a drop, the return of the policy and an interrupt do to the operations
-/

namespace Machine

open History

namespace State

variable {i : Input} {n m op : Nat} {s s' t u : State} {h h' : Option Held}

/-- From `s` to `s'` no operation begins, and what is said is of operations that are active, or have
yet to begin and are answered without. -/
structure Moves (s : State) (h : Option Held) (s' : State) (h' : Option Held) : Prop where
  ticket : s'.ticket = s.ticket
  active : ∀ t, s'.Active h' t → s.Active h t ∨ NoBegin (brought s.log) t
  live : ∀ t, s'.Live h' t → s.Live h t ∨ NoBegin (brought s.log) t
  pending : (s'.pending.map (·.op)).Sublist (s.pending.map (·.op))
  log : ∃ es, s'.log = s.log ++ es ∧ (∀ e ∈ es, e.isEffect) ∧ ∀ e ∈ es, ∀ t,
    (e.Begins t → s.Live h t ∨ NoBegin (brought s.log) t) ∧
      (e.IsOf t → s.Active h t ∨ NoBegin (brought s.log) t ∨ t ∈ s.pending.map (·.op) ∨
        s.ticket ≤ t)

theorem Moves.of (ticket : s'.ticket = s.ticket)
    (active : ∀ t, s'.Active h' t → s.Active h t ∨ NoBegin (brought s.log) t)
    (gives : ∀ t, s'.Gives t → s.Live h t ∨ NoBegin (brought s.log) t)
    (pending : (s'.pending.map (·.op)).Sublist (s.pending.map (·.op)))
    (log : ∃ es, s'.log = s.log ++ es ∧ (∀ e ∈ es, e.isEffect) ∧ ∀ e ∈ es, ∀ t,
      (e.Begins t → s.Live h t ∨ NoBegin (brought s.log) t) ∧
        (e.IsOf t → s.Active h t ∨ NoBegin (brought s.log) t ∨ t ∈ s.pending.map (·.op) ∨
          s.ticket ≤ t)) : Moves s h s' h' := by
  refine ⟨ticket, active, fun t k => ?_, pending, log⟩
  obtain ⟨es, hl, -, he⟩ := log
  rcases k with ⟨e, h1, h2⟩ | ⟨h1, h2⟩ | h1
  · rw [hl] at h1
    rcases List.mem_append.mp h1 with h1 | h1
    · exact .inl (.inl ⟨e, h1, h2⟩)
    · exact (he e h1 t).1 h2
  · refine (active t h1).imp (fun h1 => .inr (.inl ⟨h1, fun h3 => h2 ?_⟩)) id
    rw [hl, replies_append]; exact List.mem_append_left _ h3
  · exact gives t h1

/-- What messages an action adds to the writes that wait are of the ticket in hand. -/
theorem _root_.Machine.Act.gives (a : Act i n m s h s' h') (p : Placed (brought s.log) i s h)
    (t : Nat) (k : s'.Gives t) :
    s.Gives t ∨ (∃ x, h = some x ∧ x.op = t) ∨ NoBegin (brought s.log) t := by
  have k2 : ∀ r, s.resume = some r → NoBegin (brought s.log) r.op :=
    fun r h => (p.resume r h).noBegin
  clear p
  generalize NoBegin (brought s.log) = K at *
  have snoc : ∀ {q : List Write} {v : Write}, (∃ w ∈ q ++ [v], ∃ item ∈ w.items,
      item.entry ≠ .record ∧ item.source = .given t) → (∃ w ∈ q, ∃ item ∈ w.items,
        item.entry ≠ .record ∧ item.source = .given t) ∨
          ∃ item ∈ v.items, item.IsOf t ∧ item.source = .given t := by
    rintro q v ⟨w, hw, item, h1, h2, h3⟩
    rcases List.mem_append.mp hw with hw | hw
    · exact .inl ⟨w, hw, item, h1, h2, h3⟩
    · exact .inr ⟨item, List.mem_singleton.mp hw ▸ h1, ⟨h2, by rw [h3]⟩, h3⟩
  unfold Gives at *
  acts a
  case spawn =>
    refine (snoc k).imp id fun ⟨_, h1, h2, _⟩ => .inl ⟨_, rfl, spawn_isOf h1 h2⟩
  case resumeWrite r _ _ =>
    refine (snoc k).imp id fun ⟨_, h1, h2, _⟩ => .inr (resume_isOf h1 h2 ▸ k2 r ‹_›)
  case writeLast =>
    refine (snoc k).imp id fun ⟨_, h1, h2, _⟩ => .inl ⟨_, rfl, checked_isOf ‹_› h1 h2⟩
  case report =>
    refine (snoc k).imp id fun ⟨_, h1, h2, _⟩ => .inl ⟨_, rfl, report_isOf h1 h2⟩
  case answerOpen =>
    exact .inl ((snoc k).resolve_right fun ⟨_, h1, h2, _⟩ => answers_isOf h1 h2)
  case finish =>
    exact .inl ((snoc k).resolve_right fun ⟨_, h1, h2, _⟩ => finish_isOf h1 h2)
  case finishAgain =>
    exact .inl ((snoc k).resolve_right fun ⟨_, h1, h2, _⟩ => finish_isOf h1 h2)
  case callReturned hc _ =>
    refine .inl ((snoc k).resolve_right fun ⟨_, h1, _, h2⟩ => ?_)
    unfold callSource at hc
    simp only [List.mem_singleton] at h1
    subst h1
    simp only at h2
    grind
  all_goals first
    | exact .inl k
    | (refine .inl ((snoc k).resolve_right fun ⟨_, h1, h2, h3⟩ => ?_)
       simp only [List.mem_singleton] at h1
       subst h1
       first | exact h2.1 rfl | exact h2.2
       done)
    | (obtain ⟨w, h1, h2⟩ := k
       exact .inl ⟨w, by simp [*], h2⟩)

/-- An undropped dispatch starts calls, and no other operation does. -/
theorem _root_.Machine.Act.startsCall (a : Act i n m s h s' h') {t c : Nat}
    (hr : .effect (.startCall t c) ∈ s'.log) : .effect (.startCall t c) ∈ s.log ∨
      s.op.ticket = some t ∧ s.dropped = false := by
  acts a <;> grind [halted, Op.ticket]

/-- What shows that an operation began is said while it is not answered. -/
theorem _root_.Machine.Act.marks (a : Act i n m s h s' h') (w : Within i s h)
    (c' : Answers s' h') {es : List Event} (hl : s'.log = s.log ++ es) {e : Event} (he : e ∈ es)
    {t : Nat} (hb : e.Begins t) (k : s.Active h t ∨ NoBegin (brought s.log) t) :
    s.Live h t ∨ NoBegin (brought s.log) t := by
  have hm : e ∈ s'.log := hl ▸ List.mem_append_right _ he
  refine k.imp (fun k => ?_) id
  unfold Event.Begins at hb
  split at hb
  · subst hb
    rcases a.runs hm with h1 | ⟨x, h1, -, h2, -⟩
    · exact .inl ⟨_, h1, rfl⟩
    · exact .inr (.inl ⟨k, h2 ▸ (w.ledger.answers.held h1).2⟩)
  · subst hb
    rcases a.startsCall hm with h1 | ⟨h1, h2⟩
    · exact .inl ⟨_, h1, rfl⟩
    · refine .inr (.inl ⟨k, (w.ledger.answers.owes ?_).2⟩)
      simp [owed, opOwed, h1, h2]
  · rename_i items
    refine .inr (.inr ?_)
    by_cases hw : s'.writing = s.writing
    · obtain ⟨⟨fs, h1, h2⟩, -⟩ := a.quiet hw
      obtain rfl := List.append_cancel_left (hl.symm.trans h1)
      exact absurd (h2 _ he) (by simp [Event.quiet])
    · rcases a.moves hw w.sound.new_writing with ⟨v, rest, after, h1, h2, -, -, -, -, -, h3, -⟩ |
        ⟨-, -, -, ⟨fs, h1, h2⟩, -⟩
      · obtain rfl := List.append_cancel_left (hl.symm.trans h3)
        cases List.mem_singleton.mp he
        exact ⟨v, by simp [h2], hb⟩
      · obtain rfl := List.append_cancel_left (hl.symm.trans h1)
        exact absurd (h2 _ he) (by simp [Event.quiet])
  · obtain ⟨rfl, -⟩ := hb
    obtain ⟨x, y, rfl⟩ := List.append_of_mem he
    refine .inr (.inl ⟨k, fun h1 => ?_⟩)
    refine c'.fresh (past := s.log ++ x) (by rw [hl, List.append_assoc]) ?_
    rw [replies_append]; exact List.mem_append_left _ h1
  · exact absurd hb id

theorem _root_.Machine.Act.carries (a : Act i n m s h s' h') (w : Within i s h)
    (c' : Answers s' h') (hd : i.drops = false) (hb : ∀ op r, i ≠ .begin op r) :
    Moves s h s' h' ∨ ∃ p, Turn p s h s' h' ∧ (p.request = .sample → i.goesOn = true) := by
  refine (a.activates w.sound w.placed hd hb).imp (fun ⟨h1, h2⟩ => ?_) id
  obtain ⟨es, hl, he⟩ := a.concerns w.sound w.placed hd
  obtain ⟨es', hl', he'⟩ := a.returns
  obtain rfl := List.append_cancel_left (hl.symm.trans hl')
  refine .of a.ticket h1 (fun t k => ?_) (h2.map _) ⟨es, hl, he', fun e hm t =>
    ⟨fun h => a.marks w c' hl hm h (he e hm t h.isOf), fun h => (he e hm t h).imp id .inl⟩⟩
  rcases a.gives w.placed t k with h3 | ⟨x, h3, rfl⟩ | h3
  · exact .inl (.inr (.inr h3))
  · exact .inl (.inr (.inl ⟨.inl ⟨x, h3, rfl⟩, (w.ledger.answers.held h3).2⟩))
  · exact .inr h3

theorem met_moves (a : Met i s u) (hn : ∀ t, i.ticket = some t → NoBegin (brought s.log) t) :
    Moves s none u none := by
  cases a with
  | @told o r ht hr =>
    refine .of rfl (fun t h => .inl h) (fun t h => .inl (.inr (.inr h))) (List.Sublist.refl _)
      ⟨_, rfl, by simp [Event.isEffect], ?_⟩
    simp only [List.mem_singleton]
    rintro _ rfl t
    have : ∀ {x}, o = x → NoBegin (brought s.log) x := fun h => h ▸ hn o ht
    exact ⟨fun h => .inr (this h.1), fun h => .inr (.inl (this h))⟩
  | noted =>
    exact .of rfl (fun t h => .inl h) (fun t h => .inl (.inr (.inr h))) (List.Sublist.refl _)
      ⟨[], by simp, by simp, by simp⟩
  | accepted =>
    simp only [abort, abortSamples, abortOp, abortCalls_eq, sayAll, List.append_assoc]
    refine .of rfl (fun t h => .inl ?_) (fun t h => .inl (.inr (.inr h))) (List.Sublist.refl _)
      ⟨_, rfl, by grind [Event.isEffect], ?_⟩
    · unfold Active at *
      simp only at h
      grind [Op.ticket]
    · intro e he t
      have : e.IsOf t → s.Active none t := fun h => by
        unfold Active
        grind [Event.IsOf, Op.ticket]
      exact ⟨fun h => by grind [Event.Begins], fun h => .inl (this h)⟩

/-- What is told `Dropped` had not begun by that. -/
theorem Moves.quit {es : List Event} (ht : u.ticket = s.ticket) (hl : u.log = s.log ++ es)
    (ha : ∀ t, u.Active none t → s.Active none t)
    (hp : (u.pending.map (·.op)).Sublist (s.pending.map (·.op)))
    (he : ∀ e ∈ es, e.isEffect ∧ (∀ t, ¬ e.Begins t) ∧ ∀ t, e.IsOf t →
      s.Active none t ∨ NoBegin (brought s.log) t ∨ t ∈ s.pending.map (·.op))
    (hq : u.queue = s.queue := by rfl) : Moves s none u none :=
  .of ht (fun t h => .inl (ha t h))
    (fun t h => .inl (.inr (.inr (by unfold Gives at *; rwa [← hq]))))
    hp ⟨es, hl, fun e h => (he e h).1, fun e h t => ⟨fun hb => absurd hb ((he e h).2.1 t),
      fun ho => ((he e h).2.2 t ho).imp id (.imp id .inl)⟩⟩

theorem dropOp_moves (p : Placed (brought s.log) i s none) (op : Nat) :
    Moves s none (s.dropOp op) none := by
  have wake : ∀ {u : State}, Moves s none u none → Moves s none u.wakeIfNoneWaits none := by
    intro u h
    unfold wakeIfNoneWaits
    split
    · exact ⟨h.ticket, h.active, h.live, h.pending, h.log⟩
    · exact h
  have told : ∀ {u : State}, u.queue = s.queue → u.ticket = s.ticket → u.log = s.log →
      (∀ t, u.Active none t → s.Active none t) →
      (u.pending.map (·.op)).Sublist (s.pending.map (·.op)) →
      s.Active none op ∨ NoBegin (brought s.log) op ∨ op ∈ s.pending.map (·.op) →
      Moves s none (u.tell op (.error .dropped)) none := by
    intro u hq h1 h2 h3 h4 h5
    refine .quit (es := [.effect (.reply op (.error .dropped))]) h1 (by simp [tell, say, h2]) h3 h4
      ?_ hq
    simp only [List.mem_singleton]
    rintro _ rfl
    exact ⟨rfl, by simp [Event.Begins], fun t ht => ht ▸ h5⟩
  have sub : ∀ q : Pending → Bool,
      (((s.pending.map (Pending.drop op)).filter q).map (·.op)).Sublist (s.pending.map (·.op)) := by
    intro q
    refine (List.filter_sublist.map _).trans ?_
    rw [List.map_map]
    refine (List.map_congr_left fun p _ => ?_ : _ = _) ▸ List.Sublist.refl _
    simp only [Function.comp, Pending.drop]
    split <;> rfl
  by_cases hx : s.samples.any (·.op = op) = true
  · simp only [dropOp, dropWaiting, removeSample, found_isSome, hx, Option.isSome_none,
      Bool.false_or, ite_true]
    refine wake (told rfl rfl rfl (fun t h => ?_) (List.Sublist.refl _) (.inl ?_))
    · unfold Active at *; grind
    · unfold Active; simp at hx; grind
  by_cases ht : op ∈ s.telling
  · simp only [dropOp, dropWaiting, removeSample, found_isSome, hx, ht, Option.isSome_none,
      Bool.false_or, ite_true, Bool.false_eq_true, ite_false]
    refine wake (told rfl rfl rfl (fun t h => ?_) (List.Sublist.refl _) (.inl ?_))
    · unfold Active at *; grind [St.without]
    · unfold Active; grind
  have h1 : ∀ x ∈ s.samples, x.op ≠ op := by simpa using hx
  simp only [dropOp, dropWaiting_eq h1 ht]
  split
  · rename_i h2
    refine wake (told rfl rfl rfl (fun t h => h) (sub _) (.inr ?_))
    rw [Bool.or_eq_true] at h2
    rcases h2 with h2 | h2
    · obtain ⟨w, h2, h3⟩ := List.any_eq_true.mp h2
      simp at h3
      exact .inl (h3 ▸ ⟨_, (p.waits w h2).1, by simp⟩)
    · obtain ⟨q, h2, h3⟩ := List.any_eq_true.mp h2
      simp at h3
      exact .inr (List.mem_map.mpr ⟨q, h2, h3.1⟩)
  split
  · refine wake (.quit (es := []) rfl (by simp) (fun t h => h) (sub _) (by simp))
  have same : Moves s none { s with
      waits := s.waits.filter (·.op ≠ op)
      pending := (s.pending.map (Pending.drop op)).filter
        fun p => !p.dropped || isDispatch p.request } none :=
    .quit (es := []) rfl (by simp) (fun t h => h) (sub _) (by simp)
  have quit : ∀ {u : State} {es : List Event}, u.queue = s.queue → u.ticket = s.ticket →
      u.log = s.log ++ es →
      (∀ t, u.Active none t → s.Active none t) →
      (u.pending.map (·.op)).Sublist (s.pending.map (·.op)) → s.op.ticket = some op →
      (∀ e ∈ es, e = .effect (.reply op (.error .dropped)) ∨
        ∃ call, e = .effect (.abortCall op call .cancelled)) → Moves s none u none := by
    intro u es hq h2 h3 h4 h5 h6 h7
    refine .quit h2 h3 h4 h5 (fun e he => ?_) hq
    have : s.Active none op := .inr (.inl h6)
    rcases h7 e he with rfl | ⟨_, rfl⟩
    · exact ⟨rfl, by simp [Event.Begins], fun t ht => .inl (ht ▸ this)⟩
    · exact ⟨rfl, by simp [Event.Begins], fun t ht => .inl (ht ▸ this)⟩
  have hd : ∀ {u : State}, u.queue = s.queue → u.ticket = s.ticket → u.log = s.log → u.pending =
      (s.pending.map (Pending.drop op)).filter (fun p => !p.dropped || isDispatch p.request) →
      (∀ t, u.Active none t → s.Active none t) → Moves s none u none := fun hq h1 h2 h3 h4 =>
    .quit (es := []) h1 (by simp [h2]) h4 (h3 ▸ sub _) (by simp) hq
  have acts : ∀ {u : State}, u.op.ticket = none ∨ u.op = s.op → u.samples = s.samples →
      u.telling = s.telling → u.landed = s.landed → u.queue = s.queue →
      ∀ t, u.Active none t → s.Active none t := by
    intro u h1 h2 h3 h4 h5 t h
    unfold Active at *
    rw [h2, h3, h4, h5] at h
    refine h.imp id (.imp (fun h => ?_) id)
    rcases h1 with h1 | h1
    · simp [h1] at h
    · exact h1 ▸ h
  clear told wake hx ht h1
  have one : ∀ {b : Bool}, ∀ e ∈ (if b then [] else [Event.effect (.reply op (.error .dropped))]),
      e = .effect (.reply op (.error .dropped)) ∨
        ∃ call, e = .effect (.abortCall op call .cancelled) := by
    intro b e he
    cases b <;> simp at he
    exact .inl he
  split
  iterate 2
    rename_i ho
    split
    · rename_i hr
      subst hr
      exact quit rfl rfl rfl (acts (.inl rfl) rfl rfl rfl rfl) (sub _) (by rw [ho]; rfl) one
    · exact same
  · rename_i ho
    split
    · rename_i hr
      obtain ⟨rfl, -⟩ := hr
      simp only [tell, say, abortCalls_eq, List.append_assoc, ho]
      refine quit rfl rfl rfl (acts (.inr ho.symm) rfl rfl rfl rfl) (sub _) (by rw [ho]; rfl) ?_
      intro e he
      rcases List.mem_append.mp he with he | he
      · exact .inl (List.mem_singleton.mp he)
      · obtain ⟨c, -, rfl⟩ := List.mem_map.mp he
        exact .inr ⟨_, rfl⟩
    · exact same
  · rename_i ho
    split
    · rename_i hr
      obtain ⟨rfl, -⟩ := hr
      exact quit rfl rfl rfl (acts (.inr rfl) rfl rfl rfl rfl) (sub _) (by rw [ho]; rfl)
        (by simp)
    · exact same
  · split
    · rename_i hl
      refine hd rfl rfl rfl rfl fun t h => ?_
      rcases h with h | h | h | h | h | h
      · simp at h
      · exact .inr (.inr (.inr (.inr (.inl (hl.trans h)))))
      · exact .inr (.inr (.inl h))
      · exact .inr (.inr (.inr (.inl h)))
      · simp [abandon] at h
      · exact .inr (.inr (.inr (.inr (.inr h))))
    · exact same
  · exact same

theorem Moves.trans (a : Moves s h t h') {k : Option Held} (b : Moves t h' u k) :
    Moves s h u k := by
  obtain ⟨es, h1, h2, h3⟩ := a.log
  obtain ⟨fs, h4, h5, h6⟩ := b.log
  have hb : NoBegin (brought t.log) = NoBegin (brought s.log) := by
    rw [show brought t.log = brought s.log from funext fun x => by rw [h1, brought_effects h2]]
  have act : ∀ x, t.Active h' x ∨ NoBegin (brought t.log) x →
      s.Active h x ∨ NoBegin (brought s.log) x := fun x hx =>
    hx.elim (a.active x) fun h => .inr (hb ▸ h)
  have live : ∀ x, t.Live h' x ∨ NoBegin (brought t.log) x →
      s.Live h x ∨ NoBegin (brought s.log) x := fun x hx =>
    hx.elim (a.live x) fun h => .inr (hb ▸ h)
  refine ⟨b.ticket.trans a.ticket, fun x hx => act x (b.active x hx),
    fun x hx => live x (b.live x hx), b.pending.trans a.pending,
    es ++ fs, by rw [h4, h1, List.append_assoc], fun e he =>
      (List.mem_append.mp he).elim (h2 e) (h5 e), fun e he => ?_⟩
  rcases List.mem_append.mp he with he | he
  · exact h3 e he
  · refine fun x => ⟨fun h => live x ((h6 e he x).1 h), fun h => ?_⟩
    rcases (h6 e he x).2 h with h | h | h | h
    · exact (act x (.inl h)).imp id .inl
    · exact (act x (.inr h)).imp id .inl
    · exact .inr (.inr (.inl (a.pending.subset h)))
    · exact .inr (.inr (.inr (a.ticket ▸ h)))

theorem leave_moves (p : Placed (brought s.log) i s none) : Moves s none s.leave none := by
  have hop : ∀ (op : Op) t, (match op with
      | .context _ _ | .call _ _ => Op.none
      | op => op).ticket = some t → op.ticket = some t := by
    intro op t h; cases op <;> first | exact h | simp [Op.ticket] at h
  refine .of rfl (fun t h => .inl ?_) (fun t h => .inl (.inr (.inr h))) (dropAll_ops _)
    ⟨_, rfl, ?_, ?_⟩
  · rcases h with h | h | h | h | h | h
    · simp at h
    · exact .inr (.inl (hop _ _ h))
    · simp [leave] at h
    · simp [leave] at h
    · simp [leave] at h
    · exact .inr (.inr (.inr (.inr (.inr h))))
  · intro e he
    simp only [List.mem_append, List.mem_map] at he
    rcases he with (((⟨_, -, rfl⟩ | ⟨_, -, rfl⟩) | ⟨_, -, rfl⟩) | ⟨_, -, rfl⟩) | he
    iterate 4 rfl
    split at he
    · simp at he
    · obtain ⟨_, -, rfl⟩ := List.mem_map.mp he; rfl
  · intro e he t
    simp only [List.mem_append, List.mem_map] at he
    rcases he with (((⟨w, hw, rfl⟩ | ⟨q, hq, rfl⟩) | ⟨x, hx, rfl⟩) | ⟨x, hx, rfl⟩) | he
    · exact ⟨by simp [Event.Begins], fun h => .inr (.inl (h ▸ ⟨_, (p.waits w hw).1, by simp⟩))⟩
    · exact ⟨by simp [Event.Begins], fun h => .inr (.inr (.inl
        (h ▸ List.mem_map_of_mem (List.mem_filter.mp hq).1)))⟩
    · exact ⟨by simp [Event.Begins], fun h => .inl (.inr (.inr (.inl ⟨x, hx, h⟩)))⟩
    · exact ⟨by simp [Event.Begins], fun h => .inl (.inr (.inr (.inr (.inl (h ▸ hx)))))⟩
    · split at he
      · simp at he
      · obtain ⟨x, hx, rfl⟩ := List.mem_map.mp he
        exact ⟨by simp [Event.Begins], fun h => .inl (.inr (.inl (h ▸ by simpa using hx)))⟩

theorem abortCalls_moves (cause : Cause) : Moves s none (s.abortCalls cause) none := by
  rw [abortCalls_eq]
  refine .of rfl (fun t h => .inl h) (fun t h => .inl (.inr (.inr h))) (List.Sublist.refl _)
    ⟨_, rfl, ?_, ?_⟩
  · intro e he
    split at he
    · obtain ⟨_, -, rfl⟩ := List.mem_map.mp he; rfl
    · simp at he
  · intro e he t
    split at he
    · rename_i ho
      obtain ⟨_, -, rfl⟩ := List.mem_map.mp he
      exact ⟨by simp [Event.Begins], fun h => .inl (.inr (.inl (by rw [ho]; exact congrArg _ h)))⟩
    · simp at he

theorem forget_moves (h1 : ∀ x, s.interrupt = some x → NoBegin (brought s.log) x.op)
    (h2 : ∀ x ∈ s.marks, NoBegin (brought s.log) x.interrupt.op) :
    Moves s none s.forgetInterrupts none := by
  simp only [forgetInterrupts, forgetInterrupt, sayAll, List.append_assoc]
  refine .of rfl (fun t h => .inl h) (fun t h => .inl (.inr (.inr h))) (List.Sublist.refl _)
    ⟨_, rfl, ?_, ?_⟩
  · intro e he
    simp only [List.mem_append, List.mem_map] at he
    rcases he with ⟨_, -, rfl⟩ | ⟨_, ⟨_, -, rfl⟩, rfl⟩ <;> rfl
  · intro e he t
    simp only [List.mem_append, List.mem_map] at he
    rcases he with ⟨x, hx, rfl⟩ | ⟨_, ⟨x, hx, rfl⟩, rfl⟩
    · have := h1 x (by simpa using hx)
      exact ⟨fun h => .inr (h.1 ▸ this), fun h => .inr (.inl (h ▸ this))⟩
    · have := h2 x hx
      exact ⟨fun h => .inr (h.1 ▸ this), fun h => .inr (.inl (h ▸ this))⟩

theorem returned_moves (g : Sound s) (p : Placed (brought s.log) i s none) :
    Moves s none s.returned none := by
  by_cases hp : s.phase = .running
  swap
  · unfold returned
    rw [ite_eq_left hp]
    exact .quit (es := []) rfl (by simp) (fun t h => h) (List.Sublist.refl _) (by simp)
  rw [returned_eq g hp]
  have key : ∀ u : State, Moves s none u none → u.interrupt = s.interrupt → u.marks = s.marks →
      ∀ cause, Moves s none (u.forgetInterrupts.say (.closeChildren cause)) none := by
    intro u m h1 h2 cause
    have hb : brought u.log = brought s.log := by
      obtain ⟨es, hl, he, -⟩ := m.log
      exact funext fun x => by rw [hl, brought_effects he]
    refine (m.trans (forget_moves ?_ ?_)).trans (.of rfl
      (fun t h => .inl h) (fun t h => .inl (.inr (.inr h))) (List.Sublist.refl _)
      ⟨_, rfl, by simp [Event.isEffect], by simp [Event.Begins, Event.IsOf]⟩)
    · rw [hb, h1]; exact fun x h => (p.interrupt x h).noBegin
    · rw [hb, h2]; exact fun x h => (p.marks x h).noBegin
  refine key _ ?_ ?_ ?_ _
  · repeat' split
    · exact leave_moves p
    · exact (leave_moves p).trans (abortCalls_moves _)
    · exact leave_moves p
  · repeat' split
    all_goals simp [abortCalls_eq, leave]
  · repeat' split
    all_goals simp [abortCalls_eq, leave]

end State
end Machine
