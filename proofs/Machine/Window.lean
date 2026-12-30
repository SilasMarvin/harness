import Machine.Ledger

/-!
# One interrupt at a time
-/

namespace Machine

open History

theorem Before.prefix {past log : List Event} (k : Before past log) : ∃ es, log = past ++ es := by
  rcases k with rfl | ⟨i, rest, rfl⟩
  · exact ⟨[], by simp⟩
  · exact ⟨_, rfl⟩

theorem Before.step {past log es : List Event} {i : Input} (he : ∀ e ∈ es, e.isEffect)
    (k : Before past (log ++ .input i :: es)) :
    past = log ++ .input i :: es ∨ Before past log := by
  rcases k with h | ⟨j, rest, h⟩
  · exact .inl h
  · right
    rcases State.split_append h with ⟨more, h1, -⟩ | ⟨mid, h1, h2⟩
    · exact .inr ⟨j, more, h1⟩
    · cases mid with
      | nil => exact .inl (by simpa using h1)
      | cons e mid =>
        have := he (.input j) (by rw [(List.cons.inj h2).2]; simp)
        simp [Event.isEffect] at this

/-- `b` is not accepted in the way of `a`, which was accepted after `first`. -/
def Allowed (first log : List Event) (a b : Nat) : Prop :=
  b = a ∨ Accepted first b ∨ ∃ delivery note,
    brought log b = some (.interruptDelivery b delivery note) ∧ Machine.taken first < delivery

theorem Allowed.append {first log : List Event} {a b : Nat} (k : Allowed first log a b)
    (es : List Event) : Allowed first (log ++ es) a b := by
  refine k.imp id (.imp id ?_)
  rintro ⟨d, note, h1, h2⟩
  exact ⟨d, note, by rw [brought_append, h1]; rfl, h2⟩

namespace State

variable {i j : Input} {n m : Nat} {s s' u : State} {h h' : Option Held}

/-- Nobody is to be told of the interrupt `a` any more. -/
structure Gone (a : Nat) (s : State) (h : Option Held) : Prop where
  marks : ∀ m ∈ s.marks, m.interrupt.op ≠ a
  interrupt : s.interrupt.map (·.op) ≠ some a
  waited : ¬ s.Waited h a

theorem Gone.act {a : Nat} (k : Gone a s h) (g : Sound s) (hi : i.isInterrupt = false)
    (x : Act i n m s h s' h') : Gone a s' h' := by
  obtain ⟨k1, k2, k3⟩ := k
  have h1 := g.sampling
  have h4 := g.samples
  have h5 : ∀ w, s.writing = some w → ∀ op r l, w.next = .done op r l → s.op = .writing op :=
    fun w hw op r l h => g.done op r l (by simp [thens, hw, h])
  have h6 : ∀ w, s.writing = some w → ∀ b, w.next = .reported b → s.op = .reporting b :=
    fun w hw b h => g.reported b (by simp [thens, hw, h])
  unfold Waited at k3
  acts x
  all_goals
    refine ⟨?_, ?_, ?_⟩ <;> (try unfold Waited) <;>
      try grind [isEngaged, canBeInterrupted, Pending.held, Then.isStart, Input.isInterrupt]

/-- Nobody is told of such an interrupt. -/
theorem Gone.told {a : Nat} (k : Gone a s h) (l : Linked i s h) (t : Tellings i s h s') :
    ToldOf s'.log a → ToldOf s.log a := by
  cases t with
  | none hl he => exact hl ▸ (told_other he).2 a
  | @late x b hx hb hg _ h1 h2 hs =>
    subst hs
    rintro ⟨past, op, rest, e, hw⟩
    rcases split_append (show s.log ++ [_] = _ from e) with ⟨more, h3, -⟩ | ⟨mid, rfl, h3⟩
    · exact ⟨past, op, more, h3, hw⟩
    · cases mid with
      | cons y mid => simp at h3
      | nil =>
        cases h3
        rw [List.append_nil] at hw
        have hc := (l.held hg x hx).1 b hb
        rcases hw.2 with hw | ⟨hw, -⟩
        · rcases (l.held hg x hx).2 ‹_› a hw with h4 | ⟨h4, -⟩
          · exact absurd (.inr (.inr ⟨x, hx, h4⟩)) k.waited
          · simp [h4] at hb
        · exact absurd hc (hw b)
  | @report b ho hl =>
    rw [hl]
    rintro ⟨past, op, rest, e, hw⟩
    rcases learns_report (fun t ht b hc => by
      have := (l.telling t ht b hc).symm.trans ho; simpa using this) past op rest e with
        ⟨more, h1⟩ | ⟨h1, -, h2⟩
    · exact ⟨past, op, more, h1, hw⟩
    · obtain rfl := h2 a hw
      exact absurd (.inr (.inl ⟨ho, List.ne_nil_of_mem h1⟩)) k.waited

/-- With what it brought, an accepted interrupt changes nothing for the others. -/
theorem Met.others (x : Met i s u) :
    (∃ es, u.log = s.log ++ es ∧ ∀ e ∈ es, e.isTold = false) ∧
      ∀ a, i.ticket ≠ some a → Gone a s none → Gone a u none := by
  cases x with
  | @told op r ht hr =>
    refine ⟨⟨_, rfl, ?_⟩, fun a _ k => ⟨k.marks, k.interrupt, k.waited⟩⟩
    rcases hr with rfl | ⟨_, rfl⟩ | rfl <;> simp [invalid, Event.isTold]
  | @noted op d note hi =>
    subst hi
    refine ⟨⟨[], by simp, by simp⟩, fun a ha k => ⟨fun m hm => ?_, k.interrupt, k.waited⟩⟩
    rcases List.mem_append.mp hm with hm | hm
    · exact k.marks m hm
    · simp only [List.mem_singleton] at hm
      subst hm
      simpa [Input.ticket] using ha
  | @accepted op note hi =>
    have ea := abort_alike (s := { s with interrupt := some ⟨op, note⟩ }) .cancelled
    obtain ⟨es, hl, he⟩ := hit_log { s with interrupt := some ⟨op, note⟩ }
    obtain ⟨es', hl', he'⟩ := ea.log
    refine ⟨⟨es ++ es', by rw [hl', hl, List.append_assoc], fun e hm => ?_⟩, fun a ha k => ?_⟩
    · rcases List.mem_append.mp hm with hm | hm
      · obtain ⟨_, -, rfl⟩ := he e hm; rfl
      · exact (he' e hm).1
    have hop : op ≠ a := by
      rcases hi with ⟨rfl, -⟩ | ⟨_, rfl, -⟩ <;> simpa [Input.ticket] using ha
    refine ⟨?_, ?_, ?_⟩
    · simpa [abort, abortCalls_eq, abortSamples, abortOp, sayAll] using k.marks
    · simpa [abort, abortCalls_eq, abortSamples, abortOp, sayAll] using hop
    · intro hw
      unfold Waited at hw
      rw [ea.samples, ea.op, ea.telling] at hw
      refine k.waited ?_
      rcases hw with ⟨y, hy, h1, h2⟩ | ⟨h1, h2⟩ | ⟨_, ⟨⟩, _⟩
      · simp only [abortSamples, abortOp, sayAll] at hy
        obtain ⟨z, hz, rfl⟩ := List.mem_map.mp hy
        split at h2
        · simp at h2; exact absurd h2 hop
        · rw [ite_eq_right ‹_›] at h1; exact .inl ⟨z, hz, h1, h2⟩
      · refine .inr (.inl ⟨?_, h2⟩)
        simp only [abortSamples, abortOp, sayAll] at h1
        cases ho : s.op <;> simp_all

theorem Gone.step {a : Nat} (q : Gone a s none) (k : Ledger .deliver s none) (g : Good s)
    (c : i.Counted) (ha : a ≤ s.ticket) :
    Gone a (s.step i) none ∧ (ToldOf (s.step i).log a → ToldOf s.log a) := by
  rcases step_eq s i with ⟨-, h⟩ | ⟨hs, h⟩ <;> rw [h]
  · exact ⟨⟨q.marks, q.interrupt, q.waited⟩, alike_refused.toldOf.mp⟩
  have qa : Gone a (s.arrive i) none := ⟨q.marks, q.interrupt, q.waited⟩
  have ta := (alike_arrive hs).toldOf (a := a)
  have qt : Gone a ((s.arrive i).take i) none ∧
      (ToldOf ((s.arrive i).take i).log a → ToldOf s.log a) := by
    by_cases hi : i.isInterrupt = true
    · obtain ⟨⟨es, hl, he⟩, h2⟩ := (take_met (s.arrive i) hi).others
      refine ⟨h2 a (fun ht => ?_) qa, fun h => ta.mp ((told_other he).2 a (hl ▸ h))⟩
      have := Stale.newer hs ht
      omega
    simp only [Bool.not_eq_true] at hi
    have ka := k.arrive g hs hi
    have qh : Gone a (s.arrive i) i.held := by
      refine ⟨q.marks, q.interrupt, fun h => q.waited (h.imp id (.imp id ?_))⟩
      rintro ⟨x, hx, hb⟩
      cases i <;> cases hx <;> cases hb
    refine (g.take_ind (P := fun t h => Ledger i t h ∧ Gone a t h ∧
      (ToldOf t.log a → ToldOf s.log a)) c hs (fun _ => ⟨ka, qh, ta.mp⟩) ?_ ?_).2
    · intro d w n m t h hd _ x _
      subst hd
      have gs : Sound (s.arrive (.written d)) := g.sound.arrive _ _
      exact ⟨ka.act gs (g.apart.arrive _ (Stale.grows hs)) hi x, qh.act gs hi x,
        fun h => ta.mp (qh.told ka.linked (x.tellings gs ka.numbered.due) h)⟩
    · rintro n m t t' h h' g - ⟨p1, p2, p3⟩ x
      exact ⟨p1.act g.sound g.apart hi x, p2.act g.sound hi x,
        fun h => p3 (p2.told p1.linked (x.tellings g.sound p1.numbered.due) h)⟩
  exact ((g.take c hs).settle_held (P := fun t h => Ledger .deliver t h ∧ Gone a t h ∧
    (ToldOf t.log a → ToldOf s.log a)) ⟨k.take g c hs, qt⟩ fun g p x =>
      ⟨p.1.act g.sound g.apart rfl x, p.2.1.act g.sound rfl x,
        fun h => p.2.2 (p.2.1.told p.1.linked (x.tellings g.sound p.1.numbered.due) h)⟩).2

/-- A step logs its input and then only effects. -/
theorem Good.logs (g : Good s) (c : i.Counted) :
    ∃ es, (s.step i).log = s.log ++ .input i :: es ∧ ∀ e ∈ es, e.isEffect := by
  rcases step_eq s i with ⟨-, h⟩ | ⟨hs, h⟩ <;> rw [h]
  · exact ⟨[.effect (.refused .usedTicket)], List.append_assoc .., by simp [Event.isEffect]⟩
  · obtain ⟨n1, m1, a1⟩ := take_acts g hs
    obtain ⟨es1, h1, e1, -⟩ := a1.chains
    obtain ⟨es2, h2, e2, -⟩ := (walk_settle (g.take c hs)).chains
    exact ⟨es1 ++ es2, by rw [h2, h1, State.arrive]; simp, fun e he =>
      (List.mem_append.mp he).elim (e1 e) (e2 e)⟩

theorem Answers.dated (k : Answers s h) {t : Nat} (ht : t ∈ admitted s.log) : t ≤ s.ticket := by
  rw [k.ticket]; exact (admitted_distinct s.log).2 t ht

theorem _root_.Machine.brought_admitted {log : List Event} {t : Nat} (h : t ∈ admitted log) :
    ∃ x, brought log t = some x := by
  induction log using snoc_induction with
  | nil => simp [admitted] at h
  | snoc log e ih =>
    rw [brought_append]
    rw [admitted_snoc] at h
    by_cases hm : t ∈ admitted log
    · obtain ⟨x, hx⟩ := ih hm
      exact ⟨x, by rw [hx]; rfl⟩
    cases e with
    | effect e => exact absurd h hm
    | input i =>
      have : i.ticket = some t := by
        cases ht : i.ticket with
        | none => simp only [ht] at h; exact absurd h hm
        | some op =>
          simp only [ht] at h
          split at h
          · rcases List.mem_append.mp h with h | h
            · exact absurd h hm
            · rw [List.mem_singleton.mp h]
          · exact absurd h hm
      cases h : brought log t with
      | some x => exact ⟨x, rfl⟩
      | none => exact ⟨i, by simp [brought, this]⟩

theorem _root_.Machine.admitted_append {log : List Event} {t : Nat} (h : t ∈ admitted log)
    (es : List Event) : t ∈ admitted (log ++ es) := by
  induction es generalizing log with
  | nil => simpa using h
  | cons e es ih =>
    rw [List.append_cons]
    refine ih ?_
    rw [admitted_snoc]
    repeat' split
    all_goals first | exact h | exact List.mem_append_left _ h

/-- An interrupt that a step makes an accepted one is what it brought, or its delivery was taken
just now. -/
theorem Ledger.newer (k : Ledger .deliver s none) (g : Good s) (c : i.Counted) {b : Nat}
    (hb : Accepted (s.step i).log b) : Accepted s.log b ∨
      (¬ s.Stale i ∧ brought (s.step i).log b = some i ∧ i.isInterrupt = true) ∨ ∃ d note,
        brought (s.step i).log b = some (.interruptDelivery b d note) ∧
          Machine.taken s.log < d := by
  obtain ⟨es, hl, he⟩ := g.logs c
  have hbr : brought (s.step i).log b = (brought s.log b).or (brought [.input i] b) := by
    rw [hl, List.append_cons, brought_effects he, brought_append]
  obtain ⟨h1, h2, h3⟩ := hb
  by_cases hm : b ∈ admitted s.log
  · have hr : b ∉ replies s.log := fun h => h2 (by
      rw [hl, replies_append]; exact List.mem_append_left _ h)
    obtain ⟨x, hx⟩ := brought_admitted hm
    rw [hbr, hx, Option.some_or] at h3 ⊢
    rcases h3 with ⟨note, h3⟩ | ⟨d, note, h3, -⟩
    · exact .inl ⟨hm, hr, .inl ⟨note, hx.trans h3⟩⟩
    · by_cases hd : d ≤ Machine.taken s.log
      · exact .inl ⟨hm, hr, .inr ⟨d, note, hx.trans h3, hd⟩⟩
      · exact .inr (.inr ⟨d, note, h3, by omega⟩)
  · right; left
    rw [hl, List.append_cons, admitted_effects he, admitted_snoc] at h1
    cases ht : i.ticket with
    | none => simp only [ht] at h1; exact absurd h1 hm
    | some op =>
      simp only [ht] at h1
      split at h1
      · rcases List.mem_append.mp h1 with h1 | h1
        · exact absurd h1 hm
        obtain rfl := List.mem_singleton.mp h1
        have hn : s.ticket < b := by rwa [k.answers.ticket]
        refine ⟨?_, ?_⟩
        · rintro ⟨op, h4, h5⟩
          rw [ht] at h4
          cases h4
          omega
        have h4 : brought s.log b = none := brought_none fun j hj h => by
          have := k.posted.dated j hj b h
          omega
        have h5 : brought [.input i] b = some i := by simp [brought, ht]
        rw [hbr, h4, h5] at h3 ⊢
        refine ⟨rfl, ?_⟩
        rcases h3 with ⟨_, h3⟩ | ⟨_, _, h3, -⟩ <;> cases h3 <;> rfl
      · exact absurd h1 hm

/-- What was taken when the interrupt `a` was accepted counts as served once its report is
queued. -/
structure Serves (a N : Nat) (s : State) : Prop where
  marks : ∀ m ∈ s.marks, m.interrupt.op ≠ a
  taken : N ≤ s.taken
  served : a ∈ s.untold → N ≤ s.served

theorem Serves.act {a N : Nat} (k : Serves a N s) (hi : i.isInterrupt = false)
    (x : Act i n m s h s' h') :
    Serves a N s' := by
  obtain ⟨k1, k2, k3⟩ := k
  acts x
  all_goals
    refine ⟨?_, ?_, ?_⟩ <;>
      first | exact k1 | exact k2 | exact k3 | grind [St.without, Input.isInterrupt]

theorem Serves.take {a N : Nat} (k : Serves a N s) (g : Good s) (c : i.Counted)
    (hs : ¬ s.Stale i) (ha : a ≤ s.ticket) : Serves a N ((s.arrive i).take i) := by
  have ka : Serves a N (s.arrive i) := ⟨k.marks, k.taken, k.served⟩
  by_cases hi : i.isInterrupt = true
  · have hne : i.ticket ≠ some a := fun ht => by
      have := Stale.newer hs ht
      omega
    have hm := take_met (s.arrive i) hi
    generalize (s.arrive i).take i = u at hm
    cases hm with
    | told => exact ⟨ka.marks, ka.taken, ka.served⟩
    | @noted op d note hi =>
      subst hi
      refine ⟨fun m hm => ?_, ka.taken, ka.served⟩
      rcases List.mem_append.mp hm with hm | hm
      · exact ka.marks m hm
      · simp only [List.mem_singleton] at hm
        subst hm
        simpa [Input.ticket] using hne
    | accepted =>
      constructor <;> simp only [abort, abortCalls_eq, abortSamples, abortOp, sayAll]
      · exact ka.marks
      · exact ka.taken
      · exact ka.served
  · simp only [Bool.not_eq_true] at hi
    refine g.take_ind (P := fun t _ => Serves a N t) c hs (fun _ => ka) ?_
      fun _ _ p x => p.act hi x
    intro d w n m t h hd _ x _
    subst hd
    exact ka.act hi x

theorem Serves.step {a N : Nat} (k : Serves a N s) (g : Good s) (c : i.Counted)
    (ha : a ≤ s.ticket) : Serves a N (s.step i) := by
  rcases step_eq s i with ⟨-, h⟩ | ⟨hs, h⟩ <;> rw [h]
  · exact ⟨k.marks, k.taken, k.served⟩
  · exact (g.take c hs).settle_ind (k.take g c hs ha) fun _ p x => p.act rfl x

/-- A newer interrupt is refused as long as somebody is to be told of `a`, unless it is of a
delivery that was taken after. -/
theorem Ledger.refuses (k : Ledger .deliver s none) (g : Good s) (c : i.Counted)
    (hs : ¬ s.Stale i) (hi : i.isInterrupt = true) {a b N : Nat} (v : Serves a N s)
    (ht : i.ticket = some b) (hb : Accepted (s.step i).log b) (ha : ¬ ToldOf s.log a) :
    Gone a s none ∨ ∃ d note, i = .interruptDelivery b d note ∧ N < d := by
  rcases step_eq s i with ⟨h, -⟩ | ⟨-, h⟩
  · exact absurd h hs
  rw [h] at hb
  obtain ⟨n1, m1, x⟩ : ∃ n m, Acts .deliver n m ((s.arrive i).take i) none
    ((s.arrive i).take i).settle none := ⟨_, _, walk_settle (g.take c hs)⟩
  obtain ⟨es, hl, -, -⟩ := x.chains
  have hr : b ∉ replies ((s.arrive i).take i).log := fun h => hb.unanswered (by
    rw [hl, replies_append]; exact List.mem_append_left _ h)
  have hm := take_met (s.arrive i) hi
  generalize (s.arrive i).take i = u at hm hr
  have hN : N ≤ s.taken := v.taken
  have hS := v.served
  have key : s.interrupt = none → s.canBeInterrupted = true →
      Gone a s none ∨ a ∈ s.untold := by
    intro h0 hc
    by_cases hw : s.Waited none a
    · have hg : s.Goes := by
        unfold canBeInterrupted at hc; constructor <;> simp_all
      rcases k.spread.untold hg a hw with h | h | h
      · exact .inr h
      · simp [h0] at h
      · exact absurd h ha
    · exact .inl ⟨v.marks, by simp [h0], hw⟩
  cases hm with
  | @told op r ht' hr' =>
    rw [ht] at ht'
    cases ht'
    simp [tell, say, replies] at hr
  | @noted op d note hi' hd =>
    subst hi'
    cases ht
    exact .inr ⟨d, note, rfl, Nat.lt_of_le_of_lt hN hd⟩
  | @accepted op note hi' h0 hc =>
    rcases hi' with ⟨rfl, hu⟩ | ⟨d, rfl, -, hd⟩
    · refine .inl ((key h0 hc).resolve_right fun h => ?_)
      have hu : s.untold = [] := hu
      simp [hu] at h
    · cases ht
      exact (key h0 hc).imp id fun h => ⟨d, note, rfl, Nat.lt_of_le_of_lt (hS h) hd⟩

/-- `a` is an interrupt that needs no more to be accepted. -/
def Acceptable (log : List Event) (a : Nat) : Prop :=
  a ∈ admitted log ∧ ((∃ note, brought log a = some (.interrupt a note)) ∨
    ∃ delivery note, brought log a = some (.interruptDelivery a delivery note) ∧
      delivery ≤ Machine.taken log)

theorem _root_.Machine.Accepted.acceptable {log : List Event} {a : Nat} (k : Accepted log a) :
    Acceptable log a := ⟨k.taken, k.interrupt⟩

theorem Acceptable.effects {log es : List Event} {a : Nat} (k : Acceptable log a)
    (he : ∀ e ∈ es, e.isEffect) : Acceptable (log ++ es) a := by
  obtain ⟨h1, h2⟩ := k
  refine ⟨by rwa [admitted_effects he], ?_⟩
  rw [brought_effects he, taken_append]
  exact h2.imp id fun ⟨d, note, h3, h4⟩ => ⟨d, note, h3, by omega⟩

/-- The interrupts that the state knows of were accepted. -/
def Vouched (s : State) : Prop :=
  ∀ a, s.interrupt.map (·.op) = some a ∨ a ∈ s.untold ∨ .reported a ∈ s.thens →
    Acceptable s.log a

theorem Vouched.act (k : Vouched s) (w : Answers s h) (p : Posted i s h) (d : Numbered s)
    (x : Act i n m s h s' h') (hi : i.isInterrupt = false) : Vouched s' := by
  obtain ⟨es, hl, he, -⟩ := x.chains
  have key : ∀ a, s'.interrupt.map (·.op) = some a ∨ a ∈ s'.untold ∨ .reported a ∈ s'.thens →
      (s.interrupt.map (·.op) = some a ∨ a ∈ s.untold ∨ .reported a ∈ s.thens) ∨
        ∃ m ∈ s.marks, m.interrupt.op = a ∧ m.delivery = s.taken := by
    clear hl he k w p d es
    acts x
    all_goals first | exact fun a h => .inl h | grind [St.without, Input.isInterrupt]
  intro a ha
  rw [hl]
  rcases key a ha with h | ⟨m, hm, rfl, hd⟩
  · exact (k a h).effects he
  · refine Acceptable.effects ⟨(w.owes ?_).1, .inr ⟨_, _, p.marks m hm, ?_⟩⟩ he
    · simp only [owed, List.mem_append, List.mem_map]
      exact .inl (.inr ⟨m, hm, rfl⟩)
    · rw [hd, d.taken]

/-- As long as somebody is to be told of an accepted interrupt, no second one is accepted. -/
structure Exclusive (s : State) : Prop where
  known : Vouched s
  serves : ∀ first a, Before first s.log → NewlyAccepted first a →
    Serves a (Machine.taken first) s
  lone : ∀ (first more : List Event) (a b : Nat),
    Before (first ++ more) s.log → Before first s.log →
    NewlyAccepted first a → Accepted (first ++ more) b →
      Allowed first s.log a b ∨ ToldOf (first ++ more) a ∨ Gone a s none ∧ ¬ ToldOf s.log a

/-- The step that takes a delivery ends no work. -/
theorem takeDelivery_untold (op : Nat) : (s.takeDelivery op).untold = s.untold := by
  have h : ∀ (ms : List Mark) (t : State), (ms.foldl takeMark t).untold = t.untold := by
    intro ms
    induction ms with
    | nil => simp
    | cons m ms ih =>
      intro t
      rw [List.foldl_cons, ih]
      unfold takeMark interruptWork
      split
      · split
        · rfl
        · simp [abort, abortCalls_eq, abortSamples, abortOp, sayAll]
      · rfl
  exact h _ _

/-- The report of an interrupt ends all work until then. -/
def Reaped (a : Nat) (s : State) : Prop := a ∈ s.untold → s.taken ≤ s.served

theorem Reaped.act {a : Nat} (k : Reaped a s) (x : Act i n m s h s' h')
    (hi : ∀ op, i ≠ .receive op .take) : Reaped a s' := by
  unfold Reaped at *
  acts x
  all_goals first | exact k | grind [St.without]

theorem Reaped.step {a : Nat} (ha : a ∉ s.untold) (g : Good s) (c : i.Counted) :
    Reaped a (s.step i) := by
  rcases step_eq s i with ⟨-, h⟩ | ⟨hs, h⟩ <;> rw [h]
  · exact fun h => absurd h ha
  refine (g.take c hs).settle_ind ?_ fun _ p x => p.act x (by simp)
  by_cases hi : ∃ op, i = .receive op .take
  · obtain ⟨op, rfl⟩ := hi
    intro h
    refine absurd ?_ ha
    simp only [State.take, receive] at h
    split at h
    · exact h
    rw [ite_eq_right (by simp), receiveQueued] at h
    split at h
    · rwa [ite_eq_left rfl, takeDelivery_untold] at h
    · split at h
      · exact h
      · exact h
  · have hi : ∀ op, i ≠ .receive op .take := fun op h => hi ⟨op, h⟩
    refine g.take_ind (P := fun t _ => Reaped a t) c hs (fun _ h => absurd h ha) ?_
      fun _ _ p x => p.act x hi
    intro d w n m t h hd _ x _
    subst hd
    exact Reaped.act (s := s.arrive _) (fun h => absurd h ha) x hi

theorem Acceptable.input {log : List Event} {a : Nat} (k : Acceptable log a) (i : Input) :
    Acceptable (log ++ [.input i]) a := by
  obtain ⟨h1, h2⟩ := k
  refine ⟨admitted_append h1 _, ?_⟩
  obtain ⟨x, hx⟩ := brought_admitted h1
  rw [brought_append, hx, taken_append]
  rw [hx] at h2
  exact h2.imp id fun ⟨d, note, h3, h4⟩ => ⟨d, note, h3, by omega⟩

theorem Vouched.take (k : Vouched s) (l : Ledger .deliver s none) (g : Good s) (c : i.Counted)
    (hs : ¬ s.Stale i) : Vouched ((s.arrive i).take i) := by
  have ka : Vouched (s.arrive i) := fun a h => (k a h).input i
  have ht := l.take g c hs
  by_cases hi : i.isInterrupt = true
  · have hm := take_met (s.arrive i) hi
    have hb := fun t => l.posted.brings (i := i) hs (t := t)
    generalize (s.arrive i).take i = u at hm ht
    cases hm with
    | told => exact fun a h => (ka a h).effects (es := [_]) (by simp [Event.isEffect])
    | noted => exact ka
    | @accepted op note hi' h0 =>
      have hu : ∃ es, ((({ s.arrive i with interrupt := some ⟨op, note⟩ } : State).abort
          .cancelled).log = (s.arrive i).log ++ es) ∧ ∀ e ∈ es, e.isEffect := by
        simp only [abort, abortSamples, abortOp, abortCalls_eq, sayAll, List.append_assoc]
        refine ⟨_, rfl, ?_⟩
        grind [Event.isEffect]
      obtain ⟨es, hu, hes⟩ := hu
      have ho := ht.answers.owes (t := op) (by
        simp [owed, abort, abortSamples, abortOp, abortCalls_eq, sayAll])
      intro a h
      have h : op = a ∨ a ∈ s.untold ∨ .reported a ∈ s.thens := by
        simpa [abort, abortSamples, abortOp, abortCalls_eq, sayAll, State.arrive, thens] using h
      rcases h with rfl | h
      · refine ⟨ho.1, ?_⟩
        rw [hu, brought_effects hes, taken_append]
        rcases hi' with ⟨rfl, -⟩ | ⟨d, rfl, h3, -⟩
        · exact .inl ⟨note, hb _ rfl⟩
        · refine .inr ⟨d, note, hb _ rfl, ?_⟩
          have h3 : d ≤ s.taken := h3
          have : Machine.taken (s.arrive (.interruptDelivery op d note)).log =
            Machine.taken s.log := by simp [State.arrive, Machine.taken]
          have := l.numbered.taken
          omega
      · exact hu ▸ (ka a (.inr h)).effects hes
  · simp only [Bool.not_eq_true] at hi
    have la := l.arrive g hs hi
    refine (g.take_ind (P := fun t h => Ledger i t h ∧ Vouched t) c hs (fun _ => ⟨la, ka⟩) ?_
      fun g _ p x => ⟨p.1.act g.sound g.apart hi x, p.2.act p.1.answers p.1.posted p.1.numbered x
        hi⟩).2
    intro d w n m t h hd _ x _
    subst hd
    exact ⟨la.act (g.sound.arrive _ _) (g.apart.arrive _ (Stale.grows hs)) hi x,
      ka.act la.answers la.posted la.numbered x hi⟩

theorem Vouched.step (k : Vouched s) (l : Ledger .deliver s none) (g : Good s) (c : i.Counted) :
    Vouched (s.step i) := by
  rcases step_eq s i with ⟨-, h⟩ | ⟨hs, h⟩ <;> rw [h]
  · exact fun a h => ((k a h).input i).effects (es := [_]) (by simp [Event.isEffect])
  exact ((g.take c hs).settle_held (P := fun t h => Ledger .deliver t h ∧ Vouched t)
    ⟨l.take g c hs, k.take l g c hs⟩ fun g p x =>
      ⟨p.1.act g.sound g.apart rfl x, p.2.act p.1.answers p.1.posted p.1.numbered x rfl⟩).2

theorem Exclusive.step (x : Exclusive s) (k : Ledger .deliver s none) (g : Good s)
    (c : i.Counted) : Exclusive (s.step i) := by
  have k' := k.step g c
  obtain ⟨es, hl, he⟩ := g.logs c
  have v : Vouched (s.step i) := x.known.step k g c
  have hb : Before s.log (s.step i).log := .inr ⟨i, es, hl⟩
  have up : ∀ {a}, ToldOf s.log a → ToldOf (s.step i).log a := fun h => hl ▸ h.append _
  have old : ∀ {first a}, Before first s.log → NewlyAccepted first a → a ≤ s.ticket := by
    intro first a hf ha
    obtain ⟨more, h⟩ := hf.prefix
    exact k.answers.dated (h ▸ admitted_append ha.1.taken more)
  refine ⟨v, fun first a hf ha => ?_, fun first more a b hp hf ha hab => ?_⟩
  · rcases (hl ▸ hf).step he with h | h
    · rw [← hl] at h
      subst h
      have hn : a ∉ s.untold := fun h => by
        have h1 := x.known a (.inr (.inl h))
        refine ha.2 _ _ _ hl ⟨h1.1, fun h2 => ha.1.unanswered ?_, h1.2⟩
        rw [hl, replies_append]
        exact List.mem_append_left _ h2
      refine ⟨fun m hm h => ?_, Nat.le_of_eq k'.numbered.taken.symm, fun h => ?_⟩
      · have h1 := k'.posted.marks m hm
        have h2 := (k'.posted.ahead m hm).resolve_right (by simp)
        have h3 := ha.1.interrupt
        rw [← h, h1, ← k'.numbered.taken] at h3
        rcases h3 with ⟨_, h3⟩ | ⟨d, _, h3, h4⟩
        · cases h3
        · cases h3
          omega
      · rw [← k'.numbered.taken]
        exact Reaped.step hn g c h
    · exact (x.serves first a h ha).step g c (old h ha)
  · rcases (hl ▸ hf).step he with h | h
    · rw [← hl] at h
      subst h
      have : more = [] := by
        obtain ⟨es, h⟩ := hp.prefix
        exact (by simpa using congrArg List.length h : more = [] ∧ es = []).1
      rw [this, List.append_nil] at hab
      exact .inl (.inr (.inl hab))
    have hd := old h ha
    rcases (hl ▸ hp).step he with h1 | h1
    · rw [← hl] at h1
      rw [h1] at hab ⊢
      by_cases ht : ToldOf s.log a
      · exact .inr (.inl (up ht))
      have gone : Gone a s none → Allowed first (s.step i).log a b ∨ ToldOf (s.step i).log a ∨
          Gone a (s.step i) none ∧ ¬ ToldOf (s.step i).log a := fun q => by
        obtain ⟨h2, h3⟩ := q.step k g c hd
        exact .inr (.inr ⟨h2, fun h => ht (h3 h)⟩)
      rcases k.newer g c hab with h2 | ⟨h2, h3, h4⟩ | ⟨d, note, h2, h3⟩
      · obtain ⟨m, h4⟩ := h.prefix
        rcases x.lone first m a b (h4 ▸ .inl rfl) h ha (h4 ▸ h2) with h5 | h5 | ⟨h5, -⟩
        · exact .inl (hl ▸ h5.append _)
        · exact absurd (h4 ▸ h5) ht
        · exact gone h5
      · rcases k.refuses g c h2 h4 (x.serves first a h ha) (brought_mem h3).2 hab ht
          with h5 | ⟨d, note, h5, h6⟩
        · exact gone h5
        · exact .inl (.inr (.inr ⟨d, note, h5 ▸ h3, h6⟩))
      · refine .inl (.inr (.inr ⟨d, note, h2, Nat.lt_of_le_of_lt ?_ h3⟩))
        rw [← k.numbered.taken]
        exact (x.serves first a h ha).taken
    · rcases x.lone first more a b h1 h ha hab with h2 | h2 | ⟨h2, h3⟩
      · exact .inl (hl ▸ h2.append _)
      · exact .inr (.inl h2)
      · obtain ⟨h4, h5⟩ := h2.step k g c hd
        exact .inr (.inr ⟨h4, fun h => h3 (h5 h)⟩)

theorem Exclusive.new (keepParked : Bool) : Exclusive (.new keepParked) := by
  have none : ∀ {first a}, Before first (State.new keepParked).log → ¬ NewlyAccepted first a := by
    intro first a hf ha
    obtain ⟨es, h⟩ := hf.prefix
    obtain rfl : first = [] := (List.append_eq_nil_iff.mp h.symm).1
    simpa [admitted] using ha.1.taken
  exact ⟨fun a h => by simp [State.new, thens] at h, fun _ _ hf ha => absurd ha (none hf),
    fun _ _ _ _ _ hf ha => absurd ha (none hf)⟩

/-- What every step keeps of what the state and the log say of interrupts. -/
structure Interrupting (s : State) : Prop where
  ledger : Ledger .deliver s none
  exclusive : Exclusive s

theorem Interrupting.new (keepParked : Bool) : Interrupting (.new keepParked) :=
  ⟨.new _, .new _⟩

theorem Interrupting.step (k : Interrupting s) (g : Good s) (c : i.Counted) :
    Interrupting (s.step i) :=
  ⟨k.ledger.step g c, k.exclusive.step k.ledger g c⟩

/-- An accepted interrupt is pending or being reported, so it halts the work it found. -/
theorem Interrupting.halting (k : Interrupting s) (g : Good s) {a : Nat} (h : Accepted s.log a) :
    s.Halting := by
  rcases k.ledger.posted.accepted k.ledger.answers k.ledger.numbered.taken h with h | h
  · refine .inr (.inr (.inl ?_))
    cases hi : s.interrupt <;> simp [hi] at h ⊢
  · exact .inr (.inr (.inr ⟨a, g.sound.reported a h⟩))

end State
end Machine
