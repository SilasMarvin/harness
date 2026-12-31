import Machine.Asks
import Machine.Stops

/-!
# How much the kernel still asks for after a stop

`toAsk` weighs the work that a stopped agent has left, so that each thing the kernel asks of the
driver takes some of it away, and nothing but a request of the driver adds to it.
-/

namespace Machine

open History

theorem asks_append (a b : List Event) : asks (a ++ b) = asks a + asks b := by simp [asks]

@[simp] theorem asks_nil : asks [] = 0 := rfl

@[simp] theorem asks_cons (e : Event) (es : List Event) :
    asks (e :: es) = asks es + if e.isAsk then 1 else 0 := by simp [asks, List.countP_cons]

theorem asks_map {α : Type} (l : List α) (f : α → Event) (h : ∀ x, (f x).isAsk = false) :
    asks (l.map f) = 0 := by
  simp [asks, List.countP_map, Function.comp_def, h]

theorem asks_replies {α : Type} (l : List α) (f : α → Nat) (r : α → Reply) :
    asks (l.map fun x => .effect (.reply (f x) (r x))) = 0 := asks_map _ _ fun _ => rfl

theorem asks_unless (c : Prop) [Decidable c] (op : Nat) (r : Reply) :
    asks (if c then [] else [.effect (.reply op r)]) = 0 := by split <;> rfl

theorem asks_if (c : Prop) [Decidable c] (op : Nat) (r : Reply) :
    asks (if c then [.effect (.reply op r)] else []) = 0 := by split <;> rfl

theorem asks_aborts {α : Type} (l : List α) (f : α → Nat) (cause : Cause) :
    asks (l.map fun x => .effect (.abort (f x) cause)) = 0 := asks_map _ _ fun _ => rfl

theorem asks_abortCalls {α : Type} (l : List α) (op : Nat) (f : α → Nat) (cause : Cause) :
    asks (l.map fun x => .effect (.abortCall op (f x) cause)) = 0 := asks_map _ _ fun _ => rfl

/-- The write may leave calls open that somebody has to answer. -/
def Then.lands : Then → Bool
  | .done _ _ landed => landed
  | _ => false

namespace State

variable {i : Input} {n m : Nat} {s s' : State} {h h' : Option Held}

/-- What a stop leaves of the work. -/
structure Cut (s : State) : Prop where
  stop : s.stop.isSome
  resume : s.resume = none
  calls : ∀ c ∈ s.calls, c.ended = false → c.cut = true

/-- What is left to ask for to end the agent: that its children close, and the last write, if none
of the `finishes` that wait is it. -/
def endDue (finishes : Nat) : Phase → Nat
  | .new | .starting | .running => 2
  | .finishing => 1
  | .closing => 1 - finishes
  | .over => 0

/-- A dispatch answers its open calls when it ends. -/
def opDue : Op → Nat
  | .dispatch _ _ => 1
  | _ => 0

/-- What the state may still ask of the driver. -/
def toAsk (s : State) (h : Option Held) : Nat :=
  s.queue.length + s.thens.countP (·.lands) + s.landed.toList.length + opDue s.op +
    s.pending.length + s.calls.countP (!·.ended) + h.toList.countP (·.request.isSome) +
    endDue (s.thens.count .finished) s.phase

theorem lands_eq : (∀ op r l, (Then.done op r l).lands = l) ∧
    (∀ op, (Then.spawned op).lands = false) ∧
    (∀ op, (Then.resumed op).lands = false) ∧ (∀ op, (Then.sampled op).lands = false) ∧
    (∀ op, (Then.recorded op).lands = false) ∧ (∀ c op, (Then.call c op).lands = false) ∧
    (∀ op, (Then.reported op).lands = false) ∧ Then.finished.lands = false := by simp [Then.lands]

theorem opDue_eq : (∀ op max, opDue (.dispatch op max) = 1) ∧ opDue .none = 0 ∧
    (∀ op, opDue (.reporting op) = 0) ∧ (∀ op, opDue (.writing op) = 0) ∧
    (∀ op cut, opDue (.context op cut) = 0) ∧ ∀ op cut, opDue (.call op cut) = 0 := by
  simp [opDue]

theorem endDue_eq (n : Nat) : endDue n .new = 2 ∧ endDue n .starting = 2 ∧ endDue n .running = 2 ∧
    endDue n .finishing = 1 ∧ endDue n .closing = 1 - n ∧ endDue n .over = 0 := by simp [endDue]

theorem endDue_less (n : Nat) (p : Phase) : endDue n p ≤ endDue (n + 1) p + 1 := by
  cases p <;> simp [endDue]

theorem isAsk_eq : (∀ op r, (Event.effect (.reply op r)).isAsk = false) ∧
    (∀ e, (Event.effect (.refused e)).isAsk = false) ∧
    (∀ d, (Event.effect (.queued d)).isAsk = false) ∧
    (Event.effect .stopRecovery).isAsk = false ∧
    (∀ op c, (Event.effect (.abort op c)).isAsk = false) ∧
    (∀ op c x, (Event.effect (.abortCall op c x)).isAsk = false) ∧
    (∀ c, (Event.effect (.stopped c)).isAsk = false) ∧
    (∀ j, (Event.effect (.over j)).isAsk = false) ∧
    (∀ items, (Event.effect (.write items)).isAsk = true) := by simp [Event.isAsk]

theorem less_running (calls : List Call) (id : Nat) :
    (lessWrite calls id).countP (!·.ended) = calls.countP (!·.ended) := by
  induction calls with
  | nil => rfl
  | cons c cs ih =>
    have ih : (lessWrite cs id).countP (!·.ended) = cs.countP (!·.ended) := ih
    unfold lessWrite at ih ⊢
    simp only [List.map_cons, List.filter_cons, List.countP_cons]
    cases h : c.ended <;> by_cases hc : c.id = id <;> simp only [hc, h, ite_true, ite_false] <;>
      (try split) <;> simp_all

theorem Cut.act (k : Cut s) (a : Act i n m s h s' h') : Cut s' := by
  obtain ⟨h1, h2, h3⟩ := k
  constructor
  · acts a <;> simp_all
  · acts a <;> simp_all
  · acts a
    case startOne hh _ _ _ =>
      obtain ⟨c, hc⟩ := Option.isSome_iff_exists.mp h1; simp [halted, hc] at hh
    all_goals grind [mem_lessWrite]

/-- A call that ends runs no more. -/
theorem ended_running (before after : List Call) (c : Call) (hc : c.ended = false) (d : Call)
    (hd : d.ended = true) :
    ((before ++ d :: after).filter fun c => !c.ended || decide (c.writes > 0)).countP (!·.ended) +
      1 ≤ (before ++ c :: after).countP (!·.ended) := by
  refine Nat.le_trans (Nat.add_le_add_right (List.filter_sublist.countP_le) _) ?_
  simp [List.countP_append, hc, hd]

/-- Reduce the weights of what an action adds. -/
macro "weigh" : tactic => `(tactic|
  simp only [asks_append, asks_cons, asks_nil, asks_replies, asks_aborts,
    asks_abortCalls, List.map_map, Function.comp_def, Nat.add_zero, Nat.zero_add, Option.map_none,
    Option.map_some, Pending.held, asks_unless, asks_if, reduceCtorEq, beq_iff_eq,
    Option.isSome_some, Option.isSome_none, List.countP_append,
    List.count_append, List.map_append, List.map_cons, List.map_nil, List.length_append,
    List.length_cons, List.length_nil, Option.toList_none, Option.toList_some, List.countP_nil,
    List.countP_cons, List.count_nil, List.count_cons, lands_eq, isAsk_eq, opDue_eq, endDue_eq,
    Bool.false_eq_true, ite_true, ite_false])

theorem Act.winds (a : Act i n m s h s' h') (k : Cut s) (q : Sound s)
    (h1 : ∀ op, i ≠ .record op) (h2 : i ≠ .returned) :
    asks s'.log + s'.toAsk h' ≤ asks s.log + s.toAsk h := by
  obtain ⟨k1, k2, k3⟩ := k
  have running : ∀ id, (lessWrite s.calls id).countP (!·.ended) = s.calls.countP (!·.ended) :=
    less_running s.calls
  have start : ∀ t ∈ s.thens, t.isStart = true → s.phase = .starting := by
    intro t ht hs
    have := q.phase
    cases hp : s.phase <;> rw [hp] at this <;> simp only [InPhase] at this
    case new => simp [this.2.1] at ht
    case running => simp [(this.2 t ht).1] at hs
    case finishing => simp [(this.2.1 t ht).1] at hs
    case closing =>
      rcases this.2.2 with h | ⟨-, h⟩
      · simp [h.starts t ht] at hs
      · have := h t ht; cases t <;> simp [Then.isStart, Then.isRecord] at hs this
    case over => simp [this.2.2.1] at ht
  have stopped : s.stop ≠ none := fun h => by simp [h] at k1
  have uncut : ∀ {before after : List Call} {c : Call}, s.calls = before ++ c :: after →
      c.ended = false → c.cut = false → False := fun h he hc => by
    simp [k3 _ (by rw [h]; simp) he] at hc
  have halted : s.halted ≠ false := by simp [State.halted, k1]
  have resumed : ∀ r, s.resume ≠ some r := by simp [k2]
  clear k1 k2 k3
  unfold toAsk
  acts a
  case writeLast hs _ _ _ _ _ _ =>
    obtain ⟨hr, rfl⟩ := hs.resolve_left fun h => stopped h.1
    replace hr := Option.isSome_of_any hr
    weigh
    simp only [hr, ite_true, opDue_eq]
    omega
  all_goals first
    | exact absurd ‹s.stop = none› stopped
    | exact absurd ‹s.resume = some _› (resumed _)
    | exact absurd ‹i = .record _› (h1 _)
    | exact absurd ‹i = .returned› h2
    | exact (uncut ‹_› ‹_› ‹_›).elim
    | exact absurd ‹s.halted = false› halted
    | clear stopped uncut halted resumed h1 h2
  all_goals weigh
  all_goals try omega
  all_goals try (simp [endDue_eq, opDue_eq, *]; done)
  all_goals try (simp [endDue_eq, opDue_eq, *]; omega)
  case' abortOp | interrupt | markHit =>
    generalize s.op = o
    rcases o with _ | ⟨_, _ | _⟩ | ⟨_, _ | _⟩ | _ | _ | _ <;> simp [isAsk_eq, opDue]
  case abortCalls =>
    cases s.op <;> simp only [asks_nil, asks_abortCalls, List.countP_map, Function.comp_def,
      Nat.add_zero] <;> exact Nat.le_refl _
  case dropWaiting op _ _ _ =>
    have h1 := List.length_filter_le (fun p => !p.dropped || isDispatch p.request)
      (s.pending.map (Pending.drop op))
    rw [List.length_map] at h1
    split <;> simp only [Option.toList_some, Option.toList_none, List.countP_nil, List.countP_cons,
      Option.isSome_none, Bool.false_eq_true, ite_false] <;> omega
  case callEnded call before after _ _ hc _ hs _ =>
    have := ended_running before after call hc { call with ended := true } rfl
    rw [hs]
    omega
  case callReturned call before after _ _ hc _ hs _ _ =>
    have := ended_running before after call hc
      { call with ended := true, writes := call.writes + 1 } rfl
    rw [hs]
    omega
  case started hn _ hw =>
    have hp := start _ (by simp only [hw]; exact List.mem_cons_self ..)
      (by rcases hn with rfl | rfl <;> rfl)
    simp only [hp, endDue_eq]
    omega
  case spawnLost.journal hw =>
    have hp := start (.spawned _) (by simp only [hw]; exact List.mem_cons_self ..) rfl
    simp only [hp, endDue_eq]
    omega
  case done hw =>
    rw [hw]
    by_cases hd : s.dropped = true <;> simp only [hd] <;> weigh <;> omega
  case landed hw hd => rw [hw]; simp only [hd]; weigh; omega
  case landedUnheard hw _ => rw [hw]; weigh; omega
  case lost.journal next _ hn _ _ _ hw =>
    rw [hw]
    cases next <;> weigh <;> first | omega | rw [running] | exact (hn rfl).elim
  case lost.illegal next _ hn _ _ _ _ _ hq _ =>
    rw [hq]
    cases next <;> weigh <;> first | omega | (rw [running]; omega) | exact (hn rfl).elim
  case lostQueued w rest _ _ _ hq =>
    rw [hq]
    obtain ⟨items, next⟩ := w
    rw [‹s.writing = none›]
    have := endDue_less (List.count .finished (rest.map (·.next))) s.phase
    cases next <;> weigh <;> first | omega | (rw [running]; omega)
  case write hq _ => rw [hq, ‹s.writing = none›]; weigh; rw [Nat.add_comm (List.count _ _)]; omega
  case spawnLost.illegal hq _ =>
    have hp := start _ (by rw [hq]; exact List.mem_append_right _ (List.mem_cons_self ..)) rfl
    rw [hq, hp]; weigh; omega
  case resumeLost.illegal hq _ => rw [hq]; weigh; omega
  case finishLost.illegal hq _ => rw [hq]; weigh; omega

end State
end Machine
