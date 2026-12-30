import Machine.Run

/-!
# The tickets the kernel has yet to answer
-/

namespace Machine

open History

/-- The ticket to answer when the write is acknowledged or lost, if no other part of the state holds
it. -/
def Then.owed : Then → List Nat
  | .spawned op | .resumed op | .recorded op | .reported op => [op]
  | .call _ op => op.toList
  | .done _ _ _ | .sampled _ | .finished => []

@[simp] theorem Then.owed_spawned (op : Nat) : (Then.spawned op).owed = [op] := rfl
@[simp] theorem Then.owed_resumed (op : Nat) : (Then.resumed op).owed = [op] := rfl
@[simp] theorem Then.owed_recorded (op : Nat) : (Then.recorded op).owed = [op] := rfl
@[simp] theorem Then.owed_reported (op : Nat) : (Then.reported op).owed = [op] := rfl
@[simp] theorem Then.owed_call (c : Nat) (op : Option Nat) : (Then.call c op).owed = op.toList :=
  rfl
@[simp] theorem Then.owed_done (op : Nat) (r : Reply) (l : Bool) : (Then.done op r l).owed = [] :=
  rfl
@[simp] theorem Then.owed_sampled (op : Nat) : (Then.sampled op).owed = [] := rfl
@[simp] theorem Then.owed_finished : Then.finished.owed = [] := rfl

@[simp] theorem replies_append (a b : List Event) : replies (a ++ b) = replies a ++ replies b := by
  simp [replies]

@[simp] theorem replies_nil : replies [] = [] := rfl

@[simp] theorem replies_cons (e : Effect) (es : List Event) : replies (.effect e :: es) =
    (match e with
      | .reply op _ => [op]
      | _ => []) ++ replies es := by
  cases e <;> rfl

@[simp] theorem replies_map {α : Type} (l : List α) (f : α → Nat) (r : α → Reply) :
    replies (l.map fun x => .effect (.reply (f x) (r x))) = l.map f := by
  induction l <;> simp_all

@[simp] theorem replies_option {α : Type} (o : Option α) (f : α → Nat) (r : α → Reply) :
    replies (o.map fun x => .effect (.reply (f x) (r x))).toList = (o.map f).toList := by
  cases o <;> rfl

@[simp] theorem replies_map' {α : Type} (l : List α) (f : α → Effect)
    (h : ∀ x, ∀ op r, f x ≠ .reply op r) : replies (l.map fun x => .effect (f x)) = [] := by
  induction l with
  | nil => rfl
  | cons x l ih =>
    rw [List.map_cons, replies_cons, ih]
    cases hx : f x <;> first | rfl | exact absurd hx (h x _ _)

namespace State

variable {i : Input} {n m : Nat} {s s' : State} {h h' : Option Held}

/-- The ticket of the operation in progress, unless it was dropped and so answered. -/
def opOwed (dropped : Bool) (op : Op) : List Nat := if dropped then [] else op.ticket.toList

@[simp] theorem opOwed_true (op : Op) : opOwed true op = [] := rfl
@[simp] theorem opOwed_none (d : Bool) : opOwed d .none = [] := by cases d <;> rfl
@[simp] theorem opOwed_reporting (d : Bool) (x : Nat) : opOwed d (.reporting x) = [] := by
  cases d <;> rfl
@[simp] theorem opOwed_context (op : Nat) (c : Bool) : opOwed false (.context op c) = [op] := rfl
@[simp] theorem opOwed_call (op : Nat) (c : Bool) : opOwed false (.call op c) = [op] := rfl
@[simp] theorem opOwed_dispatch (op m : Nat) : opOwed false (.dispatch op m) = [op] := rfl
@[simp] theorem opOwed_writing (op : Nat) : opOwed false (.writing op) = [op] := rfl

/-- The tickets of the operations that wait to begin. -/
def pendingOwed (l : List Pending) : List Nat := (l.filter (!·.dropped)).map (·.op)

@[simp] theorem pendingOwed_nil : pendingOwed [] = [] := rfl
@[simp] theorem pendingOwed_cons (p : Pending) (l : List Pending) :
    pendingOwed (p :: l) = (if p.dropped then [] else [p.op]) ++ pendingOwed l := by
  cases h : p.dropped <;> simp [pendingOwed, h]
@[simp] theorem pendingOwed_append (a b : List Pending) :
    pendingOwed (a ++ b) = pendingOwed a ++ pendingOwed b := by simp [pendingOwed]

@[simp] theorem pendingOwed_dropAll (l : List Pending) : pendingOwed (State.dropAll l) = [] := by
  rw [pendingOwed, List.map_eq_nil_iff, List.filter_eq_nil_iff]
  intro p hp
  simp [State.dropAll_dropped p hp]

theorem count_without {α : Type} (l : List α) (f : α → Nat) (op t : Nat) :
    ((l.filter fun x => decide (f x ≠ op)).map f).count t =
      if t = op then 0 else (l.map f).count t := by
  induction l with
  | nil => simp
  | cons x l ih => by_cases h : f x = op <;> simp_all [List.count_cons] <;> grind

theorem pendingOwed_drop (l : List Pending) (op t : Nat) :
    (pendingOwed ((l.map (Pending.drop op)).filter
      fun p => !p.dropped || isDispatch p.request)).count t =
      if t = op then 0 else (pendingOwed l).count t := by
  induction l with
  | nil => simp
  | cons p l ih =>
    simp only [List.map_cons, List.filter_cons]
    by_cases h : p.op = op <;> cases hd : p.dropped <;> cases hr : isDispatch p.request <;>
      simp_all [Pending.drop, List.count_cons] <;> grind

/-- The tickets the kernel has yet to answer. -/
def owed (s : State) (h : Option Held) : List Nat :=
  h.toList.map Held.op ++ s.resume.toList.map Resume.op ++ s.thens.flatMap Then.owed ++
    opOwed s.dropped s.op ++ pendingOwed s.pending ++ s.samples.map Sample.op ++
    s.waits.map Wait.op ++ s.interrupt.toList.map Interrupt.op ++
    s.marks.map (fun m => m.interrupt.op) ++ s.telling

theorem pendingOwed_eq (l : List Pending) :
    (l.filter fun p => !p.dropped).map Pending.op = pendingOwed l := rfl

/-- The filter by name, as the state has it. -/
theorem count_samples (l : List Sample) (op t : Nat) :
    ((l.filter fun x => !decide (x.op = op)).map Sample.op).count t =
      if t = op then 0 else (l.map Sample.op).count t := by
  simpa using count_without l Sample.op op t

theorem count_waits (l : List Wait) (op t : Nat) :
    ((l.filter fun x => !decide (x.op = op)).map Wait.op).count t =
      if t = op then 0 else (l.map Wait.op).count t := by
  simpa using count_without l Wait.op op t

theorem count_telling (l : List Nat) (op t : Nat) :
    (St.without l op).count t = if t = op then 0 else l.count t := by
  have := count_without l id op t
  rwa [List.map_id, List.map_id] at this

theorem count_op (l : List Sample) (op : Nat) :
    l.any (·.op = op) = true ↔ 0 < (l.map Sample.op).count op := by
  rw [List.count_pos_iff]; simp

theorem planned_op {op : Nat} {journal : List Entry} {seed : List Msg} {x : St × Resume}
    (h : s.planResume op journal seed = .ok x) : x.2.op = op := by
  unfold planResume at h
  repeat' split at h
  all_goals grind

/-- A cut sample is asked for by the same ticket. -/
@[simp] theorem cut_ops (l : List Sample) (by_ : Option Nat) :
    (l.map fun x => (if x.cut = false ∧ x.ended = false then
      { op := x.op, cut := true, by_ := by_, ended := x.ended } else x).op) = l.map Sample.op :=
  List.map_congr_left fun x _ => by split <;> rfl

set_option hygiene false in
/-- Count the tickets of both sides. -/
local macro "tally" : tactic => `(tactic| (simp [*, Function.comp_def, List.count_cons,
  Pending.held, pendingOwed_eq, Op.ticket, count_samples, count_waits, count_telling,
  pendingOwed_drop] at one ⊢ <;> omega))

theorem owed_unwritten (next : Then) (t : Nat) (h0 : next.isStart = false)
    (h1 : ∀ op r l, next = .done op r l → s.op = .writing op)
    (h2 : ∀ op, next = .reported op → s.op = .reporting op)
    (one : (next.owed ++ s.owed none).count t ≤ 1) :
    ((s.unwritten next).owed none ++ replies (s.unwritten next).log).count t =
      (next.owed ++ s.owed none ++ replies s.log).count t := by
  rw [unwritten_eq]
  unfold owed thens at one ⊢
  cases next
  case done op r l =>
    have ho := h1 op r l rfl
    rcases Bool.eq_false_or_eq_true s.dropped with hd | hd <;> tally
  case reported op => have ho := h2 op rfl; tally
  case sampled op =>
    have hc := count_op s.samples op
    cases hs : s.samples.any (·.op = op) with
    | true =>
      have := hc.mp hs
      clear hc
      simp only [hs, ite_true] at one ⊢
      clear hs
      by_cases ht : t = op
      · subst ht; tally
      · have := Ne.symm ht; tally
    | false =>
      have : ¬ 0 < (s.samples.map Sample.op).count op := fun h => by simp [hc.mpr h] at hs
      clear hc
      simp only [hs, Bool.false_eq_true, ite_false] at one ⊢
      clear hs
      by_cases ht : t = op
      · subst ht; tally
      · tally
  case spawned => simp [Then.isStart] at h0
  case resumed => simp [Then.isStart] at h0
  all_goals tally

theorem count_waiting (s : State) (op : Nat) :
    (s.waits.any (·.op = op) || s.pending.any (fun p => p.op = op ∧ ¬ p.dropped)) = true ↔
      0 < (s.waits.map Wait.op).count op + (pendingOwed s.pending).count op := by
  have h1 : 0 < (s.waits.map Wait.op).count op ↔ ∃ x ∈ s.waits, x.op = op := by
    rw [List.count_pos_iff]; simp
  have h2 : 0 < (pendingOwed s.pending).count op ↔
      ∃ p ∈ s.pending, p.op = op ∧ p.dropped = false := by
    rw [List.count_pos_iff]; simp [pendingOwed]; grind
  rw [Nat.add_pos_iff_pos_or_pos, h1, h2]
  simp

/-- What is lost was owed. -/
theorem owed_lost {next : Then} {t : State} (l : Lost i s next t) (x : Nat) :
    (s.owed none).count x = (next.owed ++ t.owed none).count x ∧ replies t.log = replies s.log ∧
      t.op = s.op ∧ next ∈ s.thens := by
  unfold owed
  cases l with
  | journal _ _ hw => refine ⟨?_, rfl, rfl, ?_⟩ <;> simp [thens, hw, List.count_append]; omega
  | illegal _ hw hq _ =>
    refine ⟨?_, rfl, rfl, ?_⟩ <;> simp [thens, hw, hq, List.count_append]; omega

theorem owed_loses {next : Then} {t : State} (l : Lost i s next t) (h0 : next.isStart = false)
    (k : Sound s) (x : Nat) (one : (s.owed none).count x ≤ 1) :
    ((({ t with failed := true } : State).unwritten next).owed none ++
      replies (({ t with failed := true } : State).unwritten next).log).count x =
        (s.owed none ++ replies s.log).count x := by
  obtain ⟨h1, h2, h3, h4⟩ := owed_lost l x
  have := owed_unwritten (s := { t with failed := true }) next x h0
    (fun op r l h => h3.trans (k.done op r l (h ▸ h4)))
    (fun op h => h3.trans (k.reported op (h ▸ h4))) (h1 ▸ one)
  refine this.trans ?_
  show (next.owed ++ t.owed none ++ replies t.log).count x = _
  rw [h2]
  simp only [List.count_append] at h1 ⊢
  omega

theorem owed_loses' {w : Write} {rest : List Write} (hf : s.failed = true) (hw : s.writing = none)
    (hq : s.queue = w :: rest) (k : Sound s) (x : Nat) (one : (s.owed none).count x ≤ 1) :
    ((({ s with queue := rest } : State).unwritten w.next).owed none ++
      replies (({ s with queue := rest } : State).unwritten w.next).log).count x =
        (s.owed none ++ replies s.log).count x := by
  have ht : w.next ∈ s.thens := by simp [thens, hq]
  have h1 : (s.owed none).count x =
      (w.next.owed ++ ({ s with queue := rest } : State).owed none).count x := by
    unfold owed; simp [thens, hw, hq, List.count_append]; omega
  have h0 : w.next.isStart = false := by
    have hp := k.phase
    refine Bool.eq_false_iff.mpr fun h => ?_
    cases h2 : s.phase <;> rw [h2] at hp <;> simp only [InPhase] at hp
    case new => simp [hf] at hp
    case starting => simp [hf] at hp
    case running => simp [hp.2 _ ht] at h
    case finishing => simp [hp.2.1 _ ht] at h
    case over => simp [hp.2.2.1] at ht
    case closing =>
      rcases hp.2.2 with h3 | ⟨-, h3⟩
      · simp [h3.starts _ ht] at h
      · have := h3 _ ht
        cases hn : w.next <;> simp_all [Then.isRecord, Then.isStart]
  have := owed_unwritten (s := { s with queue := rest }) w.next x h0
    (fun op r l h => k.done op r l (h ▸ ht)) (fun op h => k.reported op (h ▸ ht)) (h1 ▸ one)
  refine this.trans ?_
  show (w.next.owed ++ ({ s with queue := rest } : State).owed none ++ replies s.log).count x = _
  simp only [List.count_append] at h1 ⊢
  omega

set_option maxHeartbeats 8000000 in
theorem owed_act (a : Act i n m s h s' h') (k : Sound s) (all : ∀ t, (s.owed h).count t ≤ 1) :
    ∀ t, (s'.owed h' ++ replies s'.log).count t = (s.owed h ++ replies s.log).count t := by
  intro t
  have one := all t
  clear all
  have h1 := k.dropped
  have h2 := k.phase
  unfold owed at one ⊢
  have h3 : s.phase = .new → s.resume = none := fun h => by rw [h] at h2; exact h2.2.2.1
  have h4 : s.op = .none → s.dropped = false := fun h => by
    cases hd : s.dropped <;> simp_all
  have h5 : ∀ {t op r l}, s.writing = some ⟨t, .done op r l⟩ → s.op = .writing op :=
    fun h => k.done _ _ _ (by simp only [thens, h]; exact List.mem_cons_self ..)
  have h6 : ∀ {t op}, s.writing = some ⟨t, .reported op⟩ → s.op = .reporting op :=
    fun h => k.reported _ (by simp only [thens, h]; exact List.mem_cons_self ..)
  cases a
  case lost h7 _ l => exact owed_loses l h7 k t one
  case lostQueued _ hf hw hq => exact owed_loses' hf hw hq k t one
  all_goals (try cases ‹Lost _ _ _ _›) <;> (try forms)
  case resume hr => have := planned_op hr; simp only at this; tally
  case chainEnded hd ho _ => rcases ho with ho | ho <;> tally
  case dropRunning ho hd => rcases ho with ⟨m, ho⟩ | ho <;> tally
  case answerOpen ho _ _ _ _ _ => cases hd : s.dropped <;> tally
  case started ho _ _ => rcases ho with rfl | rfl <;> tally
  case refusedStart ho _ _ _ => rcases ho with rfl | rfl <;> tally
  case done => have ho := h5 ‹_›; rcases Bool.eq_false_or_eq_true s.dropped with hd | hd <;> tally
  case landed => have ho := h5 ‹_›; tally
  case returned => cases ho : s.op <;> cases hd : s.dropped <;> tally
  case' abortOp | interrupt | markHit =>
    cases ho : s.op <;> (try cases ‹Bool›) <;> cases hd : s.dropped <;> tally
  case abortCalls => cases ho : s.op <;> tally
  case takeSample x messages _ _ _ _ =>
    have hx : x ∈ s.samples := ‹_›
    have := List.count_pos_iff.mpr (List.mem_map_of_mem (f := Sample.op) hx)
    by_cases ht : t = x.op
    · subst ht; tally
    · have := Ne.symm ht; tally
  case dropSample op _ hx =>
    have : 0 < (s.samples.map Sample.op).count op := List.count_pos_iff.mpr (by simpa using hx)
    clear hx
    by_cases ht : t = op
    · subst ht; tally
    · have := Ne.symm ht; tally
  case dropTold op _ ho =>
    have : 0 < s.telling.count op := List.count_pos_iff.mpr ho
    by_cases ht : t = op
    · subst ht; tally
    · have := Ne.symm ht; tally
  case dropWaiting op _ h7 h8 =>
    have hc := count_waiting s op
    cases hb : (s.waits.any (·.op = op) || s.pending.any (fun p => p.op = op ∧ ¬ p.dropped)) with
    | true =>
      have := hc.mp hb
      clear hc
      simp only [hb, ite_true] at one ⊢
      clear hb h7 h8
      by_cases ht : t = op
      · subst ht; tally
      · have := Ne.symm ht; tally
    | false =>
      have : ¬ 0 < (s.waits.map Wait.op).count op + (pendingOwed s.pending).count op :=
        fun h => absurd ((hc.mpr h).symm.trans hb) (by simp)
      clear hc
      simp only [hb, Bool.false_eq_true, ite_false] at one ⊢
      clear hb h7 h8
      by_cases ht : t = op
      · subst ht; tally
      · tally
  case sampled after op _ _ hw =>
    have hc := count_op s.samples op
    cases hs : s.samples.any (·.op = op) with
    | true =>
      have := hc.mp hs
      clear hc
      simp only [hs, ite_true] at one ⊢
      clear hs
      by_cases ht : t = op
      · subst ht; tally
      · have := Ne.symm ht; tally
    | false =>
      have : ¬ 0 < (s.samples.map Sample.op).count op := fun h => by simp [hc.mpr h] at hs
      clear hc
      simp only [hs, Bool.false_eq_true, ite_false] at one ⊢
      clear hs
      by_cases ht : t = op
      · subst ht; tally
      · tally
  case reported => have ho := h6 ‹_›; tally
  all_goals clear h1 h2 h5 h6
  all_goals tally

end State
end Machine
