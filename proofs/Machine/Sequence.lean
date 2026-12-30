import Machine.Carried
import Machine.Drives

/-!
# Operations run one after the other
-/

namespace Machine

open History

/-- The ticket was brought for an operation, and the kernel took it. -/
def IsOperation (log : List Event) (t : Nat) : Prop := ∃ request, Operation log t request

/-- Both are samples, and the chain of `a` was started, or `a` was answered. -/
def Beneath (log past : List Event) (a t : Nat) : Prop :=
  Operation log a .sample ∧ Operation log t .sample ∧
    (a ∈ replies past ∨ .effect (.run a) ∈ past)

/-- Each operation that began found those before it over, but for the samples beside a sample. -/
def OneByOne (log : List Event) : Prop := ∀ past e rest, log = past ++ e :: rest →
  ∀ t, IsOperation log t → e.Begins t → ∀ a < t, IsOperation log a →
    a ∈ replies past ∧ (∀ x ∈ e :: rest, ¬ x.IsOf a) ∨ Beneath log past a t

theorem Operation.append {log : List Event} {t : Nat} {r : Request} (k : Operation log t r)
    (es : List Event) : Operation (log ++ es) t r :=
  ⟨by rw [brought_append, k.1]; rfl, admitted_append k.2 es⟩

theorem Operation.back {log es : List Event} (he : ∀ e ∈ es, e.isEffect) {t : Nat} {r : Request}
    (k : Operation (log ++ es) t r) : Operation log t r :=
  ⟨brought_effects he t ▸ k.1, State.admitted_effects he ▸ k.2⟩

theorem operation_effects {log es : List Event} (he : ∀ e ∈ es, e.isEffect) :
    Operation (log ++ es) = Operation log :=
  funext fun _ => funext fun _ => propext ⟨.back he, fun k => k.append es⟩

theorem isOperation_effects {log es : List Event} (he : ∀ e ∈ es, e.isEffect) :
    IsOperation (log ++ es) = IsOperation log := by
  unfold IsOperation; rw [operation_effects he]

theorem IsOperation.begins {log : List Event} {t : Nat} (k : IsOperation log t) :
    ¬ NoBegin (brought log) t := by
  obtain ⟨r, h1, -⟩ := k
  rintro ⟨j, h2, h3⟩
  exact h3 r (Option.some.inj (h2.symm.trans h1))

/-- What an input adds is of its own ticket, if that is new. -/
theorem Operation.input {log : List Event} {i : Input} {t : Nat} {r : Request}
    (k : Operation (log ++ [.input i]) t r) :
    Operation log t r ∨ i.ticket = some t ∧ (admitted log).getLastD 0 < t := by
  obtain ⟨h1, h2⟩ := k
  by_cases h : t ∈ admitted log
  · obtain ⟨x, hx⟩ := brought_admitted h
    rw [brought_append, hx] at h1
    exact .inl ⟨hx.trans h1, h⟩
  · right
    rw [State.admitted_snoc] at h2
    cases ht : i.ticket with
    | none => simp only [ht] at h2; exact absurd h2 h
    | some o =>
      simp only [ht] at h2
      split at h2
      · rcases List.mem_append.mp h2 with h2 | h2
        · exact absurd h2 h
        · cases List.mem_singleton.mp h2
          exact ⟨rfl, ‹_›⟩
      · exact absurd h2 h

namespace State

variable {i : Input} {n m op : Nat} {s s' t u : State} {h h' : Option Held} {p : Pending}

/-- The operation `t` is active, or did something. -/
def Underway (s : State) (h : Option Held) (t : Nat) : Prop :=
  s.Active h t ∨ ∃ e ∈ s.log, e.Begins t

/-- The operations begin in the order of their tickets, each once those before it are over. -/
structure Turns (s : State) (h : Option Held) : Prop where
  sorted : (s.pending.map (·.op)).Pairwise (· < ·)
  dated : ∀ t, s.Underway h t → t ≤ s.ticket
  ahead : ∀ t, IsOperation s.log t → s.Underway h t → ∀ a ∈ s.pending.map (·.op), t < a
  order : ∀ t, IsOperation s.log t → s.Underway h t → ∀ a < t, IsOperation s.log a →
    a ∈ replies s.log ∧ ¬ s.Active h a ∨ Beneath s.log s.log a t
  /-- An operation that shows something was not answered while one before it was not. -/
  fresh : ∀ t, IsOperation s.log t → s.Live h t → ∀ a < t, IsOperation s.log a →
    Beneath s.log s.log a t ∨ ∀ past r after, s.log = past ++ .effect (.reply a r) :: after →
      t ∉ replies past
  log : OneByOne s.log

theorem Live.underway {t : Nat} (k : s.Live h t) : s.Underway h t := by
  rcases k with k | k | k
  · exact .inr k
  · exact .inl k.1
  · exact .inl k.active

theorem Turns.new (keepParked : Bool) : Turns (.new keepParked) none := by
  constructor <;> simp [State.new, Underway, Active, Live, Gives, Op.ticket, OneByOne]

theorem _root_.Machine.Beneath.append {log past : List Event} {a t : Nat}
    (k : Beneath log past a t) (es fs : List Event) : Beneath (log ++ es) (past ++ fs) a t := by
  refine ⟨k.1.append es, k.2.1.append es, k.2.2.imp ?_ (List.mem_append_left _)⟩
  intro h; rw [replies_append]; exact List.mem_append_left _ h

/-- While no operation begins, nothing is said but of those that are active. -/
theorem Turns.move (k : Turns s h) (m : Moves s h s' h')
    (dated : ∀ t, NoBegin (brought s.log) t → t ≤ s.ticket)
    (one : ∀ t, (replies s'.log).count t ≤ 1) : Turns s' h' := by
  obtain ⟨es, hl, he, hw⟩ := m.log
  have ho := isOperation_effects (log := s.log) he
  have old : ∀ t, s'.Underway h' t → s.Underway h t ∨ NoBegin (brought s.log) t := by
    rintro t (ht | ⟨e, hm, ht⟩)
    · exact (m.active t ht).imp .inl id
    · rw [hl] at hm
      rcases List.mem_append.mp hm with hm | hm
      · exact .inl (.inr ⟨e, hm, ht⟩)
      · exact ((hw e hm t).1 ht).imp Live.underway id
  have begun : ∀ t, IsOperation s.log t → s'.Underway h' t → s.Underway h t := fun t h1 h2 =>
    (old t h2).resolve_right h1.begins
  have up : ∀ {a}, a ∈ replies s.log → a ∈ replies s'.log := fun h => by
    rw [hl, replies_append]; exact List.mem_append_left _ h
  -- Nothing new is said of an operation that is over once a later one has begun.
  have quiet : ∀ {a t}, IsOperation s.log a → s.Underway h t → IsOperation s.log t → a < t →
      ¬ s.Active h a → ∀ x ∈ es, ¬ x.IsOf a := fun ha hb ht hlt hn x hx hi => by
    rcases (hw x hx _).2 hi with h1 | h1 | h1 | h1
    · exact hn h1
    · exact ha.begins h1
    · have := k.ahead _ ht hb _ h1; omega
    · have := k.dated _ hb; omega
  refine ⟨k.sorted.sublist m.pending, fun t ht => ?_, ?_, ?_, ?_, ?_⟩
  · rw [m.ticket]; exact (old t ht).elim (k.dated t) (dated t)
  · rw [hl, ho]
    exact fun t h1 h2 a ha => k.ahead t h1 (begun t h1 h2) a (m.pending.subset ha)
  · intro t h1 h2 a h3 h4
    rw [hl, ho] at h1 h4
    rcases k.order t h1 (begun t h1 h2) a h3 h4 with ⟨h5, h6⟩ | h
    · exact .inl ⟨up h5, fun h7 => (m.active a h7).elim h6 h4.begins⟩
    · rw [hl]; exact .inr (h.append es es)
  · intro t h1 h2 a h3 h4
    rw [hl, ho] at h1 h4
    have h5 := (m.live t h2).resolve_right h1.begins
    rcases k.fresh t h1 h5 a h3 h4 with h | h
    · rw [hl]; exact .inl (h.append es es)
    rcases k.order t h1 h5.underway a h3 h4 with ⟨h6, h7⟩ | h6
    · refine .inr fun past r after hs => ?_
      rcases split_append (hl.symm.trans hs) with ⟨more, h8, -⟩ | ⟨mid, -, h8⟩
      · exact h past r more h8
      · refine absurd (one a) ?_
        have h9 := List.count_pos_iff.mpr h6
        have : 0 < (replies es).count a := List.count_pos_iff.mpr (by rw [h8]; simp [replies])
        rw [hl, replies_append, List.count_append]
        omega
    · rw [hl]; exact .inl (h6.append es es)
  · intro past e rest hs t h1 h2 a h3 h4
    rw [hl, ho] at h1 h4
    rw [hl] at hs ⊢
    rcases split_append hs with ⟨more, h5, rfl⟩ | ⟨mid, rfl, h5⟩
    · have hb : s.Underway h t := .inr ⟨e, by rw [h5]; simp, h2⟩
      rcases k.log past e more h5 t h1 h2 a h3 h4 with ⟨h6, h7⟩ | h6
      · rcases k.order t h1 hb a h3 h4 with ⟨-, h8⟩ | h8
        · refine .inl ⟨h6, fun x hx => ?_⟩
          rcases List.mem_append.mp (List.cons_append ▸ hx) with hx | hx
          · exact h7 x hx
          · exact quiet h4 hb h1 h3 h8 x hx
        · exact .inr ⟨h8.1.append es, h8.2.1.append es, .inl h6⟩
      · have := h6.append es []
        rw [List.append_nil] at this
        exact .inr this
    · have hm : e ∈ es := h5 ▸ by simp
      have hb : s.Underway h t := (((hw e hm t).1 h2).resolve_right h1.begins).underway
      rcases k.order t h1 hb a h3 h4 with ⟨h6, h7⟩ | h6
      · refine .inl ⟨by rw [replies_append]; exact List.mem_append_left _ h6, fun x hx => ?_⟩
        exact quiet h4 hb h1 h3 h7 x (h5 ▸ List.mem_append_right _ hx)
      · exact .inr (h6.append es mid)

/-- Beside no operation the queue holds records alone. -/
theorem Sound.named (g : Sound s) (hp : s.pending ≠ []) (ho : s.op = .none) :
    ∀ w ∈ s.queue, ∀ item ∈ w.items, ∀ t, ¬ item.IsOf t := by
  have hr : s.phase = .running ∨ s.phase = .finishing := by
    have := g.phase
    cases h : s.phase <;> rw [h] at this <;> simp only [InPhase] at this
    case running => exact .inl rfl
    case finishing => exact .inr rfl
    all_goals exact absurd this.1.pending hp
  intro w hw item hi t ht
  have := g.records_only hr (by simp [ho, ending]) (g.no_calls (by simp [ho])) w.next
    (by simp only [thens]; exact List.mem_append_right _ (List.mem_map_of_mem hw))
  obtain ⟨source, h1⟩ := g.records w hw this
  rw [h1] at hi
  exact ht.1 (by rw [List.mem_singleton.mp hi])

/-- What is active when the turn of an operation comes is that one, or a sample. -/
theorem Turn.active (b : Turn p s h s' h') (g : Sound s) {t : Nat} (k : s'.Active h' t) :
    t = p.op ∨ ∃ x ∈ s.samples, x.op = t := by
  obtain ⟨hp, rfl, ⟨ho, hf⟩, hl, h1, h2, h3, h4, h5⟩ := b
  have htell : s.telling = [] := Classical.byContradiction fun h => by
    obtain ⟨x, h⟩ := g.telling h; simp [ho] at h
  unfold Active at k
  rw [h1, h2, h3, h4, htell] at k
  rcases k with ⟨x, h, h6⟩ | h | h | h | h | ⟨v, h, item, h6, h7⟩
  · rcases h5 with ⟨-, rfl⟩ | ⟨rfl, -⟩
    · cases h; exact .inl h6.symm
    · simp at h
  · rcases h5 with ⟨h5, -⟩ | ⟨-, max, h5⟩ <;> rw [h5] at h
    · simp [Op.ticket] at h
    · exact .inl (Option.some.inj h).symm
  · exact .inr h
  · simp at h
  · simp at h
  · exact absurd h7 (g.named (by simp [hp]) ho v h item h6 t)

/-- An operation whose turn comes finds those before it over. -/
theorem Turns.turn (k : Turns s h) (b : Turn p s h s' h') (ht : s'.ticket = s.ticket)
    (g : Sound s) (w : Placed (brought s.log) i s h) (c : Answers s h)
    (r : p.request = .sample → SamplesRan s) (d : Apart s) : Turns s' h' := by
  have active := fun t => b.active g (t := t)
  obtain ⟨hp, rfl, ⟨ho, hf⟩, hl, h1, h2, h3, h4, h5⟩ := b
  have sorted := k.sorted
  rw [hp, List.map_cons, List.pairwise_cons] at sorted
  have hm : p ∈ s.pending := by simp [hp]
  have hm' : p.op ∈ s.pending.map (·.op) := List.mem_map_of_mem hm
  have htell : s.telling = [] := Classical.byContradiction fun h => by
    obtain ⟨x, h⟩ := g.telling h; simp [ho] at h
  have old : ∀ t, s'.Underway h' t → t = p.op ∨ s.Underway none t := by
    rintro t (h | h)
    · exact (active t h).imp id fun h => .inl (.inr (.inr (.inl h)))
    · exact .inr (.inr (hl ▸ h))
  refine ⟨sorted.2, fun t h => ?_, fun t h6 h7 a ha => ?_, fun t h6 h7 a h8 h9 => ?_,
    fun t h6 h7 a h8 h9 => ?_, hl ▸ k.log⟩
  · rw [ht]
    rcases old t h with rfl | h
    · exact (d.pending p hm).1
    · exact k.dated t h
  · rcases old t h7 with rfl | h7
    · exact sorted.1 a ha
    · exact k.ahead t (hl ▸ h6) h7 a (by rw [hp]; exact List.mem_cons_of_mem _ ha)
  rw [hl] at h6 h9 ⊢
  by_cases h10 : s.Underway none t
  · refine (k.order t h6 h10 a h8 h9).imp (fun ⟨h11, h12⟩ => ⟨h11, fun h => ?_⟩) id
    rcases active a h with rfl | h
    · have := k.ahead t h6 h10 _ hm'; omega
    · exact h12 (.inr (.inr (.inl h)))
  obtain rfl := (old t h7).resolve_right h10
  by_cases hs : ∃ x ∈ s.samples, x.op = a
  · right
    obtain ⟨x, h11, rfl⟩ := hs
    have h12 := hf.resolve_left (List.ne_nil_of_mem h11)
    obtain ⟨q, h13, h14⟩ := h6
    obtain ⟨h15, h16⟩ := r h12 x h11
    exact ⟨⟨h15, h9.elim fun _ h => h.2⟩, ⟨h12 ▸ w.pending p hm, h14⟩, .inr h16⟩
  · refine .inl ⟨Classical.byContradiction fun h => ?_, fun h => (active a h).elim (by omega) hs⟩
    obtain ⟨q, h11, h12⟩ := h9
    rcases begin_slots w h11 (c.waiting h12 h) with h | h | h | ⟨q, h13, h14, -⟩
    · simp [ho, Op.ticket] at h
    · exact hs h
    · simp [htell] at h
    · rw [hp] at h13
      rcases List.mem_cons.mp h13 with rfl | h13
      · omega
      · have := sorted.1 q.op (List.mem_map_of_mem h13); omega
  · rw [hl] at h6 h9 ⊢
    rcases h7 with ⟨e, h7, h10⟩ | ⟨h7, h10⟩ | ⟨w, h7, h10⟩
    · exact k.fresh t h6 (.inl ⟨e, hl ▸ h7, h10⟩) a h8 h9
    · refine .inr fun past r after hs h11 => h10 ?_
      rw [hl, hs, replies_append]; exact List.mem_append_left _ h11
    · exact k.fresh t h6 (.inr (.inr ⟨w, h4 ▸ h7, h10⟩)) a h8 h9

theorem Live.input {ticket t : Nat}
    (k : ({ s with log := s.log ++ [.input i], ticket := ticket } : State).Live none t) :
    s.Live none t := by
  rcases k with ⟨e, he, h⟩ | h | h
  · rcases List.mem_append.mp he with he | he
    · exact .inl ⟨e, he, h⟩
    · rw [List.mem_singleton.mp he] at h
      exact absurd h id
  · exact .inr (.inl ⟨h.1, by simpa [replies] using h.2⟩)
  · exact .inr (.inr h)

theorem Answers.back {t : Nat} (c : Answers s none)
    (k : IsOperation (s.log ++ [.input i]) t) (ht : t ≤ s.ticket) : IsOperation s.log t := by
  obtain ⟨r, h⟩ := k
  refine ⟨r, h.input.resolve_right fun h => ?_⟩
  rw [← c.ticket] at h
  omega

/-- A new ticket is of no operation that did anything. -/
theorem Turns.input (k : Turns s none) (c : Answers s none) (i : Input) {ticket : Nat}
    (hs : s.ticket ≤ ticket) :
    Turns { s with log := s.log ++ [.input i], ticket := ticket } none := by
  have old : ∀ t, ({ s with log := s.log ++ [.input i], ticket := ticket } : State).Underway none
      t → s.Underway none t := by
    rintro t (h | ⟨e, he, h⟩)
    · exact .inl h
    · rcases List.mem_append.mp he with he | he
      · exact .inr ⟨e, he, h⟩
      · rw [List.mem_singleton.mp he] at h
        exact absurd h id
  have back := fun t => c.back (i := i) (t := t)
  have hr : ∀ l, replies (l ++ [.input i]) = replies l := fun l => by simp [replies]
  refine ⟨k.sorted, fun t h => Nat.le_trans (k.dated t (old t h)) hs, fun t h1 h2 => ?_,
    fun t h1 h2 a h3 h4 => ?_, fun t h1 h2 a h3 h4 => ?_, ?_⟩
  · exact k.ahead t (back t h1 (k.dated t (old t h2))) (old t h2)
  · have h5 := k.dated t (old t h2)
    simp only [hr]
    refine (k.order t (back t h1 h5) (old t h2) a h3 (back a h4 (by omega))).imp id fun h => ?_
    simpa only [hr] using h.append [.input i] [.input i]
  · have h5 := h2.input
    have h6 := k.dated t h5.underway
    refine (k.fresh t (back t h1 h6) h5 a h3 (back a h4 (by omega))).imp
      (·.append [.input i] [.input i]) fun h past r after hs => ?_
    rcases split_append hs with ⟨more, h7, -⟩ | ⟨mid, -, h7⟩
    · exact h past r more h7
    · obtain ⟨-, h7⟩ | ⟨-, h7⟩ := List.singleton_eq_append_iff.mp h7 <;> cases h7
  · intro past e rest h t h1 h2 a h3 h4
    rcases split_append h with ⟨more, h5, rfl⟩ | ⟨mid, rfl, h5⟩
    · have h6 := k.dated t (.inr ⟨e, by rw [h5]; simp, h2⟩)
      rcases k.log past e more h5 t (back t h1 h6) h2 a h3 (back a h4 (by omega)) with ⟨h7, h8⟩ | h7
      · refine .inl ⟨h7, fun x hx => ?_⟩
        rcases List.mem_append.mp (List.cons_append ▸ hx) with hx | hx
        · exact h8 x hx
        · rw [List.mem_singleton.mp hx]; exact id
      · have := h7.append [.input i] []
        rw [List.append_nil] at this
        exact .inr this
    · obtain ⟨-, h5⟩ | ⟨h5, h6⟩ := List.singleton_eq_append_iff.mp h5
      · cases h5; exact absurd h2 id
      · cases h6

/-- What the log says of every ticket, before and after something is done. -/
structure Fits (s s' : State) : Prop where
  dated : ∀ t, NoBegin (brought s.log) t → t ≤ s.ticket
  one : ∀ t, (replies s'.log).count t ≤ 1

theorem Within.fits (w : Within i s h) (w' : Within i s' h') : Fits s s' :=
  ⟨by rintro t ⟨j, h1, -⟩; exact w.ledger.posted.dated j (brought_mem h1).1 t (brought_mem h1).2,
    w'.ledger.answers.single⟩

/-- To prove `P` of the state after a step, prove that it is kept while no operation begins, and
when the turn of one comes. `R` is known to hold all the while. -/
theorem Within.settle_turns {P : State → Option Held → Prop} {R : State → Prop}
    (w : Within .deliver s none) (g : Good s) (o : Ordered s) (hs : SamplesRan s) (hr : R s)
    (act : ∀ {j : Input} {n m : Nat} {t t' : State} {h h' : Option Held}, Within j t h →
      Within j t' h' → R t → Act j n m t h t' h' → R t')
    (p : P s none)
    (move : ∀ {t t' : State} {h h' : Option Held}, P t h → Moves t h t' h' → Fits t t' → P t' h')
    (turn : ∀ {j : Input} {t t' : State} {h h' : Option Held} {p : Pending}, Within j t h →
      (p.request = .sample → SamplesRan t) → R t → P t h → Turn p t h t' h' →
        t'.ticket = t.ticket → P t' h') :
    R s.settle ∧ P s.settle none := by
  refine (w.settle_ind (P := fun t h => SamplesRan t ∧ R t ∧ P t h) g o ⟨hs, hr, p⟩
    fun w w' ⟨p1, p2, p3⟩ a => ⟨p1.act w.placed (by simp [Input.ends]) a, act w w' p2 a, ?_⟩).2.2
  rcases a.carries w w'.ledger.answers rfl (by simp) with v | ⟨p, v, -⟩
  · exact move p3 v (w.fits w')
  · exact turn w (fun _ => p1) p2 p3 v a.ticket

theorem Outside.take_turns {P : State → Option Held → Prop} {R : State → Prop} (o : Outside s)
    (hr : SamplesRan s) (g : Good s) (c : i.Counted) (hs : ¬ s.Stale i)
    (hb : ∀ op r, i ≠ .begin op r) (r : R (s.arrive i))
    (act : ∀ {j : Input} {n m : Nat} {t t' : State} {h h' : Option Held}, Within j t h →
      Within j t' h' → R t → Act j n m t h t' h' → R t')
    (p : P (s.arrive i) none)
    (move : ∀ {t t' : State} {h h' : Option Held}, P t h → Moves t h t' h' → Fits t t' → P t' h')
    (turn : ∀ {j : Input} {t t' : State} {h h' : Option Held} {p : Pending}, Within j t h →
      (p.request = .sample → SamplesRan t) → R t → P t h → Turn p t h t' h' →
        t'.ticket = t.ticket → P t' h') :
    P ((s.arrive i).take i) none := by
  have pa := o.placed.arrive o.ledger.posted hs
  have f : Fits (s.arrive i) ((s.arrive i).take i) := by
    refine ⟨?_, (o.take g c hs).ledger.answers.single⟩
    rintro t ⟨j, h, -⟩
    obtain ⟨h3, h4⟩ := brought_mem h
    rcases List.mem_append.mp h3 with h3 | h3
    · exact Nat.le_trans (o.ledger.posted.dated j h3 t h4) (Stale.grows hs)
    · cases List.mem_singleton.mp h3; exact Nat.le_of_eq (by simp [State.arrive, h4])
  by_cases hi : i.isInterrupt = true
  · refine move p (met_moves (take_met _ hi) fun t h => ⟨i, pa.own t h, ?_⟩) f
    rintro r rfl; cases hi
  simp only [Bool.not_eq_true] at hi
  by_cases hd : i.drops = true
  · unfold Input.drops at hd
    split at hd <;> simp at hd
    · exact move p (dropOp_moves pa _) f
    · exact move p (returned_moves (g.sound.arrive _ _) pa) f
  have kh : P (s.arrive i) i.held := by
    refine move p (.of rfl (fun t h => ?_) (fun t h => .inl (.inr (.inr h)))
      (List.Sublist.refl _) ⟨[], by simp, by simp, by simp⟩) ⟨f.dated, ?_⟩
    · rcases h with ⟨x, hx, rfl⟩ | h
      · refine .inr ⟨i, pa.own _ ?_, fun r => hb _ r⟩
        cases i <;> cases hx <;> rfl
      · exact .inl (.inr h)
    · exact (o.ledger.arrive g hs hi).answers.single
  refine (o.take_ind (P := fun t h => (i.goesOn = true → SamplesRan t) ∧ R t ∧ P t h) g c hs
    hi ⟨fun _ x hx => (hr x hx).append _, r, kh⟩ fun w w' _ p a => ⟨fun h => ?_, ?_, ?_⟩).2.2.2
  · exact (p.1 h).act w.placed (fun op h1 => (Input.ends_begins h1 h).elim) a
  · exact act w w' p.2.1 a
  · rcases a.carries w w'.ledger.answers (by simpa using hd) hb with v | ⟨q, v, h1⟩
    · exact move p.2.2 v (w.fits w')
    · exact turn w (p.1 ∘ h1) p.2.1 p.2.2 v a.ticket

/-- What holds between two steps. -/
structure Turning (s : State) : Prop where
  outside : Outside s
  samples : SamplesRan s
  turns : Turns s none

theorem Turning.new (keepParked : Bool) : Turning (.new keepParked) :=
  ⟨.new _, .new _, .new _⟩

/-- What an operation that is asked for finds. -/
theorem Turns.begin (k : Turns s none) (d : Apart s) (hs : s.ticket < op) (r : Request)
    (c : Answers s none)
    (f : Fits (s.arrive (.begin op r)) ((s.arrive (.begin op r)).take (.begin op r))) :
    Turns ((s.arrive (.begin op r)).take (.begin op r)) none := by
  have ka : Turns (s.arrive (.begin op r)) none := k.input c _ (Nat.le_of_lt hs)
  simp only [take] at f ⊢
  split
  · refine ⟨?_, ka.dated, fun t h1 h2 a ha => ?_, ka.order, ka.fresh, ka.log⟩
    · show ((s.pending ++ [(⟨op, r, false⟩ : Pending)]).map (·.op)).Pairwise (· < ·)
      rw [List.map_append]
      refine List.pairwise_append.mpr ⟨k.sorted, by simp, fun a ha b hb => ?_⟩
      obtain ⟨p, hp, rfl⟩ := List.mem_map.mp ha
      have := (d.pending p hp).1
      simp at hb
      omega
    · have ha : a ∈ (s.pending ++ [(⟨op, r, false⟩ : Pending)]).map (·.op) := ha
      rw [List.map_append] at ha
      rcases List.mem_append.mp ha with ha | ha
      · exact ka.ahead t h1 h2 a ha
      · simp at ha
        have : t ≤ s.ticket := k.dated t (h2.imp id fun ⟨e, he, h⟩ => ⟨e, by
          refine (List.mem_append.mp he).resolve_right fun he => ?_
          rw [List.mem_singleton.mp he] at h
          exact h, h⟩)
        omega
  · rename_i hp
    rw [ite_eq_right hp] at f
    refine ka.move (.of rfl (fun t h => .inl h) (fun t h => .inl (.inr (.inr h)))
      (List.Sublist.refl _) ⟨_, rfl, by simp [Event.isEffect], ?_⟩) f.dated f.one
    simp only [List.mem_singleton]
    rintro _ rfl t
    exact ⟨by simp [Event.Begins], fun h => .inr (.inr (.inr (Nat.le_of_eq h)))⟩

theorem Turning.take (k : Turning s) (g : Good s) (c : i.Counted) (hs : ¬ s.Stale i) :
    Turns ((s.arrive i).take i) none := by
  have ka : Turns (s.arrive i) none := k.turns.input k.outside.ledger.answers i (Stale.grows hs)
  by_cases hb : ∃ op r, i = .begin op r
  · obtain ⟨op, r, rfl⟩ := hb
    refine k.turns.begin g.apart (Stale.newer hs rfl) r k.outside.ledger.answers ⟨?_, ?_⟩
    · rintro t ⟨j, h, -⟩
      obtain ⟨h3, h4⟩ := brought_mem h
      rcases List.mem_append.mp h3 with h3 | h3
      · exact Nat.le_trans (k.outside.ledger.posted.dated j h3 t h4) (Stale.grows hs)
      · cases List.mem_singleton.mp h3; exact Nat.le_of_eq (by simp [arrive, h4])
    · exact (k.outside.take g c hs).ledger.answers.single
  · exact k.outside.take_turns (P := Turns) (R := fun _ => True) k.samples g c hs
      (fun op r h => hb ⟨op, r, h⟩) trivial (fun _ _ _ _ => trivial) ka
      (fun p m f => p.move m f.dated f.one)
      fun w r _ p b t => p.turn b t w.sound w.placed w.ledger.answers r w.apart

theorem Turning.step (k : Turning s) (g : Good s) (c : i.Counted) : Turning (s.step i) := by
  refine ⟨k.outside.step g c, k.samples.step k.outside g c, ?_⟩
  rcases step_eq s i with ⟨⟨op, ht, hop⟩, h⟩ | ⟨hs, h⟩
  · have one := (k.outside.step g c).ledger.answers.single
    rw [h] at one ⊢
    refine (k.turns.input k.outside.ledger.answers i (Nat.le_refl s.ticket)).move
      (s' := ({ s with log := s.log ++ [.input i] } : State).say (.refused .usedTicket))
      (.of rfl (fun t h => .inl h) (fun t h => .inl (.inr (.inr h))) (List.Sublist.refl _)
        ⟨_, rfl, by simp [Event.isEffect], by simp [Event.Begins, Event.IsOf]⟩) ?_ one
    rintro t ⟨j, h, -⟩
    obtain ⟨h3, h4⟩ := brought_mem h
    rcases List.mem_append.mp h3 with h3 | h3
    · exact k.outside.ledger.posted.dated j h3 t h4
    · cases List.mem_singleton.mp h3; cases ht.symm.trans h4; exact hop
  · rw [h]
    exact ((k.outside.take g c hs).settle_turns (R := fun _ => True) (g.take c hs)
      (k.outside.ordered.take g c hs) (k.samples.take k.outside g c hs) trivial
      (fun _ _ _ _ => trivial) (k.take g c hs) (fun p m f => p.move m f.dated f.one)
      fun w r _ p b t => p.turn b t w.sound w.placed w.ledger.answers r w.apart).2

end State
end Machine
