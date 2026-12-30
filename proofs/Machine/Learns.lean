import Machine.Cuts

/-!
# Who is told of an interrupt, and until when
-/

namespace Machine

open History

/-- An event that tells an operation of an interrupt. -/
def Event.isTold : Event → Bool
  | .effect (.reply _ (.error .interrupted)) => true
  | _ => false

theorem isTold_iff {e : Event} :
    e.isTold = true ↔ ∃ op, e = .effect (.reply op (.error .interrupted)) := by
  unfold Event.isTold
  split <;> simp_all

theorem isTold_reply {op : Nat} {r : Reply} (h : r.plain = true) :
    (Event.effect (.reply op r)).isTold = false := by
  unfold Event.isTold
  split
  · rename_i he; cases he; simp [Reply.plain] at h
  · rfl

theorem ToldOf.append {log : List Event} {a : Nat} (k : ToldOf log a) (es : List Event) :
    ToldOf (log ++ es) a := by
  obtain ⟨past, op, rest, rfl, h⟩ := k
  exact ⟨past, op, rest ++ es, by simp, h⟩

/-- Every operation that is told of an interrupt learns of one. -/
def Learnt (log : List Event) : Prop :=
  ∀ past op rest, log = past ++ .effect (.reply op (.error .interrupted)) :: rest →
    ∃ a, Learns past op a

/-- A list has one last event that `p` holds of. -/
theorem split_last {p : Event → Bool} {a b c d : List Event} {x y : Event}
    (e : a ++ x :: b = c ++ y :: d) (hx : p x = true) (hy : p y = true)
    (hb : ∀ z ∈ b, p z = false) (hd : ∀ z ∈ d, p z = false) : x = y := by
  rcases State.split_append e with ⟨more, h1, h2⟩ | ⟨mid, h1, h2⟩
  · have := hd x (by simp [h2])
    simp [hx] at this
  · cases mid with
    | nil => simpa using (List.cons.inj h2).1
    | cons z mid =>
      have := hb y (by rw [(List.cons.inj h2).2]; simp)
      simp [hy] at this

namespace State

variable {i : Input} {n m : Nat} {s s' u : State} {h h' : Option Held}

/-- What an action says to those that learn of an interrupt. -/
inductive Tellings (i : Input) (s : State) (h : Option Held) (s' : State) : Prop
  | none {es : List Event} : s'.log = s.log ++ es → (∀ e ∈ es, e.isTold = false) →
    Tellings i s h s'
  | late {x : Held} {a : Nat} : h = some x → x.by_ = some a → s.Goes → i.drops = false →
    s.interrupt.map (·.op) ≠ some a → s.op ≠ .reporting a →
    s' = (({ s with untold := St.without s.untold a } : State).tell x.op (.error .interrupted)) →
    Tellings i s h s'
  | report {a : Nat} : s.op = .reporting a →
    s'.log = (s.log ++ [.effect (.reply a (.ok .reported))]) ++
      s.telling.map (fun op => .effect (.reply op (.error .interrupted))) →
    s'.telling = [] → s'.samples = s.samples → s'.interrupt = s.interrupt → s'.op = .none →
    s'.untold = (if s.telling = [] then s.untold else St.without s.untold a) →
    Tellings i s h s'

theorem _root_.Machine.Act.tellings (a : Act i n m s h s' h') (g : Sound s)
    (d : ∀ op r l, .done op r l ∈ s.thens → r.plain = true) : Tellings i s h s' := by
  have g1 := g.reported
  have plain := fun op (r : Reply) (hr : r.plain = true) => isTold_reply (op := op) hr
  cases a
  case tellLate => exact .late rfl ‹_› ⟨‹_›, ‹_›⟩ (Input.reports_drops ‹_›) ‹_› ‹_› rfl
  case reported op _ _ hw =>
    refine .report (g1 op (by simp [thens, hw])) ?_ rfl rfl rfl rfl rfl
    simp [tell, say, endReport, sayAll, landWrite]
  case done op r l _ _ _ hw =>
    have := isTold_reply (op := op) (d op r l (by simp [thens, hw]))
    refine .none (es := _) rfl ?_
    show ∀ e ∈ (if s.dropped then _ else _), _
    split <;> simp [this]
  case landed op r _ _ _ hw _ =>
    have := isTold_reply (op := op) (d op r true (by simp [thens, hw]))
    refine .none (es := _) rfl ?_
    show ∀ e ∈ (if s.dropped then _ else _), _
    split <;> simp [this]
  case tell r hr _ => exact .none rfl (by simp [isTold_reply hr])
  all_goals
    clear d g1 g
    try cases ‹Lost _ _ _ _›
  all_goals
    try forms
    first
      | exact .none (es := []) (List.append_nil _).symm (by simp)
      | (refine .none (by (try simp only [List.append_assoc]); rfl) ?_
         simp [Event.isTold, plain]; done)
      | (refine .none (by (try simp only [List.append_assoc]); rfl) ?_
         grind [Event.isTold])

/-- Somebody is still to be told of the interrupt `a`: a sample it cut that has not ended, or that
is in hand, or an operation that waits for its report. -/
def Waited (s : State) (h : Option Held) (a : Nat) : Prop :=
  (∃ x ∈ s.samples, x.ended = false ∧ x.by_ = some a) ∨ (s.op = .reporting a ∧ s.telling ≠ []) ∨
    ∃ x, h = some x ∧ x.by_ = some a

/-- What the log says of who was told of which interrupt. -/
structure Spread (s : State) (h : Option Held) : Prop where
  learnt : Learnt s.log
  /-- An interrupt that cut a sample is pending, being reported, or was reported. -/
  seen : s.Goes → ∀ a, (∃ x ∈ s.samples, x.ended = false ∧ x.by_ = some a) ∨
      (∃ x, h = some x ∧ x.by_ = some a) →
    s.interrupt.map (·.op) = some a ∨ s.op = .reporting a ∨
      .effect (.reply a (.ok .reported)) ∈ s.log
  /-- The state knows whom nobody was told of. -/
  untold : s.Goes → ∀ a, s.Waited h a →
    a ∈ s.untold ∨ s.interrupt.map (·.op) = some a ∨ ToldOf s.log a

theorem Tellings.log (t : Tellings i s h s') : ∃ es, s'.log = s.log ++ es := by
  cases t with
  | none hl => exact ⟨_, hl⟩
  | late _ _ _ _ _ _ hs => subst hs; exact ⟨_, rfl⟩
  | report _ hl => exact ⟨_, by rw [hl, List.append_assoc]⟩

/-- Those who are told right after a report learn of it. -/
theorem learns_report {log : List Event} {a : Nat} {ops : List Nat}
    (hc : ∀ t ∈ ops, ∀ b, Cut log b t → b = a) :
    ∀ past op rest, (log ++ [.effect (.reply a (.ok .reported))]) ++
        ops.map (fun op => Event.effect (.reply op (.error .interrupted))) =
          past ++ .effect (.reply op (.error .interrupted)) :: rest →
      (∃ more, log = past ++ .effect (.reply op (.error .interrupted)) :: more) ∨
        op ∈ ops ∧ Learns past op a ∧ ∀ b, Learns past op b → b = a := by
  intro past op rest hl
  rcases split_append hl with ⟨more, h1, -⟩ | ⟨mid, rfl, h2⟩
  · rcases split_append h1 with ⟨more', h2, -⟩ | ⟨mid, h2, h3⟩
    · exact .inl ⟨more', h2⟩
    · cases mid <;> simp at h3
  right
  obtain ⟨before, after, rfl, h3, h4⟩ := List.map_eq_append_iff.mp h2
  obtain ⟨op', more, rfl, h5, -⟩ := List.map_eq_cons_iff.mp h4
  cases h5
  subst h3
  have told : ∀ e ∈ before.map (fun op => Event.effect (.reply op (.error .interrupted))),
      ∃ other, e = .effect (.reply other (.error .interrupted)) := by
    intro e he
    obtain ⟨t, -, rfl⟩ := List.mem_map.mp he
    exact ⟨t, rfl⟩
  have same : ∀ {b t}, Cut ((log ++ [.effect (.reply a (.ok .reported))]) ++
      before.map (fun op => Event.effect (.reply op (.error .interrupted)))) b t ↔
        Cut log b t := by
    intro b t
    rw [List.append_assoc]
    refine cut_other ?_
    intro x cause hx
    rcases List.mem_append.mp hx with hx | hx
    · simp at hx
    · obtain ⟨_, h⟩ := told _ hx
      cases h
  have hm : op ∈ before ++ op :: more := by simp
  refine ⟨hm, ⟨by simp, ?_⟩, ?_⟩
  · by_cases h : ∃ b, Cut log b op
    · obtain ⟨b, h⟩ := h
      exact .inl (same.mpr (hc op hm b h ▸ h))
    · exact .inr ⟨fun b h' => h ⟨b, same.mp h'⟩, log, _, by rw [List.append_assoc]; rfl, told⟩
  · rintro b ⟨-, h | ⟨-, x, y, h5, h6⟩⟩
    · exact hc op hm b (same.mp h)
    · rw [List.append_assoc, List.singleton_append] at h5
      have h7 := split_last (p := fun e => !e.isTold) h5 rfl rfl
        (fun e he => by obtain ⟨_, rfl⟩ := told e he; rfl)
        (fun e he => by obtain ⟨_, rfl⟩ := h6 e he; rfl)
      cases h7
      rfl

/-- What an action says to nobody that learns of an interrupt changes nothing for them. -/
theorem told_other {log es : List Event} (h : ∀ e ∈ es, e.isTold = false) :
    (Learnt log → Learnt (log ++ es)) ∧ ∀ a, ToldOf (log ++ es) a → ToldOf log a := by
  have key : ∀ past op rest, log ++ es = past ++ .effect (.reply op (.error .interrupted)) :: rest →
      ∃ more, log = past ++ .effect (.reply op (.error .interrupted)) :: more := by
    intro past op rest e
    rcases split_append e with ⟨more, h1, -⟩ | ⟨mid, -, h2⟩
    · exact ⟨more, h1⟩
    · have := h _ (h2 ▸ List.mem_append_right _ (List.mem_cons_self ..))
      simp [Event.isTold] at this
  exact ⟨fun k past op rest e => (key past op rest e).elim fun more h1 => k past op more h1,
    fun a ⟨past, op, rest, e, hl⟩ =>
      (key past op rest e).elim fun more h1 => ⟨past, op, more, h1, hl⟩⟩

theorem Spread.learnt_act (k : Spread s h) (l : Linked i s h)
    (t : Tellings i s h s') : Learnt s'.log := by
  cases t with
  | none hl he => exact hl ▸ (told_other he).1 k.learnt
  | @late x a hx hb hg _ h1 h2 hs =>
    subst hs
    intro past op rest e
    rcases split_append (show s.log ++ [_] = _ from e) with ⟨more, h3, -⟩ | ⟨mid, rfl, h3⟩
    · exact k.learnt past op more h3
    · cases mid with
      | cons y mid => simp at h3
      | nil =>
        cases h3
        rw [List.append_nil]
        exact ⟨a, ((k.seen hg a (.inr ⟨x, hx, hb⟩)).resolve_left h1).resolve_left h2,
          .inl ((l.held hg x hx).1 a hb)⟩
  | @report a ho hl =>
    rw [hl]
    intro past op rest e
    rcases learns_report (fun t ht b hc => by
      have := (l.telling t ht b hc).symm.trans ho; simpa using this) past op rest e with
        ⟨more, h1⟩ | ⟨-, h1, -⟩
    · exact k.learnt past op more h1
    · exact ⟨a, h1⟩

theorem Spread.seen_act (k : Spread s h) (r : Ran i s h) (l : Linked i s h) (g : Sound s)
    (a : Act i n m s h s' h') (hg : s'.Goes) :
    ∀ a, (∃ x ∈ s'.samples, x.ended = false ∧ x.by_ = some a) ∨
      (∃ x, h' = some x ∧ x.by_ = some a) →
    s'.interrupt.map (·.op) = some a ∨ s'.op = .reporting a ∨
      .effect (.reply a (.ok .reported)) ∈ s'.log := by
  have k1 := k.seen (hg.back a)
  have h1 := g.sampling
  have h2 : ∀ w, s.writing = some w → w.next.isStart = true ∨ w.next = .finished →
      s.op = .none ∧ s.samples = [] := fun w hw h =>
    have := g.idle_of (t := w.next) (by simp [thens, hw]) h
    ⟨this.op, this.samples⟩
  have h3 : ∀ x, h = some x → i = .receive x.op .ready → x.by_ = none := by
    intro x hx he
    cases hb : x.by_ with
    | none => rfl
    | some b =>
      have := (l.held (hg.back a) x hx).1 b hb
      exact absurd (r.aborted _ this.aborted) (r.brings _ (by rw [he]; rfl))
  have h4 := g.samples
  have h5 : ∀ w, s.writing = some w → ∀ op r l, w.next = .done op r l → s.op = .writing op :=
    fun w hw op r l h => g.done op r l (by simp [thens, hw, h])
  have h6 : ∀ w, s.writing = some w → ∀ b, w.next = .reported b → s.op = .reporting b :=
    fun w hw b h => g.reported b (by simp [thens, hw, h])
  clear k r l
  unfold Goes at hg
  acts a
  case report hi _ =>
    intro b hb
    rcases k1 b (hb.imp id (by rintro ⟨_, ⟨⟩, _⟩)) with h | h | h
    · simp only [hi, Option.map_some, Option.some.injEq] at h
      exact .inr (.inl (by rw [h]))
    · simp [*] at h
    · exact .inr (.inr h)
  all_goals try grind [isEngaged, canBeInterrupted, Pending.held, Then.isStart]

/-- Whoever is told late or with the report is told of the interrupt. -/
theorem Spread.tells (k : Spread s h) (l : Linked i s h) {a : Nat}
    (hw : (∃ x, h = some x ∧ x.by_ = some a ∧ s'.log = s.log ++
        [.effect (.reply x.op (.error .interrupted))] ∧ s.Goes ∧
          s.interrupt.map (·.op) ≠ some a ∧ s.op ≠ .reporting a) ∨
      s.op = .reporting a ∧ s.telling ≠ [] ∧
        s'.log = (s.log ++ [.effect (.reply a (.ok .reported))]) ++
          s.telling.map (fun op => .effect (.reply op (.error .interrupted)))) :
    ToldOf s'.log a := by
  rcases hw with ⟨x, hx, hb, hl, hg, h1, h2⟩ | ⟨ho, hn, hl⟩
  · exact ⟨s.log, x.op, [], hl, ((k.seen hg a (.inr ⟨x, hx, hb⟩)).resolve_left h1).resolve_left h2,
      .inl ((l.held hg x hx).1 a hb)⟩
  · obtain ⟨t, ts, ht⟩ := List.exists_cons_of_ne_nil hn
    have h1 := learns_report (log := s.log) (a := a) (ops := s.telling) (fun t ht b hc => by
      have := (l.telling t ht b hc).symm.trans ho; simpa using this)
      (s.log ++ [.effect (.reply a (.ok .reported))]) t
      (ts.map fun op => .effect (.reply op (.error .interrupted))) (by simp [ht])
    refine ⟨_, t, _, by rw [hl, ht]; rfl, ?_⟩
    rcases h1 with ⟨more, h1⟩ | ⟨-, h1, -⟩
    · have := congrArg List.length h1
      simp at this
    · exact h1

theorem Spread.untold_act (k : Spread s h) (r : Ran i s h) (l : Linked i s h) (g : Sound s)
    (d : ∀ op r l, .done op r l ∈ s.thens → r.plain = true)
    (a : Act i n m s h s' h') (hg : s'.Goes) : ∀ b, s'.Waited h' b →
      b ∈ s'.untold ∨ s'.interrupt.map (·.op) = some b ∨ ToldOf s'.log b := by
  have t := a.tellings g d
  have kt := fun b => k.tells l (a := b) (s' := s')
  have k1 := k.untold (hg.back a)
  have up : ∀ b, ToldOf s.log b → ToldOf s'.log b := fun b h => by
    obtain ⟨es, hl⟩ := t.log
    exact hl ▸ h.append es
  have hg0 := hg.back a
  have h1 := g.sampling
  have h2 : ∀ w, s.writing = some w → w.next.isStart = true ∨ w.next = .finished →
      s.op = .none ∧ s.samples = [] := fun w hw h =>
    have := g.idle_of (t := w.next) (by simp [thens, hw]) h
    ⟨this.op, this.samples⟩
  have h3 : ∀ x, h = some x → i = .receive x.op .ready → x.by_ = none := by
    intro x hx he
    cases hb : x.by_ with
    | none => rfl
    | some b =>
      have := (l.held (hg.back a) x hx).1 b hb
      exact absurd (r.aborted _ this.aborted) (r.brings _ (by rw [he]; rfl))
  have h4 := g.samples
  have h5 : ∀ w, s.writing = some w → ∀ op r l, w.next = .done op r l → s.op = .writing op :=
    fun w hw op r l h => g.done op r l (by simp [thens, hw, h])
  have h6 : ∀ w, s.writing = some w → ∀ b, w.next = .reported b → s.op = .reporting b :=
    fun w hw b h => g.reported b (by simp [thens, hw, h])
  have h7 := g.phase
  clear t k r l d
  unfold Goes at hg hg0
  unfold Waited at *
  generalize hT : ToldOf s'.log = T' at *
  cases a
  case tellLate x a _ _ _ _ _ _ _ =>
    subst hT
    intro b hw
    by_cases hx : b = a
    · subst hx
      exact .inr (.inr (kt b (.inl ⟨x, rfl, ‹_›, rfl, hg0, ‹_›, ‹_›⟩)))
    · rcases k1 b (hw.imp id (Or.imp id (by rintro ⟨_, ⟨⟩, _⟩))) with h | h | h
      · exact .inl (by
          show b ∈ St.without s.untold a
          simp [St.without, h, hx])
      · exact .inr (.inl h)
      · exact .inr (.inr (up b h))
  case reported x _ _ hx =>
    subst hT
    have ho := h6 _ hx x rfl
    intro b hw
    rcases hw with hw | ⟨hw, -⟩ | ⟨_, ⟨⟩, _⟩
    · rcases k1 b (.inl hw) with h | h | h
      · by_cases ht : s.telling = []
        · exact .inl (by
            show b ∈ if s.telling = [] then _ else _
            rwa [ite_eq_left ht])
        · by_cases hb : b = x
          · subst hb
            exact .inr (.inr (kt b (.inr ⟨ho, ht, by
              simp [tell, say, endReport, sayAll, landWrite]⟩)))
          · exact .inl (by
              show b ∈ if s.telling = [] then _ else _
              rw [ite_eq_right ht]
              simp [St.without, h, hb])
      · exact .inr (.inl h)
      · exact .inr (.inr (up b h))
    · simp [endReport, sayAll] at hw
  case report hi _ =>
    intro b hw
    rcases hw with hw | ⟨hw, -⟩ | ⟨_, ⟨⟩, _⟩
    · rcases k1 b (.inl hw) with h | h | h
      · exact .inl (List.mem_append_left _ h)
      · simp only [hi, Option.map_some, Option.some.injEq] at h
        exact .inl (List.mem_append_right _ (by simp [h]))
      · exact .inr (.inr (up b h))
    · cases hw
      exact .inl (List.mem_append_right _ (by simp))
  all_goals
    clear kt hT
    try cases ‹Lost _ _ _ _›
  all_goals
    try forms
    try grind [isEngaged, canBeInterrupted, Pending.held, Then.isStart, isToBeTold, InPhase, Idle]

end State
end Machine
