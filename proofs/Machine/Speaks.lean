import Machine.Verdicts
import Machine.Concerns
import Machine.Excused

/-!
# Which replies an action gives, and which it puts off
-/

namespace Machine

open History

/-- The event is no write, and nothing begins with it. -/
def Event.isMute : Event → Bool
  | .effect (.run _) | .effect (.startCall _ _) | .effect (.write _) => false
  | _ => true

theorem Event.isMute.mute {e : Event} (h : e.isMute = true) (op : Nat) : e.Mute op := by
  unfold Event.isMute at h
  split at h <;> simp_all [Event.Mute]

namespace State

variable {i : Input} {n m : Nat} {s s' : State} {h h' : Option Held}

/-- Once the write for `next` is durable, the operation `t` is answered `r`. -/
def Says (s : State) (next : Then) (t : Nat) (r : Reply) : Prop :=
  (∃ l, next = .done t r l) ∧ s.dropped = false ∨
    (∃ a, next = .reported a) ∧ t ∈ s.telling ∧ r = .error .interrupted

/-- Why an action answers the ticket `t` with `r`. -/
def Speaks (i : Input) (s : State) (h : Option Held) (failed : Bool) (t : Nat) (r : Reply) :
    Prop :=
  NoBegin (brought s.log) t ∨ (r = .error .dropped ∨ r = .error .closed) ∧ i = .returned ∨
    r = .error .journal ∧ failed = true ∨
    (∃ x, h = some x ∧ x.op = t ∧ (s.May i x r ∨ r = .error .interrupted ∧ i.reports = true ∧
      s.failed = false ∧ s.stop = none ∧ x.by_.isSome)) ∨
    i = .written .durable ∧ ∃ w, s.writing = some w ∧
      (s.Says w.next t r ∨ w.next = .sampled t ∧ r = .ok .completed)

theorem _root_.Machine.Act.speaks (a : Act i n m s h s' h') (p : Placed (brought s.log) i s h) :
    ∃ es, s'.log = s.log ++ es ∧ ((∀ e ∈ es, e.isEffect ∧ e.isMute = true ∧
      ∀ t r, e = .effect (.reply t r) → s.Speaks i h s'.failed t r) ∨
      (∃ t, es = [.effect (.run t)] ∧ s.op = .none) ∨
      (∃ t c, es = [.effect (.startCall t c)] ∧ ∃ max, s.op = .dispatch t max) ∨
      ∃ w rest, es = [.effect (.write w.items)] ∧ s.writing = none ∧ s.queue = w :: rest ∧
        s'.queue = rest ∧ s'.writing.map (·.next) = some w.next) := by
  have k0 : ∀ t, i.ticket = some t → (∀ q, i ≠ .begin t q) → NoBegin (brought s.log) t :=
    fun t h1 h2 => ⟨i, p.own t h1, h2⟩
  have k1 := fun x hx t ht => (p.thens x hx t ht).noBegin
  have k6 : ∀ w, s.writing = some w → ∀ t ∈ w.next.owed, NoBegin (brought s.log) t :=
    fun w hw => k1 _ (by simp [thens, hw])
  have k7 : ∀ w ∈ s.queue, ∀ t ∈ w.next.owed, NoBegin (brought s.log) t :=
    fun w hw => k1 _ (List.mem_append_right _ (List.mem_map_of_mem hw))
  have k2 := fun w hw => (p.waits w hw).1
  have k3 := fun r hr => (p.resume r hr).noBegin
  have k4 := fun x hx => (p.interrupt x hx).noBegin
  have k5 := fun m hm => (p.marks m hm).noBegin
  replace k2 : ∀ w ∈ s.waits, NoBegin (brought s.log) w.op := fun w hw => ⟨_, k2 w hw, by simp⟩
  clear p k1
  unfold Speaks Says
  generalize NoBegin (brought s.log) = B at *
  acts a
  case startContext => exact ⟨_, rfl, .inr (.inl ⟨_, rfl, (‹_ ∧ (_ ∨ _)›).1⟩)⟩
  case startCall => exact ⟨_, rfl, .inr (.inl ⟨_, rfl, (‹_ ∧ (_ ∨ _)›).1⟩)⟩
  case startSample => exact ⟨_, rfl, .inr (.inl ⟨_, rfl, (‹_ ∧ (_ ∨ _)›).1⟩)⟩
  case startOne ho _ _ _ _ => exact ⟨_, rfl, .inr (.inr (.inl ⟨_, _, rfl, _, ho⟩))⟩
  case write hw hq _ => exact ⟨_, rfl, .inr (.inr (.inr ⟨_, _, rfl, hw, hq, rfl, rfl⟩))⟩
  case recorded hw =>
    have := k6 _ hw
    exact ⟨_, rfl, .inl (by simp_all [Event.isEffect, Event.isMute])⟩
  case called op _ _ hw =>
    have := k6 _ hw
    refine ⟨_, rfl, .inl ?_⟩
    cases op <;> simp_all [Event.isEffect, Event.isMute]
  case reported hi _ hw =>
    have := k6 _ hw
    refine ⟨_, by simp only [List.append_assoc]; rfl, .inl ?_⟩
    simp only [Then.owed_reported, List.mem_singleton, forall_eq] at this
    simp only [List.map_map, List.mem_append, List.mem_singleton, List.mem_map, Function.comp]
    rintro e (rfl | ⟨t, ht, rfl⟩)
    · exact ⟨rfl, rfl, fun _ _ h => by cases h; exact .inl this⟩
    · refine ⟨rfl, rfl, fun _ _ h => ?_⟩
      cases h
      exact .inr (.inr (.inr (.inr ⟨hi, _, hw, .inl (.inr ⟨⟨_, rfl⟩, ht, rfl⟩)⟩)))
  case lost.journal next _ _ _ _ _ hw =>
    have h1 := k6 _ hw
    clear k0 k6 k7 k3 k4 k5 k2
    exact ⟨_, rfl, .inl (by cases next <;> grind [Event.isEffect, Event.isMute, Then.owed])⟩
  case lost.illegal next _ _ _ _ _ _ _ hq _ =>
    have h1 := k7 _ (hq ▸ List.mem_cons_self ..)
    clear k0 k6 k7 k3 k4 k5 k2
    exact ⟨_, rfl, .inl (by cases next <;> grind [Event.isEffect, Event.isMute, Then.owed])⟩
  case refusedStart hn _ _ hw =>
    have h1 := k6 _ hw
    refine ⟨_, by simp only [List.append_assoc]; rfl, .inl ?_⟩
    rcases hn with rfl | rfl <;> simp at h1 <;> grind [Event.isEffect, Event.isMute]
  all_goals first
    | exact ⟨[], (List.append_nil _).symm, .inl (by simp)⟩
    | (refine ⟨_, by (try simp only [List.append_assoc]); rfl, .inl ?_⟩
       grind [Event.isEffect, Event.isMute, Then.owed, Input.ticket]; done)

/-- The write that an action queues, or that it lets another wait for, will answer `t` with `r`. -/
inductive Puts (i : Input) (s : State) (h : Option Held) (t : Nat) : Reply → Prop
  | own {x : Held} : h = some x → x.op = t → i.reports = true → s.op = .none →
    s.stop = none ∧ s.interrupt = none ∧ i.goesOn = false ∨
      x.request.any Request.isWrite = true →
    Puts i s h t (.ok .completed)
  | interrupt {x : Held} : h = some x → x.op = t → i.reports = true → s.stop = none →
    s.op = .none ∧ s.interrupt.isSome ∧ x.request.any Request.isAside = false ∨
      (∃ y, s.op = .reporting y) →
    Puts i s h t (.error .interrupted)
  | stop {max : Nat} {cause : Cause} : i.goesOn = true → s.op = .dispatch t max → s.calls = [] →
    s.dropped = false → s.stop = some cause → Puts i s h t (.error (.stopped cause))

theorem _root_.Machine.Act.defers (a : Act i n m s h s' h') (g : Sound s) {u : Then} {t : Nat}
    {r : Reply} (hs : s'.Says u t r) :
    (u ∈ s'.queue.map (·.next) → u ∈ s.queue.map (·.next) ∧ s.Says u t r ∨
      s.Puts i h t r ∧ s'.log = s.log) ∧
    (s'.writing.map (·.next) = some u → s.writing.map (·.next) = some u ∧ s.Says u t r ∨
      (∃ w rest, s.queue = w :: rest ∧ w.next = u ∧ s.writing = none ∧
        s'.log = s.log ++ [.effect (.write w.items)] ∧ s.Says u t r) ∨
      s.Puts i h t r ∧ s'.log = s.log ∧ ∃ y, s.op = .reporting y) := by
  have g1 : ∀ w, s.writing = some w → (∀ op r l, w.next = .done op r l → s.op = .writing op) ∧
      ∀ op, w.next = .reported op → s.op = .reporting op := fun w hw =>
    ⟨fun op r l h => g.done op r l (by simp [thens, hw, h]),
      fun op h => g.reported op (by simp [thens, hw, h])⟩
  have g2 : ∀ u ∈ s.queue.map (·.next), (∀ op r l, u = .done op r l → s.op = .writing op) ∧
      ∀ op, u = .reported op → s.op = .reporting op := fun w hw =>
    ⟨fun op r l h => g.done op r l (h ▸ List.mem_append_right _ hw),
      fun op h => g.reported op (h ▸ List.mem_append_right _ hw)⟩
  have g3 := g.telling
  have g4 := g.dropped
  have g5 : ∀ w, s.writing = some w → w.next.isEnd = true →
      ∀ u ∈ s.queue.map (·.next), u.isEnd = false := fun w hw h => by
    have := g.ends
    simp only [thens, hw, Option.map_some, Option.toList_some, List.singleton_append,
      List.countP_cons, h, ite_true] at this
    have h0 : (s.queue.map (·.next)).countP (·.isEnd) = 0 := by split at this <;> omega
    exact fun u hu => by simpa using List.countP_eq_zero.mp h0 u hu
  have g6 : ∀ w rest, s.queue = w :: rest → w.next.isEnd = true →
      ∀ u ∈ rest.map (·.next), u.isEnd = false := fun w rest hw h => by
    have := g.ends
    simp only [thens, hw, List.map_cons, List.countP_append, List.countP_cons, h, ite_true] at this
    have h0 : (rest.map (·.next)).countP (·.isEnd) = 0 := by split at this <;> omega
    exact fun u hu => by simpa using List.countP_eq_zero.mp h0 u hu
  clear g
  have reports := @Input.goesOn_reports i
  have ends : ∀ op, i.ends op → i.reports = true := fun op h => by
    cases i <;> first | rfl | exact h.elim
  unfold Says at *
  acts a
  case writeLast x _ _ hi _ hs' _ _ ho _ _ c =>
    have hd : s.dropped = false := by grind
    have hc : s.stop = none ∧ s.interrupt = none ∧ i.goesOn = false ∨
        x.request.any Request.isWrite = true := by
      rcases hs' with ⟨h1, h2⟩ | h
      · cases c with
        | push h3 => exact .inr (by rw [h3]; rfl)
        | checkpoint h3 =>
          exact h3.symm.imp (fun h => ⟨h1, h2, by rw [h]; rfl⟩) fun h => by rw [h]; rfl
        | reply h3 => exact .inl ⟨h1, h2, by rw [h3]; rfl⟩
      · exact .inr h.1
    have hr : i.reports = true := hi.elim (fun h => reports h.2) (ends _)
    refine ⟨fun h => ?_, fun h => .inl ⟨h, hs⟩⟩
    rw [List.map_append, List.mem_append] at h
    refine h.imp (fun h => ⟨h, hs⟩) fun h => ?_
    simp only [List.map_cons, List.map_nil, List.mem_singleton] at h
    subst h
    rcases hs with ⟨⟨l, h⟩, -⟩ | ⟨⟨_, h⟩, -⟩
    · cases h
      exact ⟨.own rfl rfl hr ho hc, trivial⟩
    · cases h
  case report hr hb _ _ hs' ho hd hx _ =>
    have ht : s.telling = [] := by
      cases h : s.telling with
      | nil => rfl
      | cons _ _ => obtain ⟨_, h⟩ := g3 (by simp [h]); simp [ho] at h
    refine ⟨fun h => ?_, fun h => ?_⟩
    · rw [List.map_append, List.mem_append] at h
      rcases h with h | h
      · refine .inl ⟨h, ?_⟩
        rcases hs with hs | ⟨⟨_, rfl⟩, -⟩
        · exact .inl hs
        · cases ho.symm.trans ((g2 _ h).2 _ rfl)
      · simp only [List.map_cons, List.map_nil, List.mem_singleton] at h
        subst h
        rcases hs with ⟨⟨l, h⟩, -⟩ | ⟨-, h, rfl⟩
        · cases h
        · rw [ht, List.nil_append, List.mem_singleton] at h
          exact .inr ⟨.interrupt rfl h.symm hr hs' (.inl ⟨ho, by simp [hx], hb.2⟩), trivial⟩
    · refine .inl ⟨h, ?_⟩
      rcases hs with hs | ⟨⟨_, rfl⟩, -⟩
      · exact .inl hs
      · obtain ⟨w, hw, h⟩ := Option.map_eq_some_iff.mp h
        cases ho.symm.trans ((g1 _ hw).2 _ h)
  case tellAlso hr _ _ hs' ho _ =>
    rcases hs with hs | ⟨hu, ht, rfl⟩
    · exact ⟨fun h => .inl ⟨h, .inl hs⟩, fun h => .inl ⟨h, .inl hs⟩⟩
    · rcases List.mem_append.mp ht with ht | ht
      · exact ⟨fun h => .inl ⟨h, .inr ⟨hu, ht, rfl⟩⟩, fun h => .inl ⟨h, .inr ⟨hu, ht, rfl⟩⟩⟩
      · have := Puts.interrupt (t := t) rfl (List.mem_singleton.mp ht).symm hr hs' (.inr ⟨_, ho⟩)
        exact ⟨fun _ => .inr ⟨this, trivial⟩, fun _ => .inr (.inr ⟨this, trivial, _, ho⟩)⟩
  case dropTold =>
    have : (∃ l, u = .done t r l) ∧ s.dropped = false ∨
        (∃ a, u = .reported a) ∧ t ∈ s.telling ∧ r = .error .interrupted :=
      hs.imp id fun h => ⟨h.1, (List.mem_filter.mp h.2.1).1, h.2.2⟩
    exact ⟨fun h => .inl ⟨h, this⟩, fun h => .inl ⟨h, this⟩⟩
  case answerOpen hr ho hc _ _ _ =>
    refine ⟨fun h => ?_, fun h => .inl ⟨h, hs⟩⟩
    rw [List.map_append, List.mem_append] at h
    refine h.imp (fun h => ⟨h, hs⟩) fun h => ?_
    simp only [List.map_cons, List.map_nil, List.mem_singleton] at h
    subst h
    rcases hs with ⟨⟨l, h⟩, hd⟩ | ⟨⟨_, h⟩, -⟩
    · cases h
      obtain ⟨cause, hs, rfl⟩ := hr.2.2 hd
      exact ⟨.stop hr.2.1 ho hc hd hs, trivial⟩
    · cases h
  case dispatchedUnheard ho _ _ _ =>
    rcases hs with ⟨⟨l, rfl⟩, -⟩ | hs
    · refine ⟨fun h => ?_, fun h => ?_⟩
      · cases ho.symm.trans ((g2 _ h).1 _ _ _ rfl)
      · obtain ⟨w, hw, h⟩ := Option.map_eq_some_iff.mp h
        cases ho.symm.trans ((g1 _ hw).1 _ _ _ h)
    · exact ⟨fun h => .inl ⟨h, .inr hs⟩, fun h => .inl ⟨h, .inr hs⟩⟩
  case lost.journal next _ _ _ _ _ hw =>
    have h1 := g5 _ hw
    refine ⟨fun h => .inl ⟨h, ?_⟩, fun h => by cases h⟩
    cases next <;> first
      | exact hs
      | (have := h1 rfl _ h
         rcases hs with ⟨⟨_, rfl⟩, -⟩ | ⟨⟨_, rfl⟩, -⟩ <;> cases this)
  case lost.illegal next _ _ _ _ _ _ _ hq _ =>
    have h1 := g6 _ _ hq
    refine ⟨fun h => .inl ⟨hq ▸ List.mem_cons_of_mem _ h, ?_⟩, fun h => by simp [*] at h⟩
    cases next <;> first
      | exact hs
      | (have := h1 rfl _ h
         rcases hs with ⟨⟨_, rfl⟩, -⟩ | ⟨⟨_, rfl⟩, -⟩ <;> cases this)
  case lostQueued w _ _ _ _ hq =>
    have h1 := g6 _ _ hq
    refine ⟨fun h => .inl ⟨hq ▸ List.mem_cons_of_mem _ h, ?_⟩, fun h => by simp [*] at h⟩
    cases hn : w.next <;> rw [hn] at hs h1 <;> first
      | exact hs
      | (have := h1 rfl _ h
         rcases hs with ⟨⟨_, rfl⟩, -⟩ | ⟨⟨_, rfl⟩, -⟩ <;> cases this)
  case done hw =>
    refine ⟨fun h => ?_, fun h => by cases h⟩
    have := g5 _ hw rfl _ h
    rcases hs with ⟨⟨_, rfl⟩, -⟩ | ⟨⟨_, rfl⟩, -⟩ <;> cases this
  all_goals (constructor <;> grind [State.ending])

end State
end Machine
