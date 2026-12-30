import Machine.Reasons

/-!
# What decided each reply, from step to step
-/

namespace Machine

open History

namespace State

variable {i : Input} {n m : Nat} {s s' u : State} {h h' : Option Held}

theorem Says.ending {next : Then} {t : Nat} {r : Reply} (k : s.Says next t r) (g : Sound s)
    (hu : next ∈ s.thens) : ending s.op = true ∧ next.isEnd = true := by
  rcases k with ⟨⟨l, rfl⟩, -⟩ | ⟨⟨a, rfl⟩, -⟩
  · exact ⟨by rw [g.done _ _ _ hu]; rfl, rfl⟩
  · exact ⟨by rw [g.reported _ hu]; rfl, rfl⟩

/-- What is written before the last write of an operation is a record. -/
theorem Sound.first (g : Sound s) {v : Write} {rest : List Write} (hq : s.queue = v :: rest)
    {next : Then} (hn : next ∈ rest.map (·.next)) (he : next.isEnd = true) :
    v.items.map (·.entry) = [.record] := by
  have ho : ending s.op = true := by
    cases h : ending s.op with
    | true => rfl
    | false =>
      have := g.ends
      rw [h] at this
      have := List.countP_eq_zero.mp this next (by
        simp only [thens, hq, List.map_cons]
        exact List.mem_append_right _ (List.mem_cons_of_mem _ hn))
      exact absurd he this
  have hv : v.next ∈ s.thens := by simp [thens, hq]
  have hp := g.phase_of (by rintro h; simp [h, ending] at ho)
  have hk : v.next.isStart = false ∧ v.next ≠ .finished := by
    have := g.phase
    rcases hp with h | h <;> rw [h] at this
    · exact this.2 _ hv
    · exact this.2.1 _ hv
  have he' : v.next.isEnd = false := by
    cases h : v.next.isEnd with
    | false => rfl
    | true =>
      have h1 := g.ends
      have h2 : 0 < (rest.map (·.next)).countP (·.isEnd) :=
        List.countP_pos_iff.mpr ⟨next, hn, he⟩
      simp only [ho, thens, hq, List.map_cons, List.countP_append, List.countP_cons, h,
        ite_true] at h1
      omega
  have hr : v.next.isRecord = true := by
    cases h : v.next with
    | call id op =>
      obtain ⟨op, max, h1⟩ := g.dispatch_of (h ▸ hv)
      simp [h1, State.ending] at ho
    | _ => simp_all [Then.isStart, Then.isEnd, Then.isRecord]
  obtain ⟨source, h1⟩ := g.records v (by simp [hq]) hr
  simp [h1]

theorem Decides.queue_act (k : Decides i s h) (w : Within i s h)
    (more : i.goesOn = true → Turns s h ∧ Tracked s h) (a : Act i n m s h s' h') :
    ∀ u ∈ s'.queue.map (·.next), ∀ t r, s'.Says u t r → NoBegin (brought s'.log) t ∨
      AskedFor (brought s'.log) t fun q => Reasoned (Waits t) s'.log t q r := by
  obtain ⟨es, hl, hc⟩ := a.speaks w.placed
  intro u hu t r hs
  rcases (a.defers w.sound hs).1 hu with ⟨h1, h2⟩ | ⟨h1, h2⟩
  swap
  · rw [h2]; exact h1.reasoned w k more fun _ => by simp [Waits]
  have hm : u ∈ s.thens := by simp only [thens]; exact List.mem_append_right _ h1
  obtain ⟨h3, h4⟩ := h2.ending w.sound hm
  have key : (∀ e ∈ es, e.isEffect) ∧ ∀ l, Waits t l → Waits t (l ++ es) := by
    rcases hc with hc | ⟨_, -, hc⟩ | ⟨_, _, -, _, hc⟩ | ⟨v, rest, rfl, -, h5, h6, -⟩
    · exact ⟨fun e he => (hc e he).1, fun l hl =>
        hl.append fun e he => Event.isMute.mute (hc e he).2.1 t⟩
    · simp [hc, ending] at h3
    · simp [hc, ending] at h3
    · exact ⟨by simp [Event.isEffect], fun l hl => hl.record (w.sound.first h5 (h6 ▸ hu) h4)⟩
  rw [hl, show brought (s.log ++ es) = brought s.log from funext (brought_effects key.1)]
  exact (k.queue u h1 t r h2).imp id fun ⟨q, h5, h6⟩ => ⟨q, h5, h6.append key.2⟩

theorem Decides.writing_act (k : Decides i s h) (w : Within i s h)
    (more : i.goesOn = true → Turns s h ∧ Tracked s h) (a : Act i n m s h s' h') :
    ∀ u, s'.writing.map (·.next) = some u → ∀ t r, s'.Says u t r → NoBegin (brought s'.log) t ∨
      AskedFor (brought s'.log) t fun q => Reasoned (WritesLast t) s'.log t q r := by
  obtain ⟨es, hl, hc⟩ := a.speaks w.placed
  intro u hu t r hs
  rcases (a.defers w.sound hs).2 hu with ⟨h1, h2⟩ | ⟨v, rest, h1, rfl, -, h2, h3⟩ | ⟨h1, h2, y, h3⟩
  · have hm : u ∈ s.thens := by simp only [thens, h1]; simp
    obtain ⟨h3, h4⟩ := h2.ending w.sound hm
    have hc : ∀ e ∈ es, e.isEffect ∧ e.Mute t := by
      rcases hc with hc | ⟨_, -, hc⟩ | ⟨_, _, -, _, hc⟩ | ⟨v, rest, rfl, h5, -⟩
      · exact fun e he => ⟨(hc e he).1, Event.isMute.mute (hc e he).2.1 t⟩
      · simp [hc, ending] at h3
      · simp [hc, ending] at h3
      · simp [h5] at h1
    rw [hl, show brought (s.log ++ es) = brought s.log from
      funext (brought_effects fun e he => (hc e he).1)]
    exact (k.writing u h1 t r h2).imp id fun ⟨q, h5, h6⟩ =>
      ⟨q, h5, h6.append fun l hl => hl.append fun e he => (hc e he).2⟩
  · rw [h2, show brought (s.log ++ _) = brought s.log from
      funext (brought_effects (by simp [Event.isEffect]))]
    have h4 := (h3.ending w.sound (by simp [thens, h1])).2
    exact (k.queue v.next (by simp [h1]) t r h3).imp id fun ⟨q, h5, h6⟩ =>
      ⟨q, h5, h6.append fun l hl => hl.last (k.last v (by simp [h1]) h4)⟩
  · rw [h2]; exact h1.reasoned w k more fun h => absurd h3 (h y)

theorem _root_.Machine.Act.samples_next (a : Act i n m s h s' h') {t : Nat}
    (ht : .sampled t ∈ s'.thens) : .sampled t ∈ s.thens ∨ ∃ x, h = some x ∧ x.op = t ∧ i.ends t ∧
      s.stop = none ∧ s.interrupt = none ∧ s.op = .none ∧ s'.log = s.log := by
  acts a
  case recordSample => grind
  all_goals first
    | exact .inl ht
    | (left; simp_all; done)

theorem Decides.sampled_act (k : Decides i s h) (w : Within i s h) (a : Act i n m s h s' h') :
    ∀ t, .sampled t ∈ s'.thens → AskedFor (brought s'.log) t fun q =>
      Reasoned (fun _ => False) s'.log t q (.ok .completed) := by
  intro t ht
  rcases a.samples_next ht with h1 | ⟨x, hx, rfl, h1, h2, h3, h4, h5⟩
  · obtain ⟨es, hl, he⟩ := a.returns
    rw [hl, show brought (s.log ++ es) = brought s.log from funext (brought_effects he)]
    obtain ⟨q, h2, h3⟩ := k.sampled t h1
    exact ⟨q, h2, h3.append fun _ h => h.elim⟩
  · rw [h5]
    rcases k.held x hx with ⟨j, h6, h7⟩ | ⟨q, rfl⟩ | h6 | ⟨q, h6, d⟩
    · obtain ⟨q, h8⟩ := (w.placed.ended x hx h1).1
      exact absurd (Option.some.inj (h6.symm.trans h8)) (h7 q)
    · exact h1.elim
    · rcases h6 with rfl | rfl <;> exact h1.elim
    · rcases d.2 with ⟨-, h7, h8, -⟩ | ⟨h7, -⟩
      · exact ⟨q, h6, .inr ⟨h8, s.log, [], by simp, .inl h7, .own (w.placing.stop ▸ h2)
          (w.accepted_none d.reports h4 h3) rfl⟩⟩
      · exact (Input.ends_begins h1 h7).elim

theorem isLast_give {op : Nat} {ms : List Msg} (h : ms ≠ []) : IsLast (give op ms) := by
  obtain ⟨m, ms, rfl⟩ := List.exists_cons_of_ne_nil h
  constructor <;> simp [give]

theorem isLast_answers (h : s.answers ≠ []) : IsLast s.answers := by
  unfold answers at h ⊢
  generalize s.history.opened.filter _ = l at h ⊢
  cases l with
  | nil => simp at h
  | cons c l =>
    refine ⟨⟨_, List.mem_cons_self .., by simp [results]⟩, ?_⟩
    simp only [List.mem_map]
    rintro _ ⟨c, -, rfl⟩
    simp only [answerSource]
    split <;> simp

theorem isLast_report {x : Interrupt} {op : Nat} {text : Bool} :
    IsLast (s.reportItems x op text) := by
  refine ⟨⟨⟨.interrupted x.note.isSome, .interrupt x.op⟩, by simp [reportItems], by simp⟩, ?_⟩
  intro item hi
  simp only [reportItems, List.mem_append, List.mem_map] at hi
  rcases hi with ((hi | ⟨_, -, rfl⟩) | hi) | hi
  · split at hi <;> simp at hi; subst hi; simp
  · simp
  · split at hi <;> simp at hi; subst hi; simp
  · simp at hi; subst hi; simp

theorem Decides.last_act (k : Decides i s h) (a : Act i n m s h s' h') :
    ∀ w ∈ s'.queue, w.next.isEnd = true → IsLast w.items := by
  have k1 := k.last
  have snoc : ∀ {v : Write}, (v.next.isEnd = true → IsLast v.items) →
      ∀ w ∈ s.queue ++ [v], w.next.isEnd = true → IsLast w.items := by
    intro v hv w hw
    rcases List.mem_append.mp hw with hw | hw
    · exact k1 w hw
    · rw [List.mem_singleton.mp hw]; exact hv
  clear k
  acts a
  case writeLast c =>
    refine snoc fun _ => ?_
    cases c with
    | push _ h1 => exact isLast_give h1
    | checkpoint => constructor <;> simp [carryOn]
    | reply => constructor <;> simp
  case report => exact snoc fun _ => isLast_report
  case answerOpen h1 => exact snoc fun _ => isLast_answers h1
  all_goals first
    | exact k1
    | (refine snoc fun h => ?_; simp [Then.isEnd] at h; done)
    | (intro w hw; exact k1 w (by simp [*]))

theorem Decides.op_act (k : Decides i s h) (p : Placed (brought s.log) i s h)
    (a : Act i n m s h s' h') : ∀ t, s'.op.ticket = some t → s'.op ≠ .writing t →
      s'.dropped = false → AskedFor (brought s.log) t (·.isWrite = false) := by
  have k1 := k.op
  have k2 : ∀ x, h = some x → x.request = some .context ∨ x.request = some .call ∨
      x.request = some .step ∨ (∃ max, x.request = some (.dispatch max)) →
      AskedFor (brought s.log) x.op (·.isWrite = false) := by
    rintro x hx (h | h | h | ⟨_, h⟩) <;> exact ⟨_, (p.asked x hx _ h).1, rfl⟩
  clear k p
  generalize brought s.log = b at *
  acts a
  case returned => cases h : s.op <;> simp [Op.ticket]
  all_goals first | exact k1 | grind [Op.ticket]

theorem Decides.samples_act (k : Decides i s h) (p : Placed (brought s.log) i s h)
    (a : Act i n m s h s' h') :
    ∀ x ∈ s'.samples, AskedFor (brought s.log) x.op (·.isWrite = false) := by
  have k1 := k.samples
  have k2 : ∀ x, h = some x → x.request = some .sample ∨ i.ends x.op →
      AskedFor (brought s.log) x.op (·.isWrite = false) := by
    rintro x hx (h | h)
    · exact ⟨_, (p.asked x hx _ h).1, rfl⟩
    · rcases k.held x hx with ⟨j, h6, h7⟩ | ⟨q, rfl⟩ | h6 | ⟨q, h6, d⟩
      · obtain ⟨q, h8⟩ := (p.ended x hx h).1
        exact absurd (Option.some.inj (h6.symm.trans h8)) (h7 q)
      · exact h.elim
      · rcases h6 with rfl | rfl <;> exact h.elim
      · rcases d.2 with ⟨-, -, h8, -⟩ | ⟨h7, -⟩
        · exact ⟨q, h6, h8⟩
        · exact (Input.ends_begins h h7).elim
  clear k p
  generalize brought s.log = b at *
  acts a
  all_goals first | exact k1 | grind

theorem _root_.Machine.Act.still_ends (a : Act i n m s h s' h') {t : Nat} (ht : i.ends t)
    (hc : s'.Chains t ∨ ∃ x, h' = some x ∧ x.op = t) : s.Chains t ∨ ∃ x, h = some x ∧ x.op = t := by
  have hg : i.goesOn = true → False := Input.ends_begins ht
  have hd : i.drops = true → False := fun h => by
    cases i <;> simp [Input.ends, Input.drops] at ht h
  have hr : ∀ op how, i ≠ .receive op how := by rintro _ _ rfl; exact ht
  unfold Chains at *
  acts a
  all_goals first
    | exact hc
    | exact (hg ‹_›).elim
    | exact (hd ‹_›).elim
    | grind [Input.ends, Input.drops]

theorem Decides.held_act (k : Decides i s h) (w : Within i s h)
    (more : i.goesOn = true → Turns s h ∧ Tracked s h ∧ Turns s' h') (a : Act i n m s h s' h') :
    ∀ x, h' = some x → NoBegin (brought s'.log) x.op ∨ (∃ q, i = .begin x.op q) ∨
      (i = .drop x.op ∨ i = .returned) ∨ AskedFor (brought s'.log) x.op (s'.Due i x) := by
  intro x hx
  have over : s.op ≠ .none ∨ s.samples ≠ [] ∨ s.pending ≠ [] → s.phase ≠ .over := fun h hp => by
    have := w.sound.phase
    rw [hp] at this
    simp [this.1.op, this.1.samples, this.1.pending] at h
  cases a
  case rest h1 _ =>
    subst hx
    have hi := h1 x rfl
    exact .inl ⟨i, by
      obtain ⟨es, hl, he⟩ := (Act.rest (i := i) (h := some x) ‹_› ‹_› ‹_› h1 ‹_›).returns
      rw [hl, brought_effects he]
      exact w.placed.own x.op (by rw [hi]; rfl), by rw [hi]; simp⟩
  case wake => exact k.held x hx
  case takeWait v rest _ hq _ _ _ =>
    cases hx
    exact .inl ⟨_, (w.placed.waits v (by simp [hq])).1, by simp⟩
  case next p rest hg hf hp hr =>
    cases hx
    obtain ⟨tu, -, tu'⟩ := more hg
    obtain ⟨h1, h2⟩ := w.came tu tu' hp hf hr.1 rfl (.inl (.inl ⟨_, rfl, rfl⟩))
    exact .inr (.inr (.inr ⟨p.request, w.placed.pending p (by simp [hp]),
      over (.inr (.inr (by simp [hp]))), .inr ⟨hg, hr.1, rfl, h2, .inr ⟨rfl, h1⟩⟩⟩))
  case chainEnded op cut ms _ hc ho hd =>
    cases hx
    by_cases hi : i.ends op
    · obtain ⟨q, h1, h2⟩ := k.op op (by rcases ho with h | h <;> simp [h, Op.ticket])
        (by rcases ho with h | h <;> simp [h]) hd
      refine .inr (.inr (.inr ⟨q, h1, over (.inl (by rcases ho with h | h <;> simp [h])),
        .inl ⟨hi, k.ended op hi (.inl ?_), h2, rfl⟩⟩))
      exact ho.imp (⟨_, ·⟩) fun h => .inl ⟨_, h⟩
    · refine .inr (.inr (.inl ?_))
      rcases hc with ⟨_, rfl, -⟩ | ⟨_, _, rfl, -⟩ | rfl
      · exact absurd rfl hi
      · exact absurd rfl hi
      · exact .inl rfl
  case takeSample y ms hi he _ hy =>
    cases hx
    obtain ⟨_, _, rfl⟩ := hi
    obtain ⟨q, h1, h2⟩ := k.samples y hy
    exact .inr (.inr (.inr ⟨q, h1, over (.inr (.inl (List.ne_nil_of_mem hy))),
      .inl ⟨rfl, k.ended y.op rfl (.inl (.inr (.inr ⟨y, hy, rfl, he⟩))), h2, rfl⟩⟩))
  case dropSample hi _ => cases hx; exact .inr (.inr (.inl hi))
  case dropTold hi _ => cases hx; exact .inr (.inr (.inl hi))
  case dropWaiting hi _ _ =>
    split at hx <;> cases hx
    exact .inr (.inr (.inl hi))
  case dropRunning hi _ _ => cases hx; exact .inr (.inr (.inl (.inl hi)))
  case dispatched op max hg ho hc hd hh =>
    cases hx
    obtain ⟨tu, tr, -⟩ := more hg
    obtain ⟨h1, h2⟩ := w.dispatched tu tr ho hd hc
    obtain ⟨q, h3, h4⟩ := k.op op (by simp [ho, Op.ticket]) (by simp [ho]) hd
    refine .inr (.inr (.inr ⟨q, h3, over (.inl (by simp [ho])),
      .inr ⟨hg, rfl, rfl, h2, .inl ⟨rfl, h4, h1.imp id fun h1 => ⟨h1, ?_⟩⟩⟩⟩))
    show s.failed = true ∨ s.stop ≠ none ∨ s.interrupt ≠ none
    cases hf : s.halted with
    | false =>
      rcases k.found op max ho hd with ⟨c, h⟩ | ⟨-, h⟩
      · exact absurd h (h1.2.1 c)
      · exact absurd (hh hf) h
    | true =>
      simp only [halted, hd, Bool.or_false, Bool.or_eq_true, Option.isSome_iff_ne_none] at hf
      rcases hf with (h | h) | h
      · exact .inl h
      · exact .inr (.inl h)
      · exact .inr (.inr h)
  case started op next _ hn _ hw =>
    cases hx
    refine .inl (w.placed.thens next (by simp [thens, hw]) op ?_).noBegin
    rcases hn with rfl | rfl <;> exact List.mem_singleton.mpr rfl
  all_goals cases hx

/-- After a failure the journal is given the finish and nothing else. -/
theorem _root_.Machine.Act.loses (a : Act i n m s h s' h') (d : i.fails = false → Drained s)
    (k : s.failed = true → ∀ w, s.writing = some w → w.next = .finished) :
    s'.failed = true → ∀ w, s'.writing = some w → w.next = .finished := by
  have d := fun hi hf => (d hi hf).1
  acts a
  all_goals first | exact k | grind [Input.fails]

theorem Decides.still_act (k : Decides i s h) (g : Sound s) (a : Act i n m s h s' h') :
    ∀ w, s'.writing = some w → w.next.isRecord = true → w.after.opened = s'.history.opened := by
  have k1 := k.still
  have k2 := g.records
  have k3 : ∀ w, s.writing = some w → s.phase = .new → False := fun w hw hp => by
    have := g.phase
    rw [hp] at this
    simpa [thens, hw] using this.2.1
  clear k g
  acts a
  case write hw hq ha =>
    intro w h1 h2
    cases h1
    obtain ⟨source, h3⟩ := k2 _ (by rw [hq]; exact List.mem_cons_self ..) h2
    simp only [afterAll, h3, List.map_cons, List.map_nil, St.all, St.next] at ha
    cases ha; rfl
  all_goals first | exact k1 | grind

theorem Decides.found_act (k : Decides i s h) (g : Sound s) (a : Act i n m s h s' h') :
    ∀ t max, s'.op = .dispatch t max → s'.dropped = false →
      (∃ call, .effect (.startCall t call) ∈ s'.log) ∨ s'.calls = [] ∧ s'.history.opened ≠ [] := by
  have k1 : ∀ t max, s.op = .dispatch t max → s.dropped = false →
      (∃ call, .effect (.startCall t call) ∈ s'.log) ∨ s.calls = [] ∧ s.history.opened ≠ [] := by
    obtain ⟨es, hl, -⟩ := a.returns
    exact fun t max h1 h2 => (k.found t max h1 h2).imp
      (fun ⟨c, h⟩ => ⟨c, hl ▸ List.mem_append_left _ h⟩) id
  have k2 := k.still
  have k6 : ∀ t max, s.op = .dispatch t max → s.phase = .running ∨ s.phase = .finishing :=
    fun t max h => g.phase_of (by simp [h])
  have k3 : ∀ t max, s.op = .dispatch t max → s.calls = [] → ∀ w, s.writing = some w →
      w.next.isRecord = true := fun t max ho hc w hw =>
    g.records_only (g.phase_of (by simp [ho])) (by simp [ho, ending]) hc _ (by simp [thens, hw])
  have k4 : s.op = .none → s.calls = [] := fun h => g.no_calls (by simp [h])
  have k5 : ∀ w, s.writing = some w → (∀ op r l, w.next = .done op r l → s.op = .writing op) ∧
      ∀ op, w.next = .reported op → s.op = .reporting op := fun w hw =>
    ⟨fun op r l h => g.done op r l (by simp [thens, hw, h]),
      fun op h => g.reported op (by simp [thens, hw, h])⟩
  clear k g
  intro t max ho hd
  acts a
  case startOne hop _ _ _ _ =>
    cases ho.symm.trans hop
    exact .inl ⟨_, List.mem_append_right _ (List.mem_singleton.mpr rfl)⟩
  all_goals first
    | exact k1 t max ho hd
    | grind [Free, Then.isRecord, lessWrite]
    | exact .inl ((k1 t max ho hd).resolve_right (by simp [*]))

theorem Decides.act (k : Decides i s h) (w : Within i s h) (w' : Within i s' h')
    (more : i.goesOn = true → Turns s h ∧ Tracked s h ∧ Turns s' h')
    (hi : i ≠ .deliver → ∃ past rest, s.log = past ++ .input i :: rest ∧ ∀ e ∈ rest, e.isEffect)
    (a : Act i n m s h s' h') : Decides i s' h' := by
  obtain ⟨es, hl, he⟩ := a.returns
  have hb : brought s'.log = brought s.log := by rw [hl]; exact funext (brought_effects he)
  have more' := fun h => And.intro (more h).1 (more h).2.1
  refine ⟨k.still_act w.sound a, k.found_act w.sound a, fun hf => ?_, ?_, hb ▸ k.op_act w.placed a,
    hb ▸ k.samples_act w.placed a, fun t ht hc => ?_, k.held_act w more a, k.last_act a,
    k.sampled_act w a, k.queue_act w more' a, k.writing_act w more' a, k.log_act w w' hi a⟩
  · rw [hl, failed_effects he] at hf
    exact (k.fallen hf).imp id (.imp a.fails (a.over w.sound))
  · exact a.loses w.drained k.lost
  · rw [hl]; exact (k.ended t ht (a.still_ends ht hc)).append he

end State
end Machine
