import Machine.Samples

/-!
# Which operations the state and the effects are about
-/

namespace Machine

open History

/-- The ticket `t` was brought for something other than an operation. -/
def NoBegin (b : Nat → Option Input) (t : Nat) : Prop :=
  ∃ j, b t = some j ∧ ∀ request, j ≠ .begin t request

theorem Beside.noBegin {b : Nat → Option Input} {t : Nat} (k : Beside b t) : NoBegin b t :=
  k.imp fun _ h => ⟨h.1, h.2.1⟩

theorem Event.Begins.isOf {e : Event} {op : Nat} (h : e.Begins op) : e.IsOf op := by
  unfold Event.Begins at h
  split at h
  case h_3 =>
    obtain ⟨item, h1, h2, h3⟩ := h
    exact ⟨item, h1, h2, by rw [h3]⟩
  all_goals first | exact h | exact h.1 | exact absurd h id

namespace State

variable {i : Input} {n m op : Nat} {s s' t u : State} {h h' : Option Held}

/-- Something of the operation `t` is in progress or may yet be written. -/
def Active (s : State) (h : Option Held) (t : Nat) : Prop :=
  (∃ x, h = some x ∧ x.op = t) ∨ s.op.ticket = some t ∨ (∃ x ∈ s.samples, x.op = t) ∨
    t ∈ s.telling ∨ s.landed = some t ∨ ∃ w ∈ s.queue, ∃ item ∈ w.items, item.IsOf t

/-- Messages of the operation `t` wait to be written. -/
def Gives (s : State) (t : Nat) : Prop :=
  ∃ w ∈ s.queue, ∃ item ∈ w.items, item.entry ≠ .record ∧ item.source = .given t

/-- The operation `t` has begun, and an effect showed it or may do so yet. A dispatch that was
dropped before its turn came shows nothing. -/
def Live (s : State) (h : Option Held) (t : Nat) : Prop :=
  (∃ e ∈ s.log, e.Begins t) ∨ s.Active h t ∧ t ∉ replies s.log ∨ s.Gives t

theorem Gives.active {t : Nat} (k : s.Gives t) : s.Active h t := by
  obtain ⟨w, h1, item, h2, h3, h4⟩ := k
  exact .inr (.inr (.inr (.inr (.inr ⟨w, h1, item, h2, h3, by rw [h4]⟩))))

theorem give_isOf {o t : Nat} {ms : List Msg} {item : Item} (hi : item ∈ give o ms)
    (h : item.IsOf t) : o = t := by
  obtain ⟨m, -, rfl⟩ := List.mem_map.mp hi
  exact h.2

theorem answers_isOf {t : Nat} {item : Item} (hi : item ∈ s.answers) : ¬ item.IsOf t := by
  obtain ⟨c, -, rfl⟩ := List.mem_map.mp hi
  rintro ⟨-, h⟩
  have : s.answerSource = .unknown ∨ s.answerSource = .cancelled := by
    unfold answerSource; split <;> simp
  rcases this with h1 | h1 <;> simp [h1] at h

theorem report_isOf {t : Nat} {x : Interrupt} {text : Bool} {item : Item}
    (hi : item ∈ s.reportItems x op text) (h : item.IsOf t) : op = t := by
  unfold reportItems at hi
  simp only [List.mem_append, List.mem_map] at hi
  rcases hi with ((hi | ⟨c, -, rfl⟩) | hi) | hi
  · split at hi <;> simp at hi
    subst hi; exact h.2
  · exact absurd h.2 id
  · split at hi <;> simp at hi
    subst hi; exact absurd h.2 id
  · simp at hi
    subst hi; exact absurd h.2 id

theorem checked_isOf {t : Nat} {x : Held} {items : List Item} {landed : Bool} {item : Item}
    (c : Checked i s x items landed) (hi : item ∈ items) (h : item.IsOf t) : x.op = t := by
  cases c
  · exact give_isOf hi h
  · simp at hi; subst hi; exact h.2
  · simp at hi; subst hi; exact h.2

theorem resume_isOf {t : Nat} {r : Resume} {item : Item} (hi : item ∈ resumeItems r)
    (h : item.IsOf t) : r.op = t := by
  unfold resumeItems at hi
  simp only [List.mem_cons, List.mem_append] at hi
  rcases hi with (rfl | hi) | hi
  · exact absurd h.2 id
  · split at hi <;> simp at hi
    subst hi; exact absurd h.2 id
  · exact give_isOf hi h

theorem spawn_isOf {t o : Nat} {b : Bool} {ms : List Msg} {item : Item}
    (hi : item ∈ agent (.spawned b) :: give o ms) (h : item.IsOf t) : o = t := by
  rcases List.mem_cons.mp hi with rfl | hi
  · exact absurd h.2 id
  · exact give_isOf hi h

theorem finish_isOf {t : Nat} {b : Prop} [Decidable b] {c : Option Cause} {item : Item}
    (hi : item ∈ (if b then [] else s.answers) ++ [agent (.finished c)]) : ¬ item.IsOf t := by
  rcases List.mem_append.mp hi with hi | hi
  · split at hi
    · simp at hi
    · exact answers_isOf hi
  · simp at hi; subst hi; exact fun h => h.2

theorem not_isOf {t : Nat} {e : Entry} {source : Source} {item : Item}
    (hi : item ∈ [(⟨e, source⟩ : Item)]) (h : item.IsOf t) : (⟨e, source⟩ : Item).IsOf t := by
  simp at hi; exact hi ▸ h

set_option maxHeartbeats 1000000 in
/-- An effect of an action is of what was active, unless it is of no operation. -/
theorem _root_.Machine.Act.concerns (a : Act i n m s h s' h') (g : Sound s)
    (p : Placed (brought s.log) i s h) (hd : i.drops = false) :
    ∃ es, s'.log = s.log ++ es ∧ ∀ e ∈ es, ∀ t, e.IsOf t →
      s.Active h t ∨ NoBegin (brought s.log) t := by
  have k0 : ∀ x ∈ s.thens, (∀ t ∈ x.owed, NoBegin (brought s.log) t) ∧
      ∀ op r l, x = .done op r l → s.op = .writing op :=
    fun x h1 => ⟨fun t h2 => (p.thens x h1 t h2).noBegin, fun op r l h => g.done op r l (h ▸ h1)⟩
  have k1 : ∀ w, s.writing = some w → (∀ t ∈ w.next.owed, NoBegin (brought s.log) t) ∧
      ∀ op r l, w.next = .done op r l → s.op = .writing op :=
    fun w h => k0 _ (by simp [thens, h])
  have k6 : ∀ w ∈ s.queue, (∀ t ∈ w.next.owed, NoBegin (brought s.log) t) ∧
      ∀ op r l, w.next = .done op r l → s.op = .writing op :=
    fun w h => k0 _ (by simp only [thens]; grind)
  have k2 : ∀ r, s.resume = some r → NoBegin (brought s.log) r.op :=
    fun r h => (p.resume r h).noBegin
  have k3 : ∀ x, s.interrupt = some x → NoBegin (brought s.log) x.op :=
    fun r h => (p.interrupt r h).noBegin
  have k4 : ∀ x ∈ s.marks, NoBegin (brought s.log) x.interrupt.op :=
    fun r h => (p.marks r h).noBegin
  have k5 : ∀ w ∈ s.waits, NoBegin (brought s.log) w.op :=
    fun w h => ⟨_, (p.waits w h).1, by simp⟩
  clear p g k0
  generalize NoBegin (brought s.log) = K at *
  unfold Active
  acts a
  all_goals first
    | (simp [Input.drops] at hd; done)
    | exact ⟨[], (List.append_nil _).symm, by simp⟩
    | (refine ⟨_, by (try simp only [List.append_assoc]); rfl, ?_⟩
       simp [Event.IsOf]; done)
    | (have kw := k1 _ ‹s.writing = some _›
       simp only at kw
       clear k1 k6
       refine ⟨_, by (try simp only [List.append_assoc]); rfl, ?_⟩
       try rcases ‹_ = Then.spawned _ ∨ _› with rfl | rfl
       all_goals try rename Then => x; cases x
       all_goals simp only [Then.owed] at kw
       all_goals grind [Event.IsOf, Op.ticket])
    | (have kw := k6 _ (‹s.queue = _› ▸ List.mem_cons_self ..)
       simp only at kw
       clear k1 k6
       refine ⟨_, by (try simp only [List.append_assoc]); rfl, ?_⟩
       try rename Then => x; cases x
       all_goals simp only [Then.owed] at kw
       all_goals grind [Event.IsOf, Op.ticket])
    | (refine ⟨_, by (try simp only [List.append_assoc]); rfl, ?_⟩
       grind [Event.IsOf, Op.ticket, Then.owed, Input.drops])

end State
end Machine
