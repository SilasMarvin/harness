import Machine.Passing

/-!
# Which dispatches found a call open
-/

namespace Machine

open History

theorem FoundOpen.append {base : List Entry} {log : List Event} {t : Nat}
    (k : FoundOpen base log t) (es : List Event) : FoundOpen base (log ++ es) t := by
  obtain ⟨before, after, rfl, h⟩ := k
  exact ⟨before, after ++ es, by simp, h⟩

theorem Operation.brought {log : List Event} {t : Nat} {q : Request} (k : Operation log t q)
    (es : List Event) : brought (log ++ es) t = some (.begin t q) := brought_more k.1 es

namespace State

variable {i : Input} {n m : Nat} {s s' u : State} {h h' : Option Held}

/-- What is known of the operations that were dropped, and of the reports that wait. -/
structure Forsaken (i : Input) (s : State) : Prop where
  op : s.dropped = true → ∀ t, s.op.ticket = some t →
    t ∈ admitted s.log ∧ (.input (.drop t) ∈ s.log ∨ i = .returned)
  landed : ∀ t, s.landed = some t → t ∈ admitted s.log
  pending : ∀ p ∈ s.pending, p.dropped = true →
    p.op ∈ admitted s.log ∧ (.input (.drop p.op) ∈ s.log ∨ i = .returned)

theorem Forsaken.act (k : s.phase = .running → Forsaken i s) (w : Within i s h)
    (hi : i ≠ .deliver → .input i ∈ s.log) (a : Act i n m s h s' h')
    (hp : s'.phase = .running) : Forsaken i s' := by
  obtain ⟨es, hl, he⟩ := a.returns
  have h1 : s.phase = .running ∨ s.op = .none ∧ s.pending = [] ∧ s.landed = none := by
    have := w.sound.phase
    cases h : s.phase <;> rw [h] at this <;> simp only [InPhase, idle_iff] at this
    case running => exact .inl rfl
    case finishing =>
      clear k hi hl he
      exfalso
      acts a <;> simp_all
      grind [Then.isStart]
    all_goals exact .inr (by simp_all)
  have h2 : ∀ t, s.op.ticket = some t → s.dropped = false → t ∈ admitted s.log :=
    fun t ho hd => (w.ledger.answers.owes (t := t) (by
      cases h : s.op <;> simp [h, Op.ticket] at ho <;> simp [owed, h, hd, ho])).1
  have h3 : ∀ p ∈ s.pending, p.dropped = false → p.op ∈ admitted s.log := fun p hm hd =>
    (w.ledger.answers.owes (t := p.op) (by
      simp only [owed, pendingOwed, List.mem_append, List.mem_map, List.mem_filter]
      simp only [or_assoc]
      exact .inr (.inr (.inr (.inr (.inl ⟨p, ⟨hm, by simp [hd]⟩, rfl⟩)))))).1
  have h4 : ∀ t, i = .drop t → .input (.drop t) ∈ s.log := fun t h => h ▸ hi (by simp [h])
  have h5 := w.sound.over_with
  have h7 := w.sound.dropped
  have h6 : ∀ t, .input (.drop t) ∈ s.log → .input (.drop t) ∈ s'.log := fun t h =>
    hl ▸ List.mem_append_left _ h
  replace k : (s.dropped = true → ∀ t, s.op.ticket = some t →
      t ∈ admitted s.log ∧ (.input (.drop t) ∈ s'.log ∨ i = .returned)) ∧
      (∀ t, s.landed = some t → t ∈ admitted s.log) ∧
      ∀ p ∈ s.pending, p.dropped = true →
        p.op ∈ admitted s.log ∧ (.input (.drop p.op) ∈ s'.log ∨ i = .returned) := by
    rcases h1 with h1 | ⟨h1, h8, h9⟩
    · obtain ⟨k1, k2, k3⟩ := k h1
      exact ⟨fun h t ht => (k1 h t ht).imp id (.imp (h6 t) id), k2,
        fun p hm h => (k3 p hm h).imp id (.imp (h6 _) id)⟩
    · simp [h1, h8, h9, Op.ticket]
  obtain ⟨k1, k2, k3⟩ := k
  replace h4 := fun t h => h6 t (h4 t h)
  suffices (s'.dropped = true → ∀ t, s'.op.ticket = some t →
      t ∈ admitted s.log ∧ (.input (.drop t) ∈ s'.log ∨ i = .returned)) ∧
      (∀ t, s'.landed = some t → t ∈ admitted s.log) ∧
      ∀ p ∈ s'.pending, p.dropped = true →
        p.op ∈ admitted s.log ∧ (.input (.drop p.op) ∈ s'.log ∨ i = .returned) by
    have ha : admitted s'.log = admitted s.log := by rw [hl, admitted_effects he]
    exact ⟨ha ▸ this.1, ha ▸ this.2.1, ha ▸ this.2.2⟩
  generalize s'.log = l at *
  generalize admitted s.log = A at *
  clear hl he h6 hi w h1
  refine ⟨?_, ?_, ?_⟩ <;> acts a <;> first
    | exact k1
    | exact k2
    | exact k3
    | grind [Op.ticket, Pending.drop]

/-- What each write answers, and what a dispatch found when its turn came. `base` is the journal
the agent continues. -/
structure Finding (base : List Entry) (i : Input) (s : State) (h : Option Held) : Prop where
  found : ∀ t max, brought s.log t = some (.begin t (.dispatch max)) →
    s.Passed (i.reports = true) h t → FoundOpen base s.log t
  spares : ∀ before items rest, s.log = before ++ .effect (.write items) :: rest →
    ∀ t max, Operation before t (.dispatch max) → TurnCame before t →
      Spares before items t ∨ t ∈ replies s.log ∨ s.Passed True h t
  runs : ∀ t, .effect (.run t) ∈ s.log →
    ∃ j, brought s.log t = some j ∧ ∀ max, j ≠ .begin t (.dispatch max)
  gone : s.phase = .running → Forsaken i s
  reported : ∀ w ∈ s.queue, ∀ x, w.next = .reported x →
    ∃ item ∈ w.items, ∃ note, item.entry = .interrupted note
  log : ∀ past t r rest max, s.log = past ++ .effect (.reply t r) :: rest →
    brought past t = some (.begin t (.dispatch max)) →
      r = .error .dropped ∨ r = .error .closed ∨ r = .error .journal ∨
        FoundOpen base past t ∧ (r = .ok .completed → ∃ call, .effect (.startCall t call) ∈ past) ∨
        r = .ok .completed ∧ (∀ call, .effect (.startCall t call) ∉ past) ∧ FoundNone base past t

theorem Finding.unrun {base : List Entry} (k : Finding base i s h) {t max : Nat}
    (hr : .effect (.run t) ∈ s.log) : brought s.log t ≠ some (.begin t (.dispatch max)) := by
  obtain ⟨j, h1, h2⟩ := k.runs t hr
  rw [h1]
  exact fun h => h2 max (Option.some.inj h)

/-- A write that is made once the turn of the dispatch `t` came answers no call for it, unless it
is in progress. -/
theorem Finding.sparing {base : List Entry} (k : Finding base .deliver s none)
    (w : Within .deliver s none) (sr : SamplesRan s) (tu : Turns s none) {v : Write}
    {rest : List Write} (hq : s.queue = v :: rest) {t max : Nat}
    (ho : Operation s.log t (.dispatch max)) (hc : TurnCame s.log t) :
    Spares s.log v.items t ∨ t ∈ replies s.log ∨ s.Passed True none t := by
  by_cases hr : t ∈ replies s.log
  · exact .inr (.inl hr)
  rcases begin_slots w.placed ho.1 (w.ledger.answers.waiting ho.2 hr) with
    h1 | ⟨x, h1, rfl⟩ | h1 | ⟨p, hp, rfl, hf⟩
  · exact .inr (.inr (.inl h1))
  · have := (sr x h1).1.symm.trans ho.1; simp at this
  · exact .inr (.inr (.inr (.inl h1)))
  left
  have hph := w.sound.phase
  have run : s.phase = .running := by
    cases h : s.phase <;> rw [h] at hph <;> simp only [InPhase, idle_iff] at hph
    case finishing => have := hph.2.2.1 p hp; simp [hf] at this
    all_goals simp_all
  rw [run] at hph
  have hv : v.next ∈ s.thens := by simp [thens, hq]
  have hm : v ∈ s.queue := by simp [hq]
  have hs := hph.2 _ hv
  have alone : ∀ source, v.items = [⟨.record, source⟩] → Spares s.log v.items p.op :=
    fun source h => .inl (by simp [h, Entry.answers])
  -- What is written is of the operation in progress, which began before.
  have other : ∀ d, s.op.ticket = some d → Spares s.log v.items p.op := fun d hd => by
    obtain ⟨q, hb⟩ := w.placed.op d hd
    have adm : d ∈ admitted s.log := by
      cases h : s.dropped with
      | true => exact ((k.gone run).op h d hd).1
      | false =>
        refine (w.ledger.answers.owes (t := d) ?_).1
        cases h1 : s.op <;> simp [h1, Op.ticket] at hd <;> simp [owed, h1, h, hd]
    have hu : s.Underway none d := .inl (.inr (.inl hd))
    have lt : d < p.op := tu.ahead d ⟨q, hb, adm⟩ hu _ (List.mem_map_of_mem hp)
    cases h : s.dropped with
    | true =>
      refine .inr (.inr ⟨d, lt, (((k.gone run).op h d hd).2).resolve_right (by simp), ?_⟩)
      intro next hn r h1 h2 e he h3
      rcases tu.order next ⟨r, h1⟩ (.inr ⟨e, he, h3⟩) d hn ⟨q, hb, adm⟩ with ⟨-, h4⟩ | h4
      · exact h4 (.inr (.inl hd))
      · have := h1.1.symm.trans h4.2.1.1
        exact h2 (by simpa using this)
    | false =>
      have hn : d ∉ replies s.log := by
        refine (w.ledger.answers.owes (t := d) ?_).2
        cases h1 : s.op <;> simp [h1, Op.ticket] at hd <;> simp [owed, h1, h, hd]
      rcases hc.2.2 d lt q ⟨hb, adm⟩ with h1 | ⟨-, h1⟩
      · exact absurd h1 hn
      · have := h1.1.symm.trans ho.1; simp at this
  cases hn : v.next with
  | spawned _ | resumed _ | finished => simp [hn, Then.isStart] at hs
  | sampled _ | recorded _ =>
    obtain ⟨source, h⟩ := w.sound.records v hm (by simp [hn, Then.isRecord])
    exact alone source h
  | reported x => exact .inr (.inl (k.reported v hm x hn))
  | call id o =>
    obtain ⟨d, m, h⟩ := w.sound.dispatch_of (hn ▸ hv)
    exact other d (by simp [h, Op.ticket])
  | done d r l => exact other d (by simp [w.sound.done d r l (hn ▸ hv), Op.ticket])

theorem _root_.Machine.Act.wrote (a : Act i n m s h s' h') {items : List Item}
    (hl : s'.log = s.log ++ [.effect (.write items)]) :
    i = .deliver ∧ h = none ∧ ∃ v rest, s.queue = v :: rest ∧ v.items = items := by
  acts a
  case write => simp at hl; grind
  all_goals
    simp only [List.append_assoc, List.append_cancel_left_eq, List.self_eq_append_right] at hl
    first
    | (simp at hl; done)
    | (have hm := hl ▸ List.mem_singleton.mpr rfl; grind)

theorem Finding.reported_act {base : List Entry} (k : Finding base i s h)
    (a : Act i n m s h s' h') : ∀ w ∈ s'.queue, ∀ x, w.next = .reported x →
      ∃ item ∈ w.items, ∃ note, item.entry = .interrupted note := by
  have k1 := k.reported
  have snoc : ∀ {v : Write}, (∀ x, v.next = .reported x →
      ∃ item ∈ v.items, ∃ note, item.entry = .interrupted note) →
      ∀ w ∈ s.queue ++ [v], ∀ x, w.next = .reported x →
        ∃ item ∈ w.items, ∃ note, item.entry = .interrupted note := by
    intro v hv w hw
    rcases List.mem_append.mp hw with hw | hw
    · exact k1 w hw
    · rw [List.mem_singleton.mp hw]; exact hv
  clear k
  acts a
  case report x _ _ _ _ _ _ _ _ _ _ =>
    refine snoc fun _ _ => ⟨⟨.interrupted x.note.isSome, .interrupt x.op⟩, ?_, _, rfl⟩
    simp [reportItems]
  all_goals first
    | exact k1
    | (refine snoc fun _ h => ?_; simp at h; done)
    | (intro w hw; exact k1 w (by simp [*]))

theorem _root_.Machine.ChainEnded.ran {log : List Event} {t : Nat} (k : ChainEnded log t) :
    .effect (.run t) ∈ log := by
  obtain ⟨past, i, rest, rfl, -, h, -⟩ := k
  exact List.mem_append_left _ h.ran

theorem Finding.act {base : List Entry} (k : Finding base i s h) (g : Weighs i s h)
    (g' : Weighs i s' h') (w : Within i s h) (w' : Within i s' h')
    (j : i.goesOn = true → s.phase ≠ .new → Journaled base s) (a : Act i n m s h s' h') :
    Finding base i s' h' := by
  obtain ⟨es, hl, he⟩ := a.returns
  have hb : brought s'.log = brought s.log := by rw [hl]; exact funext (brought_effects he)
  have logged : i ≠ .deliver → .input i ∈ s.log := fun h => by
    obtain ⟨_, _, h, -⟩ := g.logged h; rw [h]; simp
  have ends : ∀ x, h = some x → i.ends x.op → x.request = none := fun x hx hi => by
    rcases g.decides.held x hx with ⟨j, h1, h2⟩ | ⟨q, rfl⟩ | h1 | ⟨q, -, -, ⟨-, -, -, h1⟩ | ⟨h1, -⟩⟩
    · obtain ⟨q, h3⟩ := (w.placed.ended x hx hi).1
      exact absurd (Option.some.inj (h1.symm.trans h3)) (h2 q)
    · exact hi.elim
    · rcases h1 with rfl | rfl <;> exact hi.elim
    · exact h1
    · exact (Input.ends_begins hi h1).elim
  have turn : ∀ x q, h = some x → x.request = some q → i.reports = true →
      i.goesOn = true ∧ s.op = .none ∧ x.by_ = none ∧ TurnCame s.log x.op := fun x q hx hq hr => by
    rcases g.decides.held x hx with ⟨j, h1, h2⟩ | ⟨q, rfl⟩ | h1 |
      ⟨q, -, -, ⟨-, -, -, h1⟩ | ⟨h1, h2, h3, -, ⟨h4, -⟩ | ⟨-, h4⟩⟩⟩
    · exact absurd (Option.some.inj (h1.symm.trans (w.placed.asked x hx q hq).1)) (h2 q)
    · simp [Input.reports, Input.goesOn] at hr
    · rcases h1 with rfl | rfl <;> cases hr
    · simp [h1] at hq
    · simp [h4] at hq
    · exact ⟨h1, h2, h3, h4⟩
  have asked : ∀ x q, h = some x → x.request = some q → ∀ q', brought s.log x.op =
      some (.begin x.op q') → q = q' := fun x q hx hq q' h1 => by
    have := (w.placed.asked x hx q hq).1.symm.trans h1; simpa using this
  have opens : i.goesOn = true → s.phase ≠ .new → s.history.opened =
      openCalls (origin base) (later base ++ Machine.durable s.log) := fun h hp =>
    (j h hp).history.opened
  refine ⟨fun t max h1 h2 => ?_, fun before items rest h1 t max h2 h3 => ?_, fun t h1 => ?_,
    Forsaken.act k.gone w logged a, k.reported_act a, fun past t r rest max h1 h2 => ?_⟩
  · rw [hb] at h1
    rcases a.passes (fun x q hx hq hr => (turn x q hx hq hr).2.1) ends h2 with
      h3 | ⟨v, hv, rfl⟩ | ⟨h3, h4⟩ | ⟨x, q, hx, rfl, hq, hr, h3⟩
    · rw [hl]; exact (k.found t max h1 h3).append es
    · have := (w.placed.waits v hv).1.symm.trans h1; simp at this
    · exact absurd h1 (k.unrun (g.decides.ended t h3 (.inl h4)).ran)
    · obtain rfl := asked x q hx hq _ h1
      rcases h3 with h3 | h3 | ⟨h3, h6, -, h4⟩
      · simp [Request.isAside] at h3
      · simp [Request.isWrite] at h3
      · obtain ⟨hg, -, -, h5⟩ := turn x _ hx hq hr
        rw [h3]
        exact ⟨s.log, [], by simp, h5, opens hg (by simp [h6]) ▸ h4⟩
  · have hbt : brought s.log t = some (.begin t (.dispatch max)) := by
      have := h2.brought (.effect (.write items) :: rest)
      rwa [← h1, hb] at this
    rw [hl] at h1
    rcases split_append h1 with ⟨more, h4, -⟩ | ⟨mid, h4, h5⟩
    · rcases k.spares before items more h4 t max h2 h3 with h5 | h5 | h5
      · exact .inl h5
      · rw [hl, replies_append]; exact .inr (.inl (List.mem_append_left _ h5))
      · refine .inr (a.stays w.sound (fun hi => ?_) (fun x hx hx' hi => ?_) h5)
        · exact ⟨_, Option.some.inj ((w.placed.own t hi).symm.trans hbt)⟩
        · exact k.unrun (g.decides.ended t hi (.inr ⟨x, hx, hx'⟩)).ran hbt
    · have h6 : s'.log = s.log ++ [.effect (.write items)] := by
        obtain ⟨es', hl', hc⟩ := a.speaks w.placed
        obtain rfl : es' = es := List.append_cancel_left (hl'.symm.trans hl)
        have hm : .effect (.write items) ∈ es' := h5 ▸ by simp
        rcases hc with hc | ⟨_, rfl, -⟩ | ⟨_, _, rfl, -⟩ | ⟨v, _, rfl, -⟩
        · have := (hc _ hm).2.1; simp [Event.isMute] at this
        · simp at hm
        · simp at hm
        · rw [hl']; simp at hm; rw [hm]
      obtain ⟨rfl, rfl, v, rest', hq, rfl⟩ := a.wrote h6
      obtain rfl : before = s.log := by
        have h7 := hl.symm.trans h6
        obtain rfl := List.append_cancel_left h7
        cases mid with
        | nil => simpa using h4
        | cons x mid => simp at h5
      obtain ⟨sr, tu, -⟩ := g.goes rfl
      rcases k.sparing w sr tu hq h2 h3 with h7 | h7 | h7
      · exact .inl h7
      · rw [hl, replies_append]; exact .inr (.inl (List.mem_append_left _ h7))
      · exact .inr (a.stays w.sound (by simp [Input.ticket]) (by simp) h7)
  · rw [hb]
    rcases a.chained h1 with h2 | ⟨x, q, hx, rfl, hq, h2⟩
    · exact k.runs t h2
    · refine ⟨_, (w.placed.asked x hx q hq).1, ?_⟩
      rintro max h3
      cases h3
      simp [Request.isAside] at h2
  rw [hl] at h1
  rcases split_append h1 with ⟨more, h3, -⟩ | ⟨mid, rfl, h3⟩
  · exact k.log past t r more max h3 h2
  obtain ⟨es', hl', hc⟩ := a.speaks w.placed
  obtain rfl : es' = es := List.append_cancel_left (hl'.symm.trans hl)
  have hr : .effect (.reply t r) ∈ es' := h3 ▸ by simp
  have hc := hc.resolve_right (by
    rintro (⟨_, rfl, -⟩ | ⟨_, _, rfl, -⟩ | ⟨_, _, rfl, -⟩) <;> simp at hr)
  have hm : ∀ e ∈ mid, e.isEffect ∧ e.isMute = true := fun e he =>
    have := hc e (h3 ▸ List.mem_append_left _ he); ⟨this.1, this.2.1⟩
  have hbt : brought s.log t = some (.begin t (.dispatch max)) := by
    rwa [brought_effects fun e h => (hm e h).1] at h2
  have nb : ¬ NoBegin (brought s.log) t := fun ⟨_, h4, h5⟩ =>
    h5 _ (Option.some.inj (h4.symm.trans hbt))
  have found := fun (h4 : s.Passed (i.reports = true) h t)
      (h5 : r = .ok .completed → ∃ call, .effect (.startCall t call) ∈ s.log) =>
    And.intro ((k.found t max hbt h4).append mid) fun h6 =>
      (h5 h6).imp fun _ => List.mem_append_left mid
  rcases (hc _ hr).2.2 t r rfl with h4 | ⟨h4, -⟩ | ⟨h4, -⟩ | ⟨x, hx, rfl, h4⟩ | ⟨-, v, hv, h4⟩
  · exact absurd h4 nb
  · exact h4.imp id .inl
  · exact .inr (.inr (.inl h4))
  · by_cases hrep : i.reports = true
    · cases hq : x.request with
      | none =>
        refine .inr (.inr (.inr (.inl (found (.inr (.inr ⟨hrep, x, hx, rfl, hq⟩)) ?_))))
        rintro rfl
        rcases g.decides.held x hx with h5 | ⟨q, rfl⟩ | h5 | ⟨q, -, d⟩
        · exact absurd h5 nb
        · cases hrep
        · rcases h5 with rfl | rfl <;> cases hrep
        rcases d.2 with ⟨-, h5, -⟩ | ⟨hg, -, -, -, ⟨-, -, h5 | ⟨-, h5⟩⟩ | ⟨h5, -⟩⟩
        · exact absurd hbt (k.unrun h5.ran)
        · exact h5.1
        · rcases h4 with h4 | h4
          · rcases h4.judged (.inl hg) with ⟨-, h6⟩ | ⟨h6, ⟨_, -, h7, -⟩ |
              ⟨-, h7 | ⟨⟨_, h7⟩, -⟩ | ⟨-, h7, h8, -⟩⟩⟩
            · cases h6
            · cases h7
            · simp [hq] at h7
            · simp [hq] at h7
            · simp [h6, h7, h8] at h5
          · cases h4.1
        · simp [hq] at h5
      | some q =>
        obtain rfl := asked x q hx hq _ hbt
        obtain ⟨hg, ho, hby, tc⟩ := turn x _ hx hq hrep
        rcases h4 with h4 | ⟨-, -, -, -, h4⟩
        swap
        · simp [hby] at h4
        rcases h4.judged (.inl hg) with ⟨-, h5⟩ | ⟨-, ⟨_, -, -, h5⟩ | ⟨-, h5 | ⟨-, rfl⟩ | ⟨h5, -⟩⟩⟩
        · exact .inr (.inr (.inl h5))
        · simp [hq, Request.isAside] at h5
        · simp [hq, Request.isWrite] at h5
        · refine .inr (.inr (.inr (.inr
            ⟨rfl, fun c hc => ?_, ?_, fun before items rest' h5 h6 h7 => ?_⟩)))
          · refine (List.mem_append.mp hc).elim (tc.2.1 c) fun hc => ?_
            have := (hm _ hc).2; simp [Event.isMute] at this
          · have h5 : s.history.opened = [] := by
              cases h4.through rfl with
              | started h | context h => rw [h] at hg; cases hg
              | calls _ h => simp [hq] at h
              | dispatch _ _ h => exact h
              | push _ h => simp [hq] at h
            have h6 : book (s.log ++ mid) = book s.log := book_quiet fun e he => by
              obtain ⟨h7, h8⟩ := hm e he
              cases e with
              | input => simp [Event.isEffect] at h7
              | effect e => cases e <;> first | rfl | simp [Event.isMute] at h8
            unfold Machine.durable
            rw [h6]
            exact (opens hg (h4.completed rfl).1).symm.trans h5
          · rcases split_append h5 with ⟨more, h8, -⟩ | ⟨mid', -, h8⟩
            · obtain ⟨q, h9, h10⟩ := h6
              have h11 : q = .dispatch max := by
                have := brought_more h9 (.effect (.write items) :: more)
                rw [← h8, hbt] at this
                simpa using this.symm
              subst h11
              rcases k.spares before items more h8 _ max ⟨h9, h10⟩ h7 with
                h12 | h12 | h12 | h12 | ⟨-, y, h12, -, h13⟩
              · exact h12
              · have h13 := w'.ledger.answers.single x.op
                have h14 := List.count_pos_iff.mpr h12
                have h15 : 0 < (replies es').count x.op := List.count_pos_iff.mpr
                  (List.mem_filterMap.mpr ⟨_, hr, rfl⟩)
                rw [hl, replies_append, List.count_append] at h13
                omega
              · simp [ho, Op.ticket] at h12
              · obtain ⟨y, h13⟩ := w.sound.telling (List.ne_nil_of_mem h12)
                simp [ho] at h13
              · cases hx.symm.trans h12; simp [hq] at h13
            · have := (hm _ (h8 ▸ List.mem_append_right _ (List.mem_cons_self ..))).2
              simp [Event.isMute] at this
        · simp [hq, Request.isAside] at h5
    · rcases h4 with h4 | ⟨-, h4, -⟩
      swap
      · exact absurd h4 hrep
      rcases g.decides.held x hx with h5 | ⟨q, rfl⟩ | h5 | ⟨q, -, d⟩
      · exact absurd h5 nb
      · exact .inr (.inl (h4.begun q rfl))
      · exact .inl (h4.dropped (by rcases h5 with rfl | rfl <;> rfl))
      · exact absurd d.reports hrep
  · rcases h4 with (⟨⟨l, h5⟩, h6⟩ | ⟨-, h5, h6⟩) | ⟨h5, -⟩
    · have := w.sound.done t r l (by simp [thens, hv, h5])
      refine .inr (.inr (.inr (.inl (found (.inl ⟨by simp [this, Op.ticket], h6⟩) ?_))))
      rintro rfl
      rcases g.decides.writing v.next (by simp [hv]) t _ (.inl ⟨⟨l, h5⟩, h6⟩) with
        h7 | ⟨q, h7, h8⟩
      · exact absurd h7 nb
      obtain rfl : q = .dispatch max := by simpa using h7.symm.trans hbt
      rcases h8 with ⟨h8, -⟩ | ⟨-, before, after, h8, h9 | ⟨h9 | ⟨-, h9⟩, -⟩, -⟩
      · simp [Request.isWrite] at h8
      · exact absurd hbt (k.unrun (h8 ▸ List.mem_append_left _ h9.ran))
      · exact h9.1.imp fun _ h => h8 ▸ List.mem_append_left _ h
      · exact absurd rfl h9
    · exact .inr (.inr (.inr (.inl (found (.inr (.inl h5)) (by simp [h6])))))
    · obtain ⟨q, h6, h7⟩ := g.decides.sampled t (by simp [thens, hv, h5])
      obtain rfl : q = .dispatch max := by simpa using h6.symm.trans hbt
      rcases h7 with ⟨h7, -⟩ | ⟨-, before, after, h7, h8 | ⟨-, -, h8⟩, -⟩
      · simp [Request.isWrite] at h7
      · exact absurd hbt (k.unrun (h7 ▸ List.mem_append_left _ h8.ran))
      · exact h8.elim

end State
end Machine
