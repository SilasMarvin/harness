import Machine.Sound

/-!
# How much an action adds

`load` weighs everything a state holds and has returned, so that no action adds more than the
constants in `Act` say. Work that the kernel starts for each open call has the weight `κ`: with
`κ = 1` the load bounds the length of every list, and with `κ = 0` what a step may leave behind.
-/

namespace Machine

open History

/-- What was returned for each open call weighs `κ`. -/
def Event.load (κ : Nat) : Event → Nat
  | .effect (.startCall _ _) | .effect (.abortCall _ _ _) | .effect (.recover _) => κ
  | _ => 1

def logLoad (κ : Nat) (log : List Event) : Nat := (log.map (·.load κ)).sum

def Op.load : Op → Nat
  | .none | .reporting _ => 0
  | .writing _ => 1
  | .context _ cut | .call _ cut => if cut then 1 else 2
  | .dispatch _ _ => 3

def Sample.load (x : Sample) : Nat := if x.cut || x.ended then 1 else 2

def Call.load (c : Call) : Nat := if c.ended then 7 else if c.cut then 5 else 6

/-- A dropped operation has its answer. -/
def Pending.load (p : Pending) : Nat := if p.dropped then 3 else 4

/-- The open calls that no call in progress stands for. -/
def unstarted (opened : List Nat) (calls : List Call) : Nat :=
  opened.countP (· ∉ calls.map (·.id))

/-- What the open calls and the running ones may still add. -/
def callsLoad (opened : List Nat) (calls : List Call) : Nat :=
  7 * unstarted opened calls + (calls.map (·.load)).sum

namespace State

def held (h : Option Held) : Nat := if h.isSome then 3 else 0

def load (κ : Nat) (s : State) (h : Option Held) : Nat :=
  logLoad κ s.log + 2 * s.queue.length + s.writing.toList.length + s.op.load +
    (s.pending.map (·.load)).sum + (s.samples.map (·.load)).sum + 3 * s.waits.length +
    s.roused.length + s.marks.length + s.untold.length + s.telling.length +
    s.interrupt.toList.length + 2 * s.resume.toList.length +
    (s.calls.map (·.writes)).sum + κ * callsLoad s.history.opened s.calls + held h

end State

@[simp] theorem logLoad_append (κ : Nat) (a b : List Event) :
    logLoad κ (a ++ b) = logLoad κ a + logLoad κ b := by simp [logLoad]

@[simp] theorem logLoad_nil (κ : Nat) : logLoad κ [] = 0 := rfl

@[simp] theorem logLoad_cons (κ : Nat) (e : Event) (es : List Event) :
    logLoad κ (e :: es) = e.load κ + logLoad κ es := by simp [logLoad]

/-- Effects that weigh one each. -/
@[simp] theorem logLoad_map {α : Type} (κ : Nat) (l : List α) (f : α → Event)
    (h : ∀ x, (f x).load κ = 1) : logLoad κ (l.map f) = l.length := by
  induction l with
  | nil => rfl
  | cons x xs ih => simp [h, ih, Nat.add_comm]

theorem sum_filter_le {α : Type} (l : List α) (p : α → Bool) (f : α → Nat) :
    ((l.filter p).map f).sum ≤ (l.map f).sum := by
  induction l with
  | nil => simp
  | cons x xs ih => simp only [List.filter_cons]; split <;> simp <;> omega

theorem sum_map_le {α : Type} (l : List α) (f g : α → Nat) (h : ∀ x ∈ l, f x ≤ g x) :
    (l.map f).sum ≤ (l.map g).sum := by
  induction l with
  | nil => simp
  | cons x xs ih =>
    have := ih fun y hy => h y (by simp [hy])
    have := h x (by simp)
    simp; omega

theorem sum_filter_lt {α : Type} {l : List α} {x : α} (hx : x ∈ l) (p : α → Bool) (f : α → Nat)
    (hp : p x = false) : ((l.filter p).map f).sum + f x ≤ (l.map f).sum := by
  induction l with
  | nil => simp at hx
  | cons y ys ih =>
    rcases List.mem_cons.mp hx with rfl | hx
    · have := sum_filter_le ys p f
      simp [hp]; omega
    · have := ih hx
      simp only [List.filter_cons]
      split <;> simp <;> omega

theorem length_filter_lt {α : Type} [DecidableEq α] {l : List α} {x : α} (hx : x ∈ l) :
    (l.filter (· ≠ x)).length + 1 ≤ l.length := by
  induction l with
  | nil => simp at hx
  | cons y ys ih =>
    by_cases h : y = x
    · have := List.length_filter_le (fun z => decide (z ≠ x)) ys
      simp only [List.filter_cons, h, ne_eq, not_true_eq_false, decide_false, List.length_cons]
      simp only [ne_eq] at this
      simp only [Bool.false_eq_true, ite_false]
      omega
    · have := ih (by grind)
      simp only [List.filter_cons, ne_eq, h, not_false_eq_true, decide_true, ite_true,
        List.length_cons] at this ⊢
      omega

theorem length_le_sum {α : Type} (l : List α) (f : α → Nat) (h : ∀ x, 1 ≤ f x) :
    l.length ≤ (l.map f).sum := by
  induction l with
  | nil => simp
  | cons x xs ih => have := h x; simp; omega

theorem Pending.load_le (p : Pending) : 3 ≤ p.load ∧ p.load ≤ 4 := by
  unfold Pending.load; split <;> omega

theorem pending_load (l : List Pending) : 3 * l.length ≤ (l.map (·.load)).sum := by
  induction l with
  | nil => simp
  | cons p ps ih =>
    have := p.load_le
    simp only [List.map_cons, List.sum_cons, List.length_cons]
    omega

theorem dropAll_load (l : List Pending) :
    ((State.dropAll l).map (·.load)).sum + (l.filter (!·.dropped)).length ≤
      (l.map (·.load)).sum := by
  induction l with
  | nil => simp [State.dropAll]
  | cons p ps ih =>
    unfold State.dropAll at ih ⊢
    simp only [List.filter_cons, List.map_cons, List.sum_cons]
    have : ∀ x : Pending, x.dropped = true → x.load = 3 := fun x h => by simp [Pending.load, h]
    have h1 := this { p with dropped := true } rfl
    have h2 : p.dropped = false → p.load = 4 := fun h => by simp [Pending.load, h]
    have h3 := p.load_le
    cases hd : p.dropped <;> have h2 := h2 <;> simp only [hd] at h2 <;> split <;>
      simp only [Bool.not_true, Bool.not_false, Bool.false_eq_true, ite_true, ite_false,
        List.map_cons, List.sum_cons, List.length_cons, h1] <;> grind

/-- Telling each of some to stop turns its weight into an effect. -/
theorem abort_load (κ w : Nat) {α : Type} (l : List α) (p : α → Bool) (f g : α → Nat)
    (e : α → Event) (he : ∀ x, (e x).load κ = w) (h1 : ∀ x ∈ l, p x = true → f x + 1 ≤ g x)
    (h2 : ∀ x ∈ l, p x = false → f x ≤ g x) :
    logLoad κ ((l.filter p).map e) + w * (l.map f).sum ≤ w * (l.map g).sum := by
  induction l with
  | nil => simp
  | cons x xs ih =>
    have ih := ih (fun y hy => h1 y (by simp [hy])) (fun y hy => h2 y (by simp [hy]))
    have h1 := h1 x (by simp)
    have h2 := h2 x (by simp)
    cases hp : p x
    · have := Nat.mul_le_mul_left w (h2 hp)
      simp only [List.filter_cons, hp, List.map_cons, List.sum_cons, Nat.mul_add]
      simp; omega
    · have := Nat.mul_le_mul_left w (h1 hp)
      simp only [List.filter_cons, hp, List.map_cons, List.sum_cons, Nat.mul_add] at this ⊢
      simp [he]; omega

theorem unstarted_new {opened : List Nat} (calls : List Call) (hn : opened.Nodup) {c : Call}
    (h : c.id ∈ opened) (hc : c.id ∉ calls.map (·.id)) :
    unstarted opened (calls ++ [c]) + 1 = unstarted opened calls := by
  induction opened with
  | nil => simp at h
  | cons x xs ih =>
    simp only [unstarted, List.countP_cons, List.nodup_cons] at ih hn ⊢
    by_cases hx : x = c.id
    · subst hx
      have : xs.countP (· ∉ (calls ++ [c]).map (·.id)) = xs.countP (· ∉ calls.map (·.id)) :=
        List.countP_congr (by grind)
      rw [this]
      simp only [decide_eq_true_eq]
      grind
    · have := ih hn.2 (by grind)
      grind

theorem unstarted_same (opened : List Nat) {a b : List Call} (h : a.map (·.id) = b.map (·.id)) :
    unstarted opened a = unstarted opened b := by simp only [unstarted, h]

theorem unstarted_cons {opened : List Nat} (calls : List Call) (hn : opened.Nodup) (c : Call) :
    unstarted opened calls ≤ unstarted opened (c :: calls) + 1 := by
  induction opened with
  | nil => simp [unstarted]
  | cons x xs ih =>
    simp only [unstarted, List.countP_cons, List.nodup_cons] at ih hn ⊢
    by_cases hx : x = c.id
    · subst hx
      have : xs.countP (· ∉ (c :: calls).map (·.id)) = xs.countP (· ∉ calls.map (·.id)) :=
        List.countP_congr (by grind)
      rw [this]
      split <;> omega
    · have := ih hn.2
      grind

theorem callsLoad_filter {opened : List Nat} (calls : List Call) (hn : opened.Nodup)
    (p : Call → Bool) (hp : ∀ c ∈ calls, p c = false → c.ended = true) :
    callsLoad opened (calls.filter p) ≤ callsLoad opened calls := by
  suffices H : ∀ done : List Call,
      callsLoad opened (done ++ calls.filter p) ≤ callsLoad opened (done ++ calls) by
    simpa using H []
  induction calls with
  | nil => simp
  | cons c cs ih =>
    intro done
    have ih := ih fun x hx => hp x (by simp [hx])
    simp only [List.filter_cons]
    split
    · simpa using ih (done ++ [c])
    · rename_i h
      have he := hp c (by simp) (by simpa using h)
      refine Nat.le_trans (ih done) ?_
      have h1 := unstarted_cons (done ++ cs) hn c
      have h2 : unstarted opened (c :: (done ++ cs)) = unstarted opened (done ++ c :: cs) :=
        List.countP_congr (by simp; grind)
      have h3 : c.load = 7 := by simp [Call.load, he]
      simp only [callsLoad, List.map_append, List.sum_append, List.map_cons, List.sum_cons, h3]
      omega

theorem callsLoad_lessWrite {opened : List Nat} (calls : List Call) (hn : opened.Nodup) (id : Nat) :
    callsLoad opened (State.lessWrite calls id) ≤ callsLoad opened calls := by
  refine Nat.le_trans (callsLoad_filter _ hn _ (by intro c _; cases c.ended <;> simp))
    (Nat.le_of_eq ?_)
  have h1 : (calls.map fun c => if c.id = id then { c with writes := c.writes - 1 } else c).map
      (·.id) = calls.map (·.id) := by
    rw [List.map_map]; exact List.map_congr_left (by grind)
  have h2 : (calls.map fun c => if c.id = id then { c with writes := c.writes - 1 } else c).map
      Call.load = calls.map (·.load) := by
    rw [List.map_map]; exact List.map_congr_left (by grind [Call.load])
  rw [callsLoad, h2, unstarted_same opened h1, callsLoad]

theorem writes_lessWrite (calls : List Call) (id : Nat) :
    ((State.lessWrite calls id).map (·.writes)).sum ≤ (calls.map (·.writes)).sum := by
  refine Nat.le_trans (sum_filter_le _ _ _) ?_
  rw [List.map_map (f := fun c : Call =>
    if c.id = id then { c with writes := c.writes - 1 } else c)]
  exact sum_map_le _ _ _ (by grind)

theorem loads_lessWrite (calls : List Call) (id : Nat) :
    ((State.lessWrite calls id).map (·.load)).sum ≤ (calls.map (·.load)).sum := by
  refine Nat.le_trans (sum_filter_le _ _ _) ?_
  rw [List.map_map (f := fun c : Call =>
    if c.id = id then { c with writes := c.writes - 1 } else c)]
  exact sum_map_le _ _ _ (by grind [Call.load])

theorem recovering_le {s : State} {op : Nat} {journal : List Entry} {seed : List Msg} {h : St}
    {r : Resume} (hr : s.planResume op journal seed = .ok (h, r)) :
    r.recovering.length ≤ h.opened.length := by
  grind [State.planResume, List.length_filter_le]

/-- Whatever the open calls are, they add no more than their number. -/
theorem callsLoad_le (opened : List Nat) (calls : List Call) :
    callsLoad opened calls ≤ 7 * opened.length + (calls.map (·.load)).sum := by
  have : unstarted opened calls ≤ opened.length := List.countP_le_length
  simp only [callsLoad]; omega

theorem le_callsLoad (opened : List Nat) (calls : List Call) :
    (calls.map (·.load)).sum ≤ callsLoad opened calls := by simp only [callsLoad]; omega

theorem callsLoad_same (opened : List Nat) {a b : List Call} (h : a.map (·.id) = b.map (·.id))
    (h' : a.map (·.load) = b.map (·.load)) : callsLoad opened a = callsLoad opened b := by
  rw [callsLoad, unstarted_same opened h, h', callsLoad]

/-- A call that ended may be started again. -/
theorem callsLoad_ended {opened : List Nat} (before after : List Call) (c : Call)
    (hc : c.ended = false) (writes : Nat) :
    callsLoad opened (before ++ { c with ended := true, writes := writes } :: after) ≤
      callsLoad opened (before ++ c :: after) + 2 := by
  have h1 := unstarted_same opened (a := before ++ { c with ended := true, writes := writes } ::
    after) (b := before ++ c :: after) (by simp)
  have h2 : 5 ≤ c.load := by simp only [Call.load, hc]; cases c.cut <;> simp
  simp only [callsLoad, h1, List.map_append, List.map_cons, List.sum_append, List.sum_cons]
  simp only [show Call.load { c with ended := true, writes := writes } = 7 from rfl]
  omega

namespace State

variable {i : Input} {n m : Nat} {s s' : State} {h h' : Option Held}

/-- The step of `load_act` for a loss, which ends what waited for the write. -/
theorem load_unwritten (κ : Nat) (hκ : κ = 0 ∨ κ = 1) (hn : s.history.opened.Nodup) (next : Then) :
    (s.unwritten next).load κ none ≤ s.load κ none + 1 := by
  have k1 := fun p => sum_filter_le s.samples p (·.load)
  have k2 := fun id => callsLoad_lessWrite s.calls hn id
  have k3 := writes_lessWrite s.calls
  rw [unwritten_eq]
  rcases hκ with rfl | rfl <;> cases next <;>
    simp only [load, held, logLoad_append, logLoad_cons, logLoad_nil]
  case inl.done | inr.done => split <;> simp [Event.load, Op.load] <;> omega
  case inl.sampled op | inr.sampled op =>
    have := k1 (·.op ≠ op)
    split <;> simp [Event.load] at this ⊢ <;> omega
  case inl.call id op | inr.call id op =>
    have := k2 id
    have := k3 id
    cases op <;> simp [Event.load] <;> omega
  case inl.reported | inr.reported =>
    rw [logLoad_map _ _ _ (fun _ => rfl)]
    simp [Event.load, Op.load]; omega
  all_goals simp [Event.load]; try omega

/-- Forgetting the ended calls that no write is left for. -/
theorem callsLoad_forget {opened : List Nat} (calls : List Call) (hn : opened.Nodup) :
    callsLoad opened (calls.filter fun c => !c.ended || decide (c.writes > 0)) ≤
      callsLoad opened calls :=
  callsLoad_filter _ hn _ (by intro c _; cases c.ended <;> simp)

theorem load_lost (κ : Nat) (hκ : κ = 0 ∨ κ = 1) (hn : s.history.opened.Nodup) {t : State}
    {next : Then} (l : Lost i s next t) :
    (({ t with failed := true } : State).unwritten next).load κ none ≤ s.load κ none := by
  have h1 : ({ t with failed := true } : State).load κ none + 1 ≤ s.load κ none := by
    cases l <;> simp [load, *] <;> omega
  have h2 := load_unwritten (s := { t with failed := true }) κ hκ (by cases l <;> exact hn) next
  omega

/-- An action adds at most its two costs, the second for each open call of the history it gives. -/
theorem lastRest_length (s : State) : s.lastRest.2.length ≤ s.roused.length := by
  have := fun op => List.length_filter_le (fun x => decide (x ≠ op)) s.roused
  unfold lastRest St.without
  cases s.waitsForInput <;> cases s.op.ticket <;> simp only <;> grind

/-- Stopping the operation in progress turns its weight into an effect, -/
theorem abortOp_load (κ : Nat) (s : State) (h : Option Held) (cause : Cause) :
    (s.abortOp cause).load κ h ≤ s.load κ h := by
  unfold abortOp
  cases ho : s.op with
  | context op cut | call op cut => cases cut <;> simp [load, ho, Op.load, Event.load]; try omega
  | _ => simp [load, ho]

/-- and so does stopping the samples. -/
theorem abortSamples_load (κ : Nat) (s : State) (h : Option Held) (cause : Cause) :
    (s.abortSamples cause).load κ h ≤ s.load κ h := by
  have := abort_load κ 1 s.samples (fun x => !x.cut && !x.ended)
    (fun y => (if !y.cut && !y.ended then
      { y with cut := true, by_ := s.interrupt.map (·.op) } else y).load)
    (·.load) (fun x => .effect (.abort x.op cause)) (fun _ => rfl)
    (by intro x _; cases h1 : x.cut <;> cases h2 : x.ended <;> simp [Sample.load, h1, h2])
    (by intro x _; cases h1 : x.cut <;> cases h2 : x.ended <;> simp [Sample.load, h1, h2])
  simp only [abortSamples, sayAll, load, logLoad_append, List.map_map, Function.comp_def]
  omega

theorem load_act (κ : Nat) (hκ : κ = 0 ∨ κ = 1) (k : Sound s) (hn : s.history.opened.Nodup) (a :
    Act i n m s h s' h') :
    s'.load κ h' ≤ s.load κ h + n + 8 * κ * m := by
  have k1 := fun p => sum_filter_le s.samples p (·.load)
  have k2 := fun id => callsLoad_lessWrite s.calls hn id
  have k3 := writes_lessWrite s.calls
  have k5 : s.phase = .new → s.calls = [] := fun h => by
    have := k.phase; rw [h] at this; exact this.1.calls
  have k4 : ∀ opened, κ * callsLoad opened s.calls ≤
      κ * callsLoad s.history.opened s.calls + 8 * κ * opened.length := by
    intro opened
    have := callsLoad_le opened s.calls
    have := le_callsLoad s.history.opened s.calls
    rcases hκ with rfl | rfl <;> omega
  cases a
  case lost => have := load_lost κ hκ hn ‹Lost _ _ _ _›; omega
  case lostQueued w rest _ _ _ _ =>
    have hq := ‹s.queue = _›
    have := load_unwritten (s := { s with queue := rest }) κ hκ hn w.next
    simp only [load, hq] at this ⊢
    simp at this ⊢; omega
  case abortOp => exact abortOp_load κ s none _
  case abortSamples => exact abortSamples_load κ s none _
  case interrupt x note _ _ _ _ _ _ _ _ =>
    refine Nat.le_trans (abortSamples_load ..) (Nat.le_trans (abortOp_load ..) ?_)
    simp [load, State.held, ‹s.interrupt = none›]; omega
  case markHit hm _ _ _ _ =>
    refine Nat.le_trans (abortSamples_load ..) (Nat.le_trans (abortOp_load ..) ?_)
    simp [load, State.held, ‹s.interrupt = none›, hm]; omega
  all_goals (try cases ‹Lost _ _ _ _›) <;> (try forms)
  all_goals
    simp only [load, held, List.append_assoc, logLoad_append, logLoad_cons, logLoad_nil,
      List.length_append, List.length_cons, List.length_nil, List.map_append, List.map_cons,
      List.map_nil, List.sum_append, List.sum_cons, List.sum_nil, Option.isSome_some,
      Option.isSome_none, Option.toList_some, Option.toList_none, List.map_map]
    try rw [logLoad_map _ _ _ (fun _ => rfl)]
    try rw [logLoad_map _ _ _ (fun _ => rfl)]
  case startOne id rest _ _ _ hs h2 _ =>
    have h1 : id ∈ s.history.opened := by simp [hs]
    have := unstarted_new s.calls hn (c := ⟨id, false, false, decide (id ∈ s.history.parked), false,
      0⟩) h1 h2
    rcases hκ with rfl | rfl <;> simp [callsLoad, Call.load, Event.load] at this ⊢ <;> omega
  case takeSample x _ _ _ _ _ =>
    have := sum_filter_lt ‹x ∈ _› (·.op ≠ x.op) (·.load) (by simp)
    have : 1 ≤ x.load := by unfold Sample.load; split <;> omega
    simp at *; omega
  case dropSample =>
    obtain ⟨x, hx, rfl⟩ := ‹∃ _, _›
    have := sum_filter_lt hx (·.op ≠ x.op) (·.load) (by simp)
    have : 1 ≤ x.load := by unfold Sample.load; split <;> omega
    simp at *; omega
  case dropTold op _ _ =>
    have := length_filter_lt ‹op ∈ _›
    simp [St.without] at this ⊢; omega
  case chainEnded =>
    have : 1 ≤ s.op.load := by
      rcases ‹_ ∨ _› with h | h <;> simp only [h, Op.load] <;> split <;> omega
    simp only [show Op.none.load = 0 from rfl]
    simp; omega
  case dropWaiting op _ _ _ =>
    have h1 := List.length_filter_le (fun x : Wait => decide (x.op ≠ op)) s.waits
    have h2 := sum_filter_le (s.pending.map (Pending.drop op))
      (fun p => !p.dropped || isDispatch p.request) (·.load)
    have h2' := sum_map_le s.pending (fun p => (Pending.drop op p).load) (·.load) (by
      intro p _; unfold Pending.drop Pending.load; split <;> simp <;> split <;> omega)
    simp only [List.map_map, Function.comp_def] at h2 h2'
    have h3 : ∀ o : Option Held, (if o.isSome = true then 3 else 0) ≤ 3 := by
      intro o; split <;> omega
    refine Nat.le_trans (Nat.add_le_add_left (h3 _) _) ?_
    omega
  case started after _ _ _ _ _ _ | landedUnheard after _ _ _ _ _ _ _ | recorded after _ _ _ _ |
      finished after _ _ _ =>
    have := k4 after.opened
    simp [‹s.writing = _›, Op.load, Event.load] at this ⊢; omega
  case reported after op _ _ _ =>
    have := k4 after.opened
    have : (if s.telling = [] then s.untold else St.without s.untold op).length ≤
        s.untold.length := by
      split
      · exact Nat.le_refl _
      · exact List.length_filter_le _ _
    simp [‹s.writing = _›, Op.load, Event.load] at this ⊢; omega
  case done after op r _ _ _ _ _ | landed after op r _ _ _ _ _ =>
    have h1 := k4 after.opened
    simp only [‹s.writing = _›, Option.toList_some, List.length_cons, List.length_nil,
      Bool.false_eq_true, ite_false, show Op.none.load = 0 from rfl]
    by_cases hd : s.dropped = true <;> simp only [hd, Bool.false_eq_true, ite_true, ite_false,
      logLoad_nil, logLoad_cons, Event.load] <;> omega
  case sampled after op _ _ _ =>
    have h1 := k4 after.opened
    have h2 := k1 (·.op ≠ op)
    simp only [‹s.writing = _›, Option.toList_some, List.length_cons, List.length_nil,
      Bool.false_eq_true, ite_false]
    split <;> simp only [logLoad_nil, logLoad_cons, Event.load] <;> omega
  case deliver =>
    have : (if s.resting = true then (s.waits.filter fun w => decide (w.how = .ready)).map (·.op)
        else []).length ≤ s.waits.length := by
      split
      · rw [List.length_map]; exact List.length_filter_le _ _
      · simp
    simp only [Bool.false_eq_true, ite_false, Event.load]
    omega
  case closeInbox | endWaits =>
    have : ∀ p : Prop, [Decidable p] → (if p then [] else s.roused).length ≤ s.roused.length := by
      intro p _; split <;> simp
    have := this (s.waitsForInput = true)
    simp only [Bool.false_eq_true, ite_false, List.length_nil]
    first
      | omega
      | (change _ + (if s.waitsForInput = true then [] else s.roused).length + _ + _ + _ + _ + _ +
          _ + _ + _ ≤ _
         omega)
  case ready how _ _ _ _ _ _ _ =>
    have h1 : (if how = .ready then [] else s.roused).length ≤ s.roused.length := by
      split <;> simp
    have h2 : ∀ (p : Prop) (x : Nat), [Decidable p] → (if p then [x] else []).length ≤ 1 := by
      intro p x _; split <;> simp
    have h2 := h2 (s.resting = true ∧ how = .ready)
    simp only [Bool.false_eq_true, ite_false, ite_true, Event.load]
    grind
  case forgetUntold =>
    have := List.length_filter_le s.isToBeTold s.untold
    omega
  case dropRoused op _ _ =>
    have := List.length_filter_le (fun x => decide (x ≠ op)) s.roused
    simp only [St.without]
    omega
  case tellLate x _ _ _ _ _ _ _ =>
    have := List.length_filter_le (fun y => decide (y ≠ x)) s.untold
    simp only [St.without, Bool.false_eq_true, ite_false, ite_true, Event.load]
    omega
  case abortCalls cause _ =>
    cases s.op with
    | dispatch op max =>
      have h := abort_load κ κ s.calls (fun c => !c.cut && !c.ended)
        (fun c => Call.load { c with cut := c.cut || !c.ended }) (·.load)
        (fun c => .effect (.abortCall op c.id cause)) (fun _ => rfl)
        (by intro x _; cases h1 : x.cut <;> cases h2 : x.ended <;> simp [Call.load, h1, h2])
        (by intro x _; cases h1 : x.cut <;> cases h2 : x.ended <;> simp [Call.load, h1, h2])
      have h1 : unstarted s.history.opened
          (s.calls.map fun c => { c with cut := c.cut || !c.ended }) =
          unstarted s.history.opened s.calls :=
        unstarted_same _ (by rw [List.map_map]; exact List.map_congr_left fun _ _ => rfl)
      simp only [callsLoad, h1, Nat.mul_add, List.map_map, Function.comp_def, Bool.false_eq_true,
        ite_false]
      omega
    | _ => simp
  case callEnded call before after _ _ _ _ _ _ =>
    have h1 := callsLoad_forget (before ++ { call with ended := true } :: after) hn
    have h2 := sum_filter_le (before ++ { call with ended := true } :: after)
      (fun c => !c.ended || decide (c.writes > 0)) (·.writes)
    have h3 := callsLoad_ended (opened := s.history.opened) before after call ‹_› call.writes
    simp only [‹s.calls = _›]
    simp only [List.map_append, List.map_cons, List.sum_append, List.sum_cons] at h2 ⊢
    rcases hκ with rfl | rfl <;> simp only [Bool.false_eq_true, ite_false] <;> omega
  case callReturned call before after _ _ _ _ _ _ _ =>
    have h1 := callsLoad_forget (before ++ { call with ended := true, writes := call.writes + 1 } ::
      after) hn
    have h2 := sum_filter_le (before ++ { call with ended := true, writes := call.writes + 1 } ::
      after) (fun c => !c.ended || decide (c.writes > 0)) (·.writes)
    have h3 := callsLoad_ended (opened := s.history.opened) before after call ‹_› (call.writes + 1)
    simp only [‹s.calls = _›]
    simp only [List.map_append, List.map_cons, List.sum_append, List.sum_cons] at h2 ⊢
    rcases hκ with rfl | rfl <;> simp only [Bool.false_eq_true, ite_false] <;> omega
  case park call before after _ _ _ _ _ _ _ _ _ =>
    have := callsLoad_same s.history.opened (a := before ++ { call with
      waiting := true, parked := true, writes := call.writes + 1 } :: after)
      (b := before ++ call :: after) (by simp) (by simp [Call.load])
    simp only [‹s.calls = _›, this, List.map_append, List.map_cons, List.sum_append, List.sum_cons]
    simp; omega
  case parkAgain call before after _ _ _ _ _ _ _ _ _ =>
    have := callsLoad_same s.history.opened (a := before ++ { call with waiting := true } :: after)
      (b := before ++ call :: after) (by simp) (by simp [Call.load])
    simp only [‹s.calls = _›, this, List.map_append, List.map_cons, List.sum_append, List.sum_cons]
    simp [Event.load]; omega
  case unpark call before after _ _ _ _ _ _ _ =>
    have := callsLoad_same s.history.opened (a := before ++ { call with
      waiting := false, parked := false, writes := call.writes + 1 } :: after)
      (b := before ++ call :: after) (by simp) (by simp [Call.load])
    simp only [‹s.calls = _›, this, List.map_append, List.map_cons, List.sum_append, List.sum_cons]
    simp; omega
  case resume held journal history r _ _ _ _ hr =>
    have h1 := recovering_le hr
    have h2 : logLoad κ (r.recovering.map (Event.effect ∘ Effect.recover)) =
        κ * r.recovering.length := by
      induction r.recovering with
      | nil => rfl
      | cons x xs ih =>
        simp only [List.map_cons, logLoad_cons, ih, List.length_cons]
        grind [Event.load]
    have h3 := callsLoad_le history.opened []
    simp only [k5 ‹_›, h2]
    rcases hκ with rfl | rfl <;> simp at h3 ⊢ <;> omega
  case returned =>
    have h1 := dropAll_load s.pending
    have h2 := length_le_sum s.samples (·.load) (by intro x; unfold Sample.load; split <;> omega)
    have h5 := logLoad_map κ s.samples (fun x => Event.effect (.reply x.op (.error .dropped)))
      (fun _ => rfl)
    have h6 := logLoad_map κ s.telling (fun x => Event.effect (.reply x (.error .closed)))
      (fun _ => rfl)
    have h7 := lastRest_length s
    simp only [h5, h6]
    cases s.op <;> by_cases hd : s.dropped = true <;> simp [hd, Op.load, Op.ticket, Event.load] <;>
      omega
  case called after call op _ _ _ =>
    have h1 := callsLoad_le after.opened (lessWrite s.calls call)
    have h2 := loads_lessWrite s.calls call
    have h3 := le_callsLoad s.history.opened s.calls
    have h4 := k3 call
    have h5 : op.toList.length ≤ 1 := by cases op <;> simp
    simp only [‹s.writing = _›, Option.toList_some, List.length_cons, List.length_nil]
    rcases hκ with rfl | rfl <;> simp only [Bool.false_eq_true, ite_false] <;> omega
  case ask op request _ _ _ =>
    have := Pending.load_le ⟨op, request, false⟩
    simp; omega
  case next p _ _ _ _ _ | nextDropped p _ _ _ _ _ | nextForgotten p _ _ _ _ _ =>
    have := p.load_le
    simp only [‹s.pending = _›, List.map_cons, List.sum_cons]
    simp_all [Op.load] <;> omega
  all_goals first
    | (simp [Op.load, Event.load, Sample.load]; done)
    | (simp [Op.load, Event.load, Sample.load]; omega)
    | (simp_all [Op.load, Event.load, Sample.load]; done)
    | (simp_all [Op.load, Event.load, Sample.load]; omega)

end State
end Machine
