import Machine.Carried
import Machine.Sequence

/-!
# Why the calls of a dropped operation are answered before the next one begins
-/

namespace Machine

open History

namespace State

variable {i : Input} {n m c op : Nat} {s s' t u : State} {h h' : Option Held} {p : Pending}

/-! ### What is in flight -/

/-- Beside no operation what is in flight, and what waits, are records. -/
theorem Aloft.records (k : Aloft s) (g : Sound s) (ho : s.op = .none)
    (hp : s.phase = .running ∨ s.phase = .finishing) :
    ∀ e ∈ (book s.log).flight.getD [] ++ s.queue.flatMap Write.entries, e = .record := by
  have hr := g.records_only hp (by simp [ho, ending]) (g.no_calls (by simp [ho]))
  intro e he
  rcases List.mem_append.mp he with he | he
  · cases hf : (book s.log).flight with
    | none => simp [hf] at he
    | some es =>
      obtain ⟨w, h1, h2⟩ := k es hf
      have h3 := hr w.next (by simp [thens, h1])
      rw [hf] at he
      cases hn : w.next <;> simp [hn, Then.isRecord] at h3 <;> simp only [hn, Shape] at h2 <;>
        simpa [h2] using he
  · obtain ⟨w, hw, he⟩ := List.mem_flatMap.mp he
    obtain ⟨source, h1⟩ := g.records w hw
      (hr w.next (by simp only [thens]; exact List.mem_append_right _ (List.mem_map_of_mem hw)))
    simpa [Write.entries, h1] using he

/-- An answer is no record: once only records are to come, it is durable. -/
theorem Aloft.landed (k : Aloft s) (g : Sound s) (ho : s.op = .none)
    (hp : s.phase = .running ∨ s.phase = .finishing) {before : List Entry}
    (ha : AnsweredSince before c s.coming) : AnsweredSince before c (Machine.durable s.log) := by
  have hr := k.records g ho hp
  have no : ∀ e ∈ (book s.log).flight.getD [] ++ s.queue.flatMap Write.entries,
      ¬ e.answers c := fun e he h => by simp [hr e he, Entry.answers] at h
  obtain ⟨since, h1, e, he, h2⟩ := ha
  rw [coming, List.append_assoc] at h1
  rcases List.append_eq_append_iff.mp h1 with ⟨more, -, h3⟩ | ⟨more, h3, h4⟩
  · exact absurd h2 (no e (h3 ▸ List.mem_append_right _ he))
  · rw [h4] at he
    rcases List.mem_append.mp he with he | he
    · exact ⟨more, h3, e, he, h2⟩
    · exact absurd h2 (no e he)

/-! ### Operations that come after another -/

/-- `Q` holds of the log from the time an operation asked for after `op` shows that it has begun. -/
structure Late (Q : List Event → Prop) (op : Nat) (s : State) (h : Option Held) : Prop where
  live : ∀ t, op < t → IsOperation s.log t → s.Live h t → Q s.log
  log : ∀ past e rest, s.log = past ++ e :: rest → ∀ t, op < t → IsOperation s.log t →
    e.Begins t → Q past

/-- No operation asked for after `op` has begun. -/
def First (op : Nat) (s : State) (h : Option Held) : Prop :=
  ∀ t, op < t → IsOperation s.log t → ¬ s.Live h t

theorem First.late (k : First op s h) (Q : List Event → Prop) : Late Q op s h :=
  ⟨fun t h1 h2 h3 => absurd h3 (k t h1 h2), fun past e rest hs t h1 h2 h3 =>
    absurd (.inl ⟨e, by simp [hs], h3⟩) (k t h1 h2)⟩

theorem First.move (k : First op s h) (m : Moves s h s' h') : First op s' h' := by
  obtain ⟨es, hl, he, -⟩ := m.log
  intro t h1 h2 h3
  rw [hl, isOperation_effects he] at h2
  exact (m.live t h3).elim (k t h1 h2) h2.begins

/-- `Q` stays true while nothing is said of `op`. -/
def Lasts (Q : List Event → Prop) (op : Nat) : Prop :=
  ∀ log es, (∀ e ∈ es, ¬ e.IsOf op) → Q log → Q (log ++ es)

/-- The operation runs beside no other. -/
def Alone (log : List Event) (op : Nat) : Prop :=
  ∃ request, Operation log op request ∧ request ≠ .sample

theorem Alone.append {log : List Event} (k : Alone log op) (es : List Event) :
    Alone (log ++ es) op := k.imp fun _ h => ⟨h.1.append es, h.2⟩

theorem Alone.over {log past : List Event} {t : Nat} (k : Alone log op) :
    ¬ Beneath log past op t := by
  obtain ⟨r, h1, h2⟩ := k
  rintro ⟨h3, -⟩
  have := h1.1.symm.trans h3.1
  simp only [Option.some.injEq, Input.begin.injEq, true_and] at this
  exact h2 this

theorem Late.move {Q : List Event → Prop} (k : Late Q op s h) (hQ : Lasts Q op) (o : Turns s h)
    (al : Alone s.log op) (m : Moves s h s' h') : Late Q op s' h' := by
  obtain ⟨es, hl, he, hw⟩ := m.log
  have quiet : ∀ {t}, op < t → IsOperation s.log t → s.Live h t → ∀ x ∈ es, ¬ x.IsOf op := by
    intro t h1 h2 h3 x hx hi
    have ha : IsOperation s.log op := al.imp fun _ h => h.1
    have h4 := ((o.order t h2 h3.underway op h1 ha).resolve_right al.over).2
    rcases (hw x hx _).2 hi with h5 | h5 | h5 | h5
    · exact h4 h5
    · exact ha.begins h5
    · have := o.ahead _ h2 h3.underway _ h5; omega
    · have := o.dated _ h3.underway; omega
  constructor
  · intro t h1 h2 h3
    rw [hl, isOperation_effects he] at h2
    have h4 := (m.live t h3).resolve_right h2.begins
    rw [hl]
    exact hQ _ _ (quiet h1 h2 h4) (k.live t h1 h2 h4)
  · intro past e rest hs t h1 h2 h3
    rw [hl, isOperation_effects he] at h2
    rcases split_append (hl.symm.trans hs) with ⟨more, h4, -⟩ | ⟨mid, rfl, h4⟩
    · exact k.log past e more h4 t h1 h2 h3
    · have hm : e ∈ es := h4 ▸ by simp
      have h5 := ((hw e hm t).1 h3).resolve_right h2.begins
      exact hQ _ _ (fun x hx => quiet h1 h2 h5 x (h4 ▸ List.mem_append_left _ hx))
        (k.live t h1 h2 h5)

theorem Late.input {Q : List Event → Prop} (k : Late Q op s none) (hQ : Lasts Q op)
    (o : Turns s none) (c : Answers s none) (i : Input) {ticket : Nat} :
    Late Q op { s with log := s.log ++ [.input i], ticket := ticket } none := by
  refine ⟨fun t h1 h2 h3 => ?_, fun past e rest hs t h1 h2 h3 => ?_⟩
  · have h4 := h3.input
    refine hQ _ _ (by simp [Event.IsOf]) (k.live t h1 (c.back h2 (o.dated t h4.underway)) h4)
  · rcases split_append hs with ⟨more, h4, -⟩ | ⟨mid, -, h4⟩
    · have h5 := o.dated t (.inr ⟨e, by simp [h4], h3⟩)
      exact k.log past e more h4 t h1 (c.back h2 h5) h3
    · obtain ⟨-, h4⟩ | ⟨-, h4⟩ := List.singleton_eq_append_iff.mp h4 <;> cases h4
      exact absurd h3 id

/-- An operation whose turn comes and that has no answer was not dropped, so the policy runs. -/
theorem Turns.runs (k : Turns s h) (b : Turn p s h s' h') (g : Sound s)
    (w : Placed (brought s.log) i s h) (c : Answers s h) (ho : IsOperation s.log p.op)
    (hr : p.op ∉ replies s.log) : s.phase = .running := by
  obtain ⟨hp, rfl, ⟨hn, -⟩, -⟩ := b
  have hm : p.op ∈ s.pending.map (·.op) := List.mem_map_of_mem (by simp [hp])
  obtain ⟨r, h1, h2⟩ := id ho
  have h3 : ∃ q ∈ s.pending, q.dropped = false := by
    rcases begin_slots w h1 (c.waiting h2 hr) with h | h | h | ⟨q, h, -, h'⟩
    · simp [hn, Op.ticket] at h
    · have := k.ahead _ ho (.inl (.inr (.inr (.inl h)))) _ hm; omega
    · obtain ⟨x, h⟩ := g.telling (List.ne_nil_of_mem h); simp [hn] at h
    · exact ⟨q, h, h'⟩
  obtain ⟨q, h3, h4⟩ := h3
  have := g.phase
  cases h : s.phase <;> rw [h] at this <;> simp only [InPhase] at this
  case finishing => simp [this.2.2.1 q h3] at h4
  all_goals simp [this.1.pending] at h3

theorem Late.turn {Q : List Event → Prop} (k : Late Q op s h) (b : Turn p s h s' h')
    (g : Sound s) (q : op < p.op → IsOperation s.log p.op → p.op ∉ replies s.log → Q s.log) :
    Late Q op s' h' := by
  have hl := b.log
  refine ⟨fun t h1 h2 h3 => ?_, hl ▸ k.log⟩
  rw [hl] at h2 ⊢
  rcases h3 with ⟨e, h3, h4⟩ | ⟨h3, h4⟩ | ⟨v, h3, h4⟩
  · exact k.live t h1 h2 (.inl ⟨e, hl ▸ h3, h4⟩)
  · rw [hl] at h4
    rcases b.active g h3 with rfl | h3
    · exact q h1 h2 h4
    · exact k.live t h1 h2 (.inr (.inl ⟨.inr (.inr (.inl h3)), h4⟩))
  · exact k.live t h1 h2 (.inr (.inr ⟨v, b.queue ▸ h3, h4⟩))

/-! ### From step to step -/

/-- An operation that is asked for waits to begin, or is refused. -/
theorem begin_moves (s : State) (op : Nat) (r : Request) :
    s.take (.begin op r) = { s.wake with pending := s.pending ++ [⟨op, r, false⟩] } ∨
      (s.ticket ≤ op → Moves s none (s.take (.begin op r)) none) := by
  simp only [take]
  split
  · exact .inl rfl
  · refine .inr fun hs => .of rfl (fun t h => .inl h) (fun t h => .inl (.inr (.inr h)))
      (List.Sublist.refl _) ⟨_, rfl, by simp [Event.isEffect], ?_⟩
    simp only [List.mem_singleton]
    rintro _ rfl t
    exact ⟨by simp [Event.Begins], fun h => .inr (.inr (.inr (h ▸ hs)))⟩

/-- What becomes of the operation `op`, which was dropped: `R` holds from one action to the next,
and gives `Q` when the turn of a later operation comes. -/
structure Secures (Q : List Event → Prop) (R : State → Prop) (op : Nat) : Prop where
  lasts : Lasts Q op
  act : ∀ {j : Input} {n m : Nat} {t t' : State} {h h' : Option Held}, Within j t h →
    Within j t' h' → R t → Act j n m t h t' h' → R t'
  turn : ∀ {j : Input} {t t' : State} {h h' : Option Held} {p : Pending}, Within j t h → R t →
    Turn p t h t' h' → (t.pending.map (·.op)).Pairwise (· < ·) → op < p.op →
      t.phase = .running → Q t.log

variable {Q : List Event → Prop} {R : State → Prop}

theorem Secures.move (w : Secures Q R op) {t t' : State}
    (k : Turns t h ∧ Alone t.log op ∧ Late Q op t h) (m : Moves t h t' h') (f : Fits t t') :
    Turns t' h' ∧ Alone t'.log op ∧ Late Q op t' h' := by
  obtain ⟨es, hl, -⟩ := id m.log
  exact ⟨k.1.move m f.dated f.one, hl ▸ k.2.1.append es, k.2.2.move w.lasts k.1 k.2.1 m⟩

theorem Secures.next (w : Secures Q R op) {t t' : State} (c : Within i t h)
    (hs : p.request = .sample → SamplesRan t) (hr : R t)
    (k : Turns t h ∧ Alone t.log op ∧ Late Q op t h) (b : Turn p t h t' h')
    (ht : t'.ticket = t.ticket) : Turns t' h' ∧ Alone t'.log op ∧ Late Q op t' h' :=
  ⟨k.1.turn b ht c.sound c.placed c.ledger.answers hs c.apart, b.log ▸ k.2.1,
    k.2.2.turn b c.sound fun h1 h2 h3 =>
      w.turn c hr b k.1.sorted h1 (k.1.runs b c.sound c.placed c.ledger.answers h2 h3)⟩

theorem Secures.settle (w : Secures Q R op) (c : Within .deliver s none) (g : Good s)
    (o : Ordered s) (hs : SamplesRan s) (hr : R s)
    (k : Turns s none ∧ Alone s.log op ∧ Late Q op s none) :
    Alone s.settle.log op ∧ Late Q op s.settle none :=
  (c.settle_turns g o hs hr w.act k w.move fun c hs hr k b t => w.next c hs hr k b t).2.2

/-- `Q` holds of the log from the time a later operation begins, also after a step. -/
theorem Secures.step (w : Secures Q R op) (k : Turning s) (g : Good s) (c : i.Counted)
    (al : Alone s.log op) (l : Late Q op s none) (ha : R (s.arrive i))
    (ht : ¬ s.Stale i → R ((s.arrive i).take i)) :
    Alone (s.step i).log op ∧ Late Q op (s.step i) none := by
  have ca := k.outside.ledger.answers
  have a1 : Alone (s.log ++ [.input i]) op := al.append _
  rcases step_eq s i with ⟨⟨o, h1, h2⟩, h⟩ | ⟨hs, h⟩ <;> rw [h]
  · refine ⟨by simpa [say] using al.append [.input i, .effect (.refused .usedTicket)], ?_⟩
    exact (l.input w.lasts k.turns ca i (ticket := s.ticket)).move w.lasts
      (k.turns.input ca i (Nat.le_refl _)) a1
      (s' := ({ s with log := s.log ++ [.input i] } : State).say (.refused .usedTicket))
      (.of rfl (fun t h => .inl h) (fun t h => .inl (.inr (.inr h))) (List.Sublist.refl _)
        ⟨_, rfl, by simp [Event.isEffect], by simp [Event.Begins, Event.IsOf]⟩)
  have la : Late Q op (s.arrive i) none := l.input w.lasts k.turns ca i
  have ka : Turns (s.arrive i) none := k.turns.input ca i (Stale.grows hs)
  refine w.settle (k.outside.take g c hs) (g.take c hs) (k.outside.ordered.take g c hs)
    (k.samples.take k.outside g c hs) (ht hs) ?_
  by_cases hb : ∃ o r, i = .begin o r
  · refine ⟨k.take g c hs, ?_⟩
    obtain ⟨o, r, rfl⟩ := hb
    rcases begin_moves (s.arrive (.begin o r)) o r with h1 | h1
    · rw [h1]; exact ⟨a1, la.live, la.log⟩
    · have m := h1 (Nat.le_of_eq rfl)
      obtain ⟨es, hl, -⟩ := id m.log
      exact ⟨hl ▸ Alone.append a1 es, la.move w.lasts ka a1 m⟩
  · exact k.outside.take_turns k.samples g c hs (fun o r h => hb ⟨o, r, h⟩) ha w.act
      ⟨ka, a1, la⟩ w.move fun c hs hr k b t => w.next c hs hr k b t

/-! ### No later operation has begun -/

theorem First.input (k : First op s none) (o : Turns s none) (c : Answers s none) (i : Input)
    {ticket : Nat} :
    First op { s with log := s.log ++ [.input i], ticket := ticket } none := fun t h1 h2 h3 =>
  k t h1 (c.back h2 (o.dated t h3.input.underway)) h3.input

/-- While an operation has no answer, none that was asked for after it has begun. -/
theorem Turns.first (k : Turns s h) (al : Alone s.log op) (hr : op ∉ replies s.log) :
    First op s h := fun t h1 h2 h3 =>
  hr ((k.order t h2 h3.underway op h1 (al.imp fun _ h => h.1)).resolve_right al.over).1

/-- Nor has one while the last that was answered ended well and nothing happened since. -/
theorem _root_.Machine.JustEnded.first (e : JustEnded s.log op) (k : Turns s h)
    (al : Alone s.log op) : First op s h := by
  obtain ⟨past, after, h1, -, h2⟩ := e
  intro t h3 ⟨r, h4, h5⟩ h6
  exact ((k.fresh t ⟨r, h4, h5⟩ h6 op h3 (al.imp fun _ h => h.1)).resolve_left al.over) past _ after
    h1 ((h2 t r h4 h5).resolve_left (by omega))

/-- The input that drops an operation lets no other begin. -/
theorem First.take (k : First op s none) (t : Turning s) (g : Good s)
    (hi : i = .drop op ∨ i = .returned) : First op ((s.arrive i).take i) none := by
  have ha := k.input t.turns t.outside.ledger.answers i (ticket := (s.arrive i).ticket)
  have hs := fresh_of (s := s) (i := i) (by rcases hi with rfl | rfl <;> rfl)
  have pa := t.outside.placed.arrive t.outside.ledger.posted hs
  rcases hi with rfl | rfl
  · exact ha.move (dropOp_moves pa _)
  · exact ha.move (returned_moves (g.sound.arrive _ _) pa)

/-- So `Q` holds from the step on that drops the operation. -/
theorem Secures.starts (w : Secures Q R op) (t : Turning s) (g : Good s)
    (hi : i = .drop op ∨ i = .returned) (al : Alone s.log op) (k : First op s none)
    (hr : R ((s.arrive i).take i)) : Alone (s.step i).log op ∧ Late Q op (s.step i) none := by
  have ht : i.ticket = none := by rcases hi with rfl | rfl <;> rfl
  have c : i.Counted := by rcases hi with rfl | rfl <;> exact trivial
  have hs := fresh_of (s := s) ht
  obtain ⟨n, m, a⟩ := take_acts g hs
  obtain ⟨es, hl, -⟩ := a.returns
  rw [step_fresh ht]
  exact w.settle (t.outside.take g c hs) (g.take c hs) (t.outside.ordered.take g c hs)
    (t.samples.take t.outside g c hs) hr
    ⟨t.take g c hs, hl ▸ (al.append [.input i]).append es, (k.take t g hi).late Q⟩

/-! ### The calls of a dispatch -/

/-- The call `c` has its answer, unless a write failed or the agent is shut down. -/
def Freed (before : List Entry) (c : Nat) (log : List Event) : Prop :=
  Failed log ∨ recorded log = some .shutDown ∨ AnsweredSince before c (Machine.durable log)

theorem _root_.Machine.durable_append (log es : List Event) :
    ∃ more, Machine.durable (log ++ es) = Machine.durable log ++ more := by
  induction es using snoc_induction with
  | nil => exact ⟨[], by simp⟩
  | snoc es e ih =>
    obtain ⟨more, h⟩ := ih
    have : ∃ more, Machine.durable ((log ++ es) ++ [e]) = Machine.durable (log ++ es) ++ more := by
      simp only [Machine.durable, book_snoc]
      unfold Book.after
      split <;> first | exact ⟨_, rfl⟩ | exact ⟨[], (List.append_nil _).symm⟩
    obtain ⟨more', h'⟩ := this
    exact ⟨more ++ more', by rw [← List.append_assoc, h', h, List.append_assoc]⟩

theorem _root_.Machine.AnsweredSince.append {before : List Entry} {log : List Event}
    (k : AnsweredSince before c (Machine.durable log)) (es : List Event) :
    AnsweredSince before c (Machine.durable (log ++ es)) := by
  obtain ⟨since, h1, e, h2, h3⟩ := k
  obtain ⟨more, h4⟩ := durable_append log es
  exact ⟨since ++ more, by rw [h4, h1, List.append_assoc], e, List.mem_append_left _ h2, h3⟩

theorem Followed.secures {before : List Entry} {k : Nat} :
    Secures (Freed before c) (Followed op before c k) op where
  lasts log es _ h := h.imp (failed_append · es) (.imp (fun h => by simp [recorded_append, h])
    (·.append es))
  act w w' f a := f.act w w' a
  turn {j t t' h h' p} w f b hp hlt hr := by
    have ho := b.free.1
    rcases f.owed.2 with h1 | h1 | h1 | ⟨_, h1, -⟩ | ⟨q, h1, h2, -⟩
    · exact .inl h1
    · exact .inr (.inl (w.placing.stop ▸ h1))
    · exact .inr (.inr (w.aloft.landed w.sound ho (.inl hr) h1))
    · simp [ho] at h1
    · rw [b.pending, List.map_cons, List.pairwise_cons] at hp
      rw [b.pending] at h1
      rcases List.mem_cons.mp h1 with rfl | h1
      · omega
      · have := hp.1 q.op (List.mem_map_of_mem h1); omega

theorem _root_.Machine.Abandons.alone (d : Abandons s.log op i) : Alone s.log op :=
  d.dispatch.elim fun _ h => ⟨_, ⟨h, d.taken⟩, by simp⟩

/-- The dispatch `op` was dropped after `before`, and its call `c` is answered before a later
operation begins. -/
def Precedes (before : List Event) (op c : Nat) (s : State) : Prop :=
  Followed op (Machine.durable before) c (before.length + 1) s ∧ Alone s.log op ∧
    Late (Freed (Machine.durable before) c) op s none

/-- The calls of every dispatch that was dropped are answered before a later operation begins. -/
structure Preceding (s : State) : Prop where
  clearing : Clearing s
  turning : Turning s
  drops : ∃ base, Journaled base s ∧ ∀ before j more op, s.log = before ++ .input j :: more →
    Abandons before op j → s.phase ≠ .new ∧
      ∀ call ∈ openCalls (origin base) (later base ++ Machine.durable before),
        Precedes before op call s

theorem Preceding.new (keepParked : Bool) : Preceding (.new keepParked) :=
  ⟨.new _, .new _, [], .empty _, by simp [State.new]⟩

theorem Preceding.step (k : Preceding s) (g : Good s) (c : i.Counted) : Preceding (s.step i) := by
  obtain ⟨kc, t, base, j, d⟩ := k
  have o := t.outside
  refine ⟨kc.step g c, t.step g c, o.ordered.drops (P := Precedes) g c j d (fun ⟨h1, h2, h3⟩ => ?_)
    fun {op} hd => ⟨hd.begun o g kc.chained.kinds kc.aside, fun call hc => ?_⟩⟩
  · refine ⟨h1.step o g c, ?_⟩
    exact Followed.secures.step t g c h2 h3 (h1.input o.ordered.disciplined i _) (h1.take o g c)
  · have hf := hd.taking o g kc.chained.kinds kc.aside kc.shuts (j.watched hc)
    exact ⟨hd.followed o g kc.chained.kinds kc.aside kc.shuts (j.watched hc),
      Followed.secures.starts t g hd.drops hd.alone (t.turns.first hd.alone hd.unanswered) hf⟩

/-! ### The calls that a reply asks for -/

/-- Each call that a reply of `op` asks for has its answer, unless a write failed. -/
def Settles (op : Nat) (log : List Event) : Prop := Failed log ∨
  ∀ past items rest c, log = past ++ .effect (.write items) :: rest → Replies op c items →
    AnsweredSince (Machine.durable past ++ items.map (·.entry)) c (Machine.durable log)

theorem Settles.lasts : Lasts (Settles op) op := by
  intro log es he k
  refine k.imp (failed_append · es) fun k past items rest c h1 h2 => ?_
  rcases split_append h1 with ⟨more, h3, -⟩ | ⟨mid, -, h3⟩
  · exact (k past items more c h3 h2).append es
  · obtain ⟨m, h4, -⟩ := h2
    exact absurd ⟨_, h4, by simp, rfl⟩ (he (.effect (.write items)) (h3 ▸ by simp))

theorem coming_said (w : EachWrite Orderly s.log) (hf : ¬ Failed s.log) :
    s.coming = said s.writes := by
  simp only [coming, written_book w hf, State.writes, said, List.flatMap_append, List.flatMap_map]
  rfl

theorem Dismissed.secures {k : Nat} : Secures (Settles op) (Dismissed op k) op where
  lasts := Settles.lasts
  act w w' d a := d.act w w' a
  turn {j t t' h h' p} w d b hp hlt hr := by
    have ho := b.free.1
    refine Classical.or_iff_not_imp_left.mpr fun hf past items rest c h1 h2 => ?_
    refine w.aloft.landed w.sound ho (.inl hr) ?_
    obtain ⟨e, h3, h4⟩ := (((d.upheld.resolve_left hf).resolve_left id) (written past) items
      (written rest ++ t.queue.map (·.items)) c (by simp [State.writes, h1, written_split])
      h2).resolve_right fun h => by
        rcases h.1 with ⟨h, -⟩ | h | ⟨_, _, h, -⟩ | ⟨h, -⟩
        · simp [ho] at h
        · exact d.landed h
        · simp [ho] at h
        · simp [hr] at h
    refine ⟨_, ?_, e, h3, h4⟩
    rw [coming_said w.writes hf, written_durable (h1 ▸ w.writes)
      fun h => hf (h1 ▸ failed_append h _)]
    simp [State.writes, h1, written_split, said]

theorem _root_.Machine.AbandonsCall.alone (d : AbandonsCall s.log op i) : Alone s.log op :=
  d.call.elim (fun h => ⟨_, ⟨h, d.taken⟩, by simp⟩) fun h => ⟨_, ⟨h, d.taken⟩, by simp⟩

/-- The calls that the reply of a dropped call to the model asks for are answered before a later
operation begins. -/
structure Forestalling (s : State) : Prop where
  redeeming : Redeeming s
  turning : Turning s
  drops : ∀ before j more op, s.log = before ++ .input j :: more → AbandonsCall before op j →
    Alone s.log op ∧ Late (Settles op) op s none

theorem Forestalling.new (keepParked : Bool) : Forestalling (.new keepParked) :=
  ⟨.new _, .new _, by simp [State.new]⟩

theorem Forestalling.step (k : Forestalling s) (g : Good s) (c : i.Counted) :
    Forestalling (s.step i) := by
  obtain ⟨kr, t, d⟩ := k
  have o := t.outside
  refine ⟨kr.step g c, t.step g c, ?_⟩
  intro before i' more op e hd
  obtain ⟨es, hl, he⟩ := g.logs c
  rcases split_append (hl ▸ e) with ⟨more', h1, -⟩ | ⟨mid, h1, h2⟩
  · obtain ⟨h2, h3⟩ := d before i' more' op h1 hd
    have h4 := kr.drops before i' more' op h1 hd
    exact Dismissed.secures.step t g c h2 h3 (h4.input i _) (h4.take o g c)
  · cases mid with
    | cons x mid =>
      simp only [List.cons_append, List.cons.injEq] at h2
      exact absurd (he (.input i') (h2.2 ▸ by simp)) (by simp [Event.isEffect])
    | nil =>
      simp only [List.nil_append, List.cons.injEq, Event.input.injEq] at h2
      obtain ⟨rfl, -⟩ := h2
      obtain rfl : before = s.log := by simpa using h1
      exact Dismissed.secures.starts t g hd.drops hd.alone
        (hd.current.elim (t.turns.first hd.alone) fun h => h.first t.turns hd.alone)
        (hd.taking kr.keeping o g kr.settled)

end State
end Machine
