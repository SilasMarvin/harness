import Machine.Interrupts
import Machine.Hears

/-!
# Where the state holds an interrupt that was accepted
-/

namespace Machine

open History

/-- The input is an interrupt. -/
def Input.isInterrupt : Input → Bool
  | .interrupt _ _ | .interruptDelivery _ _ _ => true
  | _ => false

theorem brought_append (a b : List Event) (t : Nat) :
    brought (a ++ b) t = (brought a t).or (brought b t) := by simp [brought, List.findSome?_append]

theorem brought_effects {log es : List Event} (h : ∀ e ∈ es, e.isEffect) (t : Nat) :
    brought (log ++ es) t = brought log t := by
  have : brought es t = none := by
    simp only [brought, List.findSome?_eq_none_iff]
    intro e he
    have := h e he
    cases e <;> simp_all [Event.isEffect]
  rw [brought_append, this, Option.or_none]

theorem brought_mem {log : List Event} {t : Nat} {i : Input} (h : brought log t = some i) :
    .input i ∈ log ∧ i.ticket = some t := by
  obtain ⟨e, he, h⟩ := List.exists_of_findSome?_eq_some h
  split at h
  · split at h <;> simp_all
  · simp at h

theorem brought_none {log : List Event} {t : Nat} (h : ∀ i, .input i ∈ log → i.ticket ≠ some t) :
    brought log t = none := by
  simp only [brought, List.findSome?_eq_none_iff]
  intro e he
  split
  · rename_i i
    simp [h i he]
  · rfl

/-- The ticket `t` is that of an interrupt. -/
def IsInterrupt (log : List Event) (t : Nat) : Prop :=
  ∃ i, brought log t = some i ∧ i.isInterrupt = true

theorem Accepted.isInterrupt {log : List Event} {t : Nat} (k : Accepted log t) :
    IsInterrupt log t := by
  rcases k.interrupt with ⟨_, h⟩ | ⟨_, _, h, -⟩ <;> exact ⟨_, h, rfl⟩

namespace State

variable {i : Input} {n m : Nat} {s s' : State} {h h' : Option Held}

/-- `P` holds of every ticket that has no answer, but for those of interrupts. -/
structure Others (P : Nat → Prop) (s : State) (h : Option Held) : Prop where
  held : ∀ x, h = some x → P x.op
  resume : ∀ r, s.resume = some r → P r.op
  thens : ∀ u ∈ s.thens, u.isEnd = false → ∀ t ∈ u.owed, P t
  op : ∀ t, s.dropped = false → s.op.ticket = some t → P t
  pending : ∀ p ∈ s.pending, p.dropped = false → P p.op
  samples : ∀ x ∈ s.samples, P x.op
  waits : ∀ w ∈ s.waits, P w.op
  telling : ∀ t ∈ s.telling, P t

/-- Where the interrupts are that have no answer. -/
def Holds (s : State) (t : Nat) : Prop :=
  s.interrupt.map (·.op) = some t ∨ .reported t ∈ s.thens ∨ ∃ m ∈ s.marks, m.interrupt.op = t

theorem Others.owed {P : Nat → Prop} (k : Others P s h) {t : Nat} (ht : t ∈ s.owed h) :
    P t ∨ s.Holds t := by
  obtain ⟨k1, k2, k3, k4, k5, k6, k7, k8⟩ := k
  unfold State.owed at ht
  unfold Holds
  simp only [List.mem_append] at ht ⊢
  rcases ht with ((((((((ht | ht) | ht) | ht) | ht) | ht) | ht) | ht) | ht) | ht
  · simp at ht; obtain ⟨x, hx, rfl⟩ := ht; exact .inl (k1 x hx)
  · simp at ht; obtain ⟨x, hx, rfl⟩ := ht; exact .inl (k2 x hx)
  · obtain ⟨u, hu, ht⟩ := List.mem_flatMap.mp ht
    by_cases he : u.isEnd = true
    · cases u <;> simp [Then.isEnd] at he ht
      subst ht
      exact .inr (.inr (.inl hu))
    · exact .inl (k3 u hu (by simpa using he) t ht)
  · unfold opOwed at ht; split at ht <;> simp at ht
    rename_i hd
    exact .inl (k4 t (by simpa using hd) ht)
  · simp [pendingOwed] at ht
    obtain ⟨p, h1, h2⟩ := ht
    exact .inl (h2.2 ▸ k5 p h1 h2.1)
  · simp at ht; obtain ⟨x, hx, rfl⟩ := ht; exact .inl (k6 x hx)
  · simp at ht; obtain ⟨x, hx, rfl⟩ := ht; exact .inl (k7 x hx)
  · exact .inr (.inl (by simpa using ht))
  · exact .inr (.inr (.inr (by simpa using ht)))
  · exact .inl (k8 t ht)

theorem Others.act {P : Nat → Prop} (k : Others P s h) (a : Act i n m s h s' h') :
    Others P s' h' := by
  obtain ⟨k1, k2, k3, k4, k5, k6, k7, k8⟩ := k
  refine ⟨?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_⟩
  · acts a
    case started hn _ hw =>
      rintro x ⟨⟩
      refine k3 _ (by rw [hw]; exact List.mem_cons_self ..) ?_ _ ?_ <;>
        rcases hn with rfl | rfl <;> simp [Then.isEnd]
    all_goals try grind [Op.ticket, Pending.held]
  · clear k3 k4 k5 k6 k7 k8
    acts a
    case resume hp => have := planned_op hp; grind
    all_goals try grind
  · clear k4 k5 k6 k7 k8
    acts a
    all_goals try grind [Then.isEnd, Then.owed]
  · clear k3 k6 k7 k8 k2
    acts a
    case returned => cases s.op <;> simp_all [Op.ticket]
    all_goals try grind [Op.ticket]
  · clear k3 k4 k2 k6 k7 k8
    acts a
    case returned => intro p hp hd; simp [dropAll_dropped p hp] at hd
    all_goals try grind [Pending.drop, Pending.held]
  · clear k3 k4 k5 k2 k7 k8
    acts a <;> try grind
  · clear k3 k4 k5 k6 k2 k8
    acts a <;> try grind
  · clear k3 k4 k5 k6 k7 k2
    acts a <;> try grind [St.without]

/-- The ticket `t` was brought by something else than an interrupt. -/
def Asked (log : List Event) (t : Nat) : Prop :=
  ∃ i, brought log t = some i ∧ i.isInterrupt = false

/-- What the log says of the tickets that wait. -/
structure Posted (i : Input) (s : State) (h : Option Held) : Prop where
  dated : ∀ j, .input j ∈ s.log → ∀ t, j.ticket = some t → t ≤ s.ticket
  others : Others (Asked s.log) s h
  marks : ∀ m ∈ s.marks, brought s.log m.interrupt.op =
    some (.interruptDelivery m.interrupt.op m.delivery m.interrupt.note)
  /-- An interrupt that is noted is of a delivery not taken, unless that was taken just now. -/
  ahead : ∀ m ∈ s.marks, s.taken < m.delivery ∨
    ∃ op, i = .receive op .take ∧ op ∈ replies s.log ∧ s.taken = m.delivery
  distinct : (s.marks.map (·.delivery)).Nodup

theorem Others.mono {P Q : Nat → Prop} (k : Others P s h) (f : ∀ t, P t → Q t) : Others Q s h :=
  ⟨fun x h => f _ (k.held x h), fun r h => f _ (k.resume r h), fun u h e t ht =>
    f _ (k.thens u h e t ht), fun t d h => f _ (k.op t d h), fun p h d => f _ (k.pending p h d),
    fun x h => f _ (k.samples x h), fun w h => f _ (k.waits w h), fun t h => f _ (k.telling t h)⟩

theorem Posted.new (keepParked : Bool) : Posted i (.new keepParked) none := by
  refine ⟨?_, ⟨?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_⟩, ?_, ?_, ?_⟩ <;>
    simp [State.new, thens, Op.ticket]

/-- A ticket in hand has no answer. -/
theorem Answers.held (k : Answers s h) {x : Held} (hx : h = some x) :
    x.op ∈ admitted s.log ∧ x.op ∉ replies s.log := by
  have h1 := k.all x.op
  have h2 := List.nodup_iff_count.mp (admitted_distinct s.log).1 x.op
  rw [List.count_append] at h1
  have h3 : 0 < (s.owed h).count x.op := List.count_pos_iff.mpr (by simp [owed, hx])
  exact ⟨List.count_pos_iff.mp (by omega), fun h => by have := List.count_pos_iff.mpr h; omega⟩

theorem Posted.act (k : Posted i s h) (c : Answers s h) (a : Act i n m s h s' h')
    (hi : i.isInterrupt = false) : Posted i s' h' := by
  obtain ⟨es, hl, he⟩ := a.returns
  have hb : ∀ t, brought s'.log t = brought s.log t := fun t => by rw [hl, brought_effects he]
  obtain ⟨k1, k2, k3, k4, k5⟩ := k
  refine ⟨?_, ?_, ?_, ?_, ?_⟩
  · rw [hl, a.ticket]
    intro j hj
    refine k1 j ((List.mem_append.mp hj).resolve_right fun h => ?_)
    simpa [Event.isEffect] using he _ h
  · rw [show Asked s'.log = Asked s.log by funext t; simp only [Asked, hb]]
    exact k2.act a
  · simp only [hb]
    clear hb hl he k2 k4
    acts a
    case mark hi' _ _ _ _ _ _ _ => simp [hi', Input.isInterrupt] at hi
    all_goals try grind
  · have h1 : ∀ op, op ∈ replies s.log → op ∈ replies s'.log := fun op h => by
      rw [hl, replies_append]; exact List.mem_append_left _ h
    have h2 : ∀ x, h = some x → x.op ∉ replies s.log := fun x hx => (c.held hx).2
    generalize hr : replies s'.log = R at h1 ⊢
    clear hb hl he k2 k3 k1
    acts a
    case takeDelivery x _ _ _ =>
      have hr : R = replies s.log ++ [x.op] := by rw [← hr]; simp
      grind
    all_goals (clear hr; try grind)
  · clear hb hl he k2 k3 k4
    acts a <;> try grind

/-- What the kernel does with an interrupt `i` that it takes. -/
inductive Met (i : Input) (s : State) : State → Prop
  | told {op : Nat} {r : Reply} : i.ticket = some op →
    (r = .ok .ignored ∨ (∃ rule, r = invalid rule) ∨ r = .error .unknownDelivery) →
    Met i s (s.tell op r)
  | noted {op delivery : Nat} {note : Option Msg} : i = .interruptDelivery op delivery note →
    s.taken < delivery → (∀ m ∈ s.marks, m.delivery ≠ delivery) → s.canBeInterrupted = true →
    Met i s { s with marks := s.marks ++ [⟨delivery, ⟨op, note⟩⟩] }
  | accepted {op : Nat} {note : Option Msg} :
    i = .interrupt op note ∧ s.untold = [] ∨
      (∃ delivery, i = .interruptDelivery op delivery note ∧ delivery ≤ s.taken ∧
        s.served < delivery) →
    s.interrupt = none → s.canBeInterrupted = true →
    Met i s (({ s with interrupt := some ⟨op, note⟩ } : State).abort .cancelled)

theorem take_met (s : State) (hi : i.isInterrupt = true) : Met i s (s.take i) := by
  cases i <;> simp only [Input.isInterrupt, Bool.false_eq_true] at hi
  case interrupt op note =>
    simp only [take]
    split
    · exact .told rfl (.inr (.inl ⟨_, rfl⟩))
    split
    · exact .told rfl (.inl rfl)
    · rename_i h
      simp only [not_or, Classical.not_not] at h
      unfold interruptWork
      split
      · exact .told rfl (.inl rfl)
      · exact .accepted (.inl ⟨rfl, h.2.2.2⟩) (by simpa using ‹¬ s.interrupt.isSome = true›)
          h.2.2.1
  case interruptDelivery op delivery note =>
    simp only [take, interruptDelivery]
    split
    · exact .told rfl (.inr (.inl ⟨_, rfl⟩))
    split
    · exact .told rfl (.inr (.inr rfl))
    split
    · exact .told rfl (.inl rfl)
    rename_i h
    simp only [not_or, Classical.not_not, Nat.not_le] at h
    split
    · unfold interruptWork
      split
      · exact .told rfl (.inl rfl)
      · exact .accepted (.inr ⟨_, rfl, ‹_›, h.2.1⟩)
          (by simpa using ‹¬ s.interrupt.isSome = true›) h.1
    · exact .noted rfl (by omega) (by simpa using h.2.2) h.1

/-- The noted interrupt of the delivery that is taken is the only one that goes. -/
theorem takeDelivery_marks (op : Nat) : (s.takeDelivery op).taken = s.taken + 1 ∧
    ∀ m ∈ (s.takeDelivery op).marks, m.delivery ≠ s.taken + 1 := by
  have h : ∀ (ms : List Mark) (t : State), (ms.foldl takeMark t).marks =
      t.marks ++ ms.filter (·.delivery ≠ t.taken) ∧ (ms.foldl takeMark t).taken = t.taken := by
    intro ms
    induction ms with
    | nil => simp
    | cons m ms ih =>
      intro t
      rw [List.foldl_cons, (ih _).1, (ih _).2]
      have : (t.takeMark m).taken = t.taken ∧ (t.takeMark m).marks =
          t.marks ++ if m.delivery = t.taken then [] else [m] := by
        unfold takeMark interruptWork
        split
        · split
          · simp [tell, say]
          · have := abort_keeps (s := { t with interrupt := some m.interrupt }) .cancelled
            simp [this.1, this.2.2.1]
        · simp
      rw [this.1, this.2]
      by_cases hm : m.delivery = t.taken <;> simp [hm]
  unfold takeDelivery
  refine ⟨(h _ _).2, fun m hm => ?_⟩
  rw [(h _ _).1] at hm
  exact of_decide_eq_true
    (List.mem_filter.mp ((List.mem_append.mp hm).resolve_left (by simp [tell, say]))).2

theorem Posted.input (k : Posted .deliver s none) (hs : ¬ s.Stale i) (j : Input) :
    Posted j (s.arrive i) none := by
  obtain ⟨k1, k2, k3, k4, k5⟩ := k
  have hb : ∀ {t x}, brought s.log t = some x → brought (s.arrive i).log t = some x := fun h => by
    simp only [arrive]; rw [brought_append, h]; rfl
  refine ⟨fun x hx t ht => ?_, ?_, fun m hm => hb (k3 m hm), fun m hm => .inl ?_, k5⟩
  · rcases List.mem_append.mp hx with hx | hx
    · exact Nat.le_trans (k1 x hx t ht) (Stale.grows hs)
    · simp only [List.mem_singleton, Event.input.injEq] at hx
      subst hx
      simp [arrive, ht]
  · exact Others.mono (s := s.arrive i) ⟨k2.held, k2.resume, k2.thens, k2.op, k2.pending,
      k2.samples, k2.waits, k2.telling⟩ fun t ⟨x, h1, h2⟩ => ⟨x, hb h1, h2⟩
  · exact (k4 m hm).resolve_right (by simp)

/-- The ticket of an input that is taken was brought by it. -/
theorem Posted.brings (k : Posted .deliver s none) (hs : ¬ s.Stale i) {t : Nat}
    (ht : i.ticket = some t) : brought (s.arrive i).log t = some i := by
  simp only [arrive]
  rw [brought_append, brought_none (log := s.log) fun j hj h => ?_]
  · simp [brought, ht]
  · have := k.dated j hj t h
    have := Stale.newer hs ht
    omega

theorem Posted.arrive (k : Posted .deliver s none) (hs : ¬ s.Stale i)
    (hi : i.isInterrupt = false) : Posted i (s.arrive i) i.held := by
  have h := k.input hs i
  refine ⟨h.dated, ⟨fun x hx => ⟨i, k.brings hs ?_, hi⟩, h.others.resume, h.others.thens,
    h.others.op, h.others.pending, h.others.samples, h.others.waits, h.others.telling⟩, h.marks,
    h.ahead, h.distinct⟩
  have := input_held i
  rw [hx] at this
  cases ht : i.ticket <;> simp [ht] at this ⊢
  exact this.symm

theorem Posted.meet {u : State} (k : Posted .deliver s none) (hs : ¬ s.Stale i)
    (a : Met i (s.arrive i) u) : Posted .deliver u none := by
  have h := k.input hs .deliver
  obtain ⟨es, hl, he⟩ : ∃ es, u.log = (s.arrive i).log ++ es ∧ ∀ e ∈ es, e.isEffect := by
    cases a
    · exact ⟨_, rfl, by simp [Event.isEffect]⟩
    · exact ⟨[], by simp, by simp⟩
    · simp only [abort, abortSamples, abortOp, abortCalls_eq, sayAll, List.append_assoc]
      refine ⟨_, rfl, ?_⟩
      grind [Event.isEffect]
  have hb : ∀ t, brought u.log t = brought (s.arrive i).log t := fun t => by
    rw [hl, brought_effects he]
  have hd : ∀ j, .input j ∈ u.log → .input j ∈ (s.arrive i).log := fun j hj => by
    rw [hl] at hj
    refine (List.mem_append.mp hj).resolve_right fun h => ?_
    simpa [Event.isEffect] using he _ h
  have ha : Asked u.log = Asked (s.arrive i).log := by funext t; simp only [Asked, hb]
  have h4 := fun t => k.brings (i := i) hs (t := t)
  obtain ⟨h1, ⟨o1, o2, o3, o4, o5, o6, o7, o8⟩, h2, h3, h5⟩ := h
  cases a with
  | told => exact ⟨fun j hj => h1 j (hd j hj), ha ▸ ⟨o1, o2, o3, o4, o5, o6, o7, o8⟩,
      fun m hm => by rw [hb]; exact h2 m hm,
        fun m hm => .inl ((h3 m hm).resolve_right (by simp)), h5⟩
  | noted hi h6 h7 =>
    refine ⟨h1, ⟨o1, o2, o3, o4, o5, o6, o7, o8⟩, ?_, ?_, ?_⟩
    · intro m hm
      rcases List.mem_append.mp hm with hm | hm
      · exact h2 m hm
      · cases List.mem_singleton.mp hm
        exact hi ▸ h4 _ (by rw [hi]; rfl)
    · intro m hm
      rcases List.mem_append.mp hm with hm | hm
      · exact h3 m hm
      · cases List.mem_singleton.mp hm
        exact .inl h6
    · rw [List.map_append, List.nodup_append]
      refine ⟨h5, by simp, ?_⟩
      rintro _ hd e he rfl
      obtain ⟨m, hm, rfl⟩ := List.mem_map.mp hd
      exact h7 m hm (by simpa using he)
  | accepted =>
    refine ⟨?_, ha ▸ ?_, by simpa only [hb, (abort_keeps _).1] using h2, ?_, ?_⟩
    · intro j hj
      have : ∀ c, (State.abort { s.arrive i with interrupt := some ⟨‹Nat›, ‹Option Msg›⟩ }
        c).ticket = (s.arrive i).ticket := fun c => by
          simp [abort, abortSamples, abortOp, abortCalls_eq, sayAll]
      rw [this]
      exact h1 j (hd j hj)
    · simp only [abort, abortSamples, abortOp, abortCalls_eq, sayAll]
      refine ⟨o1, o2, o3, ?_, o5, ?_, o7, o8⟩
      · intro t hd ht
        refine o4 t hd ?_
        generalize (s.arrive i).op = o at ht ⊢
        cases o <;> exact ht
      · intro x hx
        obtain ⟨y, hy, rfl⟩ := List.mem_map.mp hx
        split <;> exact o6 y hy
    · simp only [(abort_keeps _).1, (abort_keeps _).2.2.1]
      exact fun m hm => .inl ((h3 m hm).resolve_right (by simp))
    · rw [(abort_keeps _).1]; exact h5

/-- Once an input has been taken, each interrupt that is noted is of a delivery to come. -/
theorem Posted.take (k : Posted .deliver s none) (w : Answers s none) (g : Good s)
    (c : i.Counted) (hs : ¬ s.Stale i) : Posted .deliver ((s.arrive i).take i) none := by
  by_cases hi : i.isInterrupt = true
  · exact k.meet hs (take_met _ hi)
  simp only [Bool.not_eq_true] at hi
  have ka := k.arrive hs hi
  have kt : Posted i ((s.arrive i).take i) none := by
    refine (g.take_ind (P := fun t h => Answers t h ∧ Posted i t h) c hs
      (fun _ => ⟨w.arrive hs, ka⟩) ?_ fun g _ p a => ⟨p.1.act g.sound a, p.2.act p.1 a hi⟩).2
    intro d w' n m t h hd _ a _
    subst hd
    have wa := w.arrive hs
    exact ⟨wa.act (g.sound.arrive _ _) a, ka.act wa a hi⟩
  refine ⟨kt.dated, kt.others, kt.marks, fun m hm => .inl ?_, kt.distinct⟩
  refine (kt.ahead m hm).resolve_right ?_
  rintro ⟨op, rfl, ho, h⟩
  have h0 := (k.ahead · · |>.resolve_right (by simp))
  have same : ∀ r, m ∈ ((s.arrive (.receive op .take)).tell op r).marks →
      ((s.arrive (.receive op .take)).tell op r).taken = m.delivery → False := fun r hm h => by
    have h1 := h0 m hm
    have h : s.taken = m.delivery := h
    omega
  simp only [State.take, receive, refuses] at hm h
  by_cases hp : (s.arrive (.receive op .take)).phase = .running
  · simp only [hp, ne_eq, not_true_eq_false, ite_false, ite_true, reduceCtorEq, receiveQueued]
      at hm h
    split at hm
    · rw [ite_eq_left ‹_›] at h
      obtain ⟨h1, h2⟩ := takeDelivery_marks (s := s.arrive (.receive op .take)) op
      exact h2 m hm (h.symm.trans h1)
    · rw [ite_eq_right ‹_›] at h
      split at hm
      · rw [ite_eq_left ‹_›] at h; exact same _ hm h
      · rw [ite_eq_right ‹_›] at h; exact same _ hm h
  · simp only [hp, ne_eq, not_false_eq_true, ite_true] at hm h
    exact same _ hm h

theorem Posted.step (k : Posted .deliver s none) (w : Answers s none) (g : Good s)
    (c : i.Counted) : Posted .deliver (s.step i) none := by
  rcases step_eq s i with ⟨⟨op, ht, hop⟩, h⟩ | ⟨hs, h⟩ <;> rw [h]
  · have hb : ∀ {t x}, brought s.log t = some x →
        brought (s.log ++ [.input i] ++ [.effect (.refused .usedTicket)]) t = some x := fun h => by
      rw [brought_append, brought_append, h]; rfl
    obtain ⟨k1, k2, k3, k4, k5⟩ := k
    refine ⟨fun x hx t ht' => ?_, ?_, fun m hm => hb (k3 m hm),
      fun m hm => .inl ((k4 m hm).resolve_right (by simp)), k5⟩
    · simp only [say, List.append_assoc, List.mem_append] at hx
      rcases hx with hx | hx
      · exact k1 x hx t ht'
      · simp at hx
        subst hx
        obtain rfl := Option.some.inj (ht.symm.trans ht')
        exact hop
    · exact Others.mono (s := State.say _ _) ⟨k2.held, k2.resume, k2.thens, k2.op, k2.pending,
        k2.samples, k2.waits, k2.telling⟩ fun t ⟨x, h1, h2⟩ => ⟨x, hb h1, h2⟩
  · exact ((g.take c hs).settle_held (P := fun t h => Answers t h ∧ Posted .deliver t h)
      ⟨w.take g c hs, k.take w g c hs⟩
      fun g p a => ⟨p.1.act g.sound a, p.2.act p.1 a rfl⟩).2

/-- What the state holds has no answer yet. -/
theorem Answers.owes (k : Answers s h) {t : Nat} (ht : t ∈ s.owed h) :
    t ∈ admitted s.log ∧ t ∉ replies s.log := by
  have h1 := k.all t
  have h2 := List.nodup_iff_count.mp (admitted_distinct s.log).1 t
  rw [List.count_append] at h1
  have h3 := List.count_pos_iff.mpr ht
  exact ⟨List.count_pos_iff.mp (by omega), fun h => by have := List.count_pos_iff.mpr h; omega⟩

/-- The state holds an accepted interrupt: it is pending, or its report is on the way, or its
delivery was taken just now. -/
theorem Posted.holds (k : Posted i s h) (w : Answers s h)
    (n : s.taken = Machine.taken s.log) {t : Nat} (ha : Accepted s.log t) :
    s.interrupt.map (·.op) = some t ∨ .reported t ∈ s.thens ∨
      ∃ m ∈ s.marks, m.interrupt.op = t ∧ m.delivery ≤ s.taken := by
  have h1 : t ∈ s.owed h := by
    have h2 := w.all t
    rw [List.count_append, List.count_eq_zero.mpr ha.unanswered] at h2
    exact List.count_pos_iff.mp (by have := List.count_pos_iff.mpr ha.taken; omega)
  rcases k.others.owed h1 with ⟨j, h2, h3⟩ | h2 | h2 | ⟨m, hm, rfl⟩
  · obtain ⟨j', h4, h5⟩ := ha.isInterrupt
    rw [h2] at h4
    cases h4
    simp [h3] at h5
  · exact .inl h2
  · exact .inr (.inl h2)
  · refine .inr (.inr ⟨m, hm, rfl, ?_⟩)
    have h4 := k.marks m hm
    rcases ha.interrupt with ⟨_, h⟩ | ⟨d, _, h, hd⟩ <;> rw [h4] at h <;> cases h
    omega

/-- Between two steps it is one of the first two. -/
theorem Posted.accepted (k : Posted .deliver s h) (w : Answers s h)
    (n : s.taken = Machine.taken s.log) {t : Nat} (ha : Accepted s.log t) :
    s.interrupt.map (·.op) = some t ∨ .reported t ∈ s.thens := by
  rcases k.holds w n ha with h | h | ⟨m, hm, -, h⟩
  · exact .inl h
  · exact .inr h
  · have := (k.ahead m hm).resolve_right (by simp)
    omega

end State
end Machine
