import History.Refine
import Machine.Room

/-!
# The small functions of the kernel, and its loops over a list it takes apart

Each lemma says what a translated function returns, as `History.Refine` does.
-/

open Aeneas Aeneas.Std Result ControlFlow
open harness_kernel

namespace Machine.Refine

open History (Msg)
open History.Loops

attribute [-simp] UScalar.neq_to_neq_val

-- The equations of `Machine.View`, for each constructor alone.
attribute [simp] View.reply.eq_1 View.reply.eq_2 View.error.eq_1 View.error.eq_2 View.error.eq_3
  View.error.eq_4 View.error.eq_5 View.error.eq_6 View.error.eq_7 View.error.eq_8 View.error.eq_9
  View.error.eq_10 View.error.eq_11 View.error.eq_12 View.error.eq_13 View.error.eq_14
  View.outcome.eq_1 View.outcome.eq_2 View.outcome.eq_3 View.outcome.eq_4 View.outcome.eq_5
  View.outcome.eq_6 View.source.eq_1 View.source.eq_2 View.source.eq_3 View.source.eq_4
  View.source.eq_5 View.source.eq_6 View.source.eq_7 View.source.eq_8 View.next.eq_1 View.next.eq_2
  View.next.eq_3 View.next.eq_4 View.next.eq_5 View.next.eq_6 View.next.eq_7 View.next.eq_8
  View.request.eq_1 View.request.eq_2 View.request.eq_3 View.request.eq_4 View.request.eq_5
  View.request.eq_6 View.request.eq_7 View.op.eq_1 View.op.eq_2 View.op.eq_3 View.op.eq_4
  View.op.eq_5 View.op.eq_6
  View.callEnd.eq_1 View.callEnd.eq_2 View.contextEnd.eq_1 View.contextEnd.eq_2 View.contextEnd.eq_3
  View.receive.eq_1 View.receive.eq_2 View.receive.eq_3 View.written.eq_1 View.written.eq_2
  View.written.eq_3 View.phase.eq_1 View.phase.eq_2 View.phase.eq_3 View.phase.eq_4 View.phase.eq_5
  View.phase.eq_6 View.effect.eq_1 View.effect.eq_2 View.effect.eq_3 View.effect.eq_4
  View.effect.eq_5 View.effect.eq_6 View.effect.eq_7 View.effect.eq_8 View.effect.eq_9
  View.effect.eq_10 View.effect.eq_11 View.effect.eq_12 View.effect.eq_13 History.View.cause.eq_1
  History.View.cause.eq_2 History.View.cause.eq_3

/-- `x` returns a state and effects that read as `s`. -/
def Gives (past : List Event) (x : Result (kernel.State × alloc.vec.Vec io.Effect)) (s : State) :
    Prop := ∃ g out, x = ok (g, out) ∧ View.state past g out = s

/-- `x` returns a state that reads, with the effects `out`, as `s`. -/
def GivesState (past : List Event) (out : alloc.vec.Vec io.Effect) (x : Result kernel.State)
    (s : State) : Prop := ∃ g, x = ok g ∧ View.state past g out = s

variable {past : List Event} {g : kernel.State} {out : alloc.vec.Vec io.Effect}
  {h : Option Held} {n : Nat}

theorem GivesState.gives {x : Result kernel.State} {s : State} (h1 : GivesState past out x s) :
    Gives past (do let g' ← x; ok (g', out)) s := by
  obtain ⟨g', h1, h2⟩ := h1
  exact ⟨g', out, by simp [h1], h2⟩

/-! ### The fields of a state -/

section
variable (past g out)

@[simp] theorem state_keepParked : (View.state past g out).keepParked = g.keep_parked := rfl
@[simp] theorem state_phase : (View.state past g out).phase = View.phase g.phase := rfl
@[simp] theorem state_history : (View.state past g out).history = History.View.history g.history :=
    rfl
@[simp] theorem state_stop : (View.state past g out).stop = g.stop.map History.View.cause := rfl
@[simp] theorem state_failed : (View.state past g out).failed = g.failed := rfl
@[simp] theorem state_ticket : (View.state past g out).ticket = g.ticket.val := rfl
@[simp] theorem state_resume : (View.state past g out).resume = g.resume.map View.resume := rfl
@[simp] theorem state_writing : (View.state past g out).writing = g.writing.map View.writing := rfl
@[simp] theorem state_queue : (View.state past g out).queue = g.queue.val.map View.write := rfl
@[simp] theorem state_op : (View.state past g out).op = View.op g.op := rfl
@[simp] theorem state_dropped : (View.state past g out).dropped = g.dropped := rfl
@[simp] theorem state_landed : (View.state past g out).landed = g.landed.map (·.val) := rfl
@[simp] theorem state_stepping : (View.state past g out).stepping = g.stepping := rfl
@[simp] theorem state_pending : (View.state past g out).pending = g.pending.val.map View.pending :=
    rfl
@[simp] theorem state_samples : (View.state past g out).samples = g.samples.val.map View.sample :=
    rfl
@[simp] theorem state_calls : (View.state past g out).calls = g.calls.val.map View.call := rfl
@[simp] theorem state_queued : (View.state past g out).queued = g.queued.val := rfl
@[simp] theorem state_taken : (View.state past g out).taken = g.taken.val := rfl
@[simp] theorem state_inboxClosed : (View.state past g out).inboxClosed = g.inbox_closed := rfl
@[simp] theorem state_waits : (View.state past g out).waits = g.waits.val.map View.wait := rfl
@[simp] theorem state_resting : (View.state past g out).resting = g.resting := rfl
@[simp] theorem state_roused : (View.state past g out).roused = History.View.ids g.roused.val :=
    rfl
@[simp] theorem state_served : (View.state past g out).served = g.served.val := rfl
@[simp] theorem state_interrupt : (View.state past g out).interrupt =
    g.interrupt.map View.interrupt := rfl
@[simp] theorem state_untold : (View.state past g out).untold = History.View.ids g.untold.val :=
    rfl
@[simp] theorem state_marks : (View.state past g out).marks = g.marks.val.map View.mark := rfl
@[simp] theorem state_telling : (View.state past g out).telling = History.View.ids g.telling.val :=
    rfl
@[simp] theorem state_childrenClosed : (View.state past g out).childrenClosed = g.children_closed :=
    rfl
@[simp] theorem state_log : (View.state past g out).log = past ++ (View.effects out).map .effect :=
    rfl

end

/-! ### Effects -/

theorem effects_push {w : alloc.vec.Vec io.Effect} {e : io.Effect} (hw : w.val = out.val ++ [e]) :
    View.effects w = View.effects out ++ [View.effect e] := by simp [View.effects, hw]

theorem state_push {w : alloc.vec.Vec io.Effect} {e : io.Effect} (hw : w.val = out.val ++ [e]) :
    View.state past g w = (View.state past g out).say (View.effect e) := by
  simp [View.state, State.say, effects_push hw]

theorem push_effect (e : io.Effect) (hl : out.val.length < Usize.max) :
    ∃ w, out.push e = ok w ∧ w.val = out.val ++ [e] ∧
      ∀ g, View.state past g w = (View.state past g out).say (View.effect e) := by
  obtain ⟨w, h1, h2⟩ := push out e hl
  exact ⟨w, h1, h2, fun g => state_push h2⟩

theorem tell (op : U64) (r : core.result.Result io.Outcome io.Error)
    (hl : out.val.length < Usize.max) :
    ∃ w, kernel.tell out op r = ok w ∧ w.val = out.val ++ [.Reply op r] ∧
      ∀ g, View.state past g w = (View.state past g out).tell op.val (View.reply r) :=
  push_effect (.Reply op r) hl

theorem Gives.of_bind {α : Type} {x : Result α} {a : α}
    {k : α → Result (kernel.State × alloc.vec.Vec io.Effect)} {s : State} (h1 : x = ok a)
    (h2 : Gives past (k a) s) : Gives past (do let a ← x; k a) s := by rwa [h1, bind_ok]

theorem one {T : Type} (x : T) : ∃ v, kernel.one x = ok v ∧ v.val = [x] := by
  obtain ⟨v, h1, h2⟩ := push (alloc.vec.Vec.new T) x (by simp; scalar_tac)
  exact ⟨v, h1, by simpa using h2⟩

/-- An item with a result for one call. -/
theorem results_item (call : U64) (source : io.Source) : ∃ v e, kernel.one call = ok v ∧
    kernel.results v = ok e ∧
      View.item ⟨e, source⟩ = ⟨results [call.val], View.source source⟩ := by
  obtain ⟨v, h1, h2⟩ := one call
  refine ⟨v, _, h1, rfl, ?_⟩
  simp [View.item, History.View.entry, History.View.message, results, h2, History.View.role]

theorem enqueue (items : alloc.vec.Vec io.Item) (next : kernel.Then)
    (hl : g.queue.val.length < Usize.max) :
    GivesState past out (kernel.write.State.enqueue g items next)
      ((View.state past g out).enqueue (View.items items) (View.next next)) := by
  obtain ⟨w, h1, h2⟩ := push g.queue ⟨items, next⟩ hl
  exact ⟨{ g with queue := w }, by simp [kernel.write.State.enqueue, h1],
    by simp [View.state, State.enqueue, h2, View.write]⟩

/-! ### Comparisons -/

@[simp] theorem receive_eq (a b : io.Receive) :
    io.Receive.Insts.CoreCmpPartialEqReceive.eq a b =
      ok (decide (View.receive a = View.receive b)) := by
  cases a <;> cases b <;>
    simp [io.Receive.Insts.CoreCmpPartialEqReceive.eq, io.Receive.read_discriminant, View.receive]

@[simp] theorem phase_eq (a b : kernel.Phase) :
    kernel.Phase.Insts.CoreCmpPartialEqPhase.eq a b =
      ok (decide (View.phase a = View.phase b)) := by
  cases a <;> cases b <;>
    simp [kernel.Phase.Insts.CoreCmpPartialEqPhase.eq, kernel.Phase.read_discriminant, View.phase]

@[simp] theorem phase_ne (a b : kernel.Phase) :
    core.cmp.PartialEq.ne.trait_default kernel.Phase.Insts.CoreCmpPartialEqPhase a b =
      ok (decide (View.phase a ≠ View.phase b)) := by
  simp [core.cmp.PartialEq.ne.trait_default, core.cmp.PartialEq.ne.default]

@[simp] theorem iter_eq {T : Type} (s : Slice T) : core.slice.Slice.iter s = ok ⟨s, 0⟩ := rfl

@[simp] theorem bind_into {T α : Type} (v : alloc.vec.Vec T)
    (k : alloc.vec.into_iter.IntoIter T → Result α) :
    (do let it ← alloc.vec.IntoIteratorVec.into_iter v; k it) = k v := by
  unfold alloc.vec.IntoIteratorVec.into_iter
  exact bind_ok (α := alloc.vec.into_iter.IntoIter T) v k

/-! ### Loops -/

/-- What an owning iterator has yet to yield. -/
def left {T : Type} (it : alloc.vec.into_iter.IntoIter T) : List T :=
  (show alloc.vec.Vec T from it).val

theorem into_nil {T : Type} {it : alloc.vec.into_iter.IntoIter T} (h : left it = []) :
    alloc.vec.into_iter.IteratorIntoIter.next it = ok (none, it) := by
  unfold alloc.vec.into_iter.IteratorIntoIter.next
  split
  · rfl
  · rename_i h'; exact absurd (h'.symm.trans h) (by simp)

theorem into_cons {T : Type} {it : alloc.vec.into_iter.IntoIter T} {x : T} {xs : List T}
    (h : left it = x :: xs) :
    ∃ it', alloc.vec.into_iter.IteratorIntoIter.next it = ok (some x, it') ∧ left it' = xs := by
  unfold alloc.vec.into_iter.IteratorIntoIter.next
  split
  · rename_i h'; exact absurd (h'.symm.trans h) (by simp)
  · rename_i y ys h'
    obtain ⟨rfl, rfl⟩ := List.cons.inj (h'.symm.trans h)
    exact ⟨_, rfl, by simp [left]⟩

/-- What a loop returns that goes over a list to its end: `P` relates its other variables to what
is left of the list. `mk` packs them as the loop does, and `fin` as its result. -/
theorem loop_all {I T S B α : Type} {next : I → Result (Option T × I)} {seq : I → List T}
    (next_nil : ∀ {it}, seq it = [] → next it = ok (none, it))
    (next_cons : ∀ {it x xs}, seq it = x :: xs → ∃ it', next it = ok (some x, it') ∧ seq it' = xs)
    (mk : I → S → α) (fin : S → B) {body : α → Result (ControlFlow α B)}
    (P : S → List T → Prop)
    (nil : ∀ it st, next it = ok (none, it) → P st [] → body (mk it st) = ok (done (fin st)))
    (cons : ∀ it it' st x xs, next it = ok (some x, it') → P st (x :: xs) →
      ∃ st', body (mk it st) = ok (cont (mk it' st')) ∧ P st' xs)
    {it : I} {st : S} (start : P st (seq it)) :
    ∃ st', loop body (mk it st) = ok (fin st') ∧ P st' [] := by
  generalize hl : seq it = l at start
  induction l generalizing it st with
  | nil => exact ⟨st, loop_done (nil it st (next_nil hl) start), start⟩
  | cons x xs ih =>
    obtain ⟨it', hn, hr⟩ := next_cons hl
    obtain ⟨st', hb, hi⟩ := cons it it' st x xs hn start
    obtain ⟨st'', h1, h2⟩ := ih hr hi
    exact ⟨st'', (loop_cont hb).trans h1, h2⟩

/-- `for x in xs.iter()` -/
theorem over_slice {T S B α : Type} (mk : core.slice.iter.Iter T → S → α) (fin : S → B)
    {body : α → Result (ControlFlow α B)} (P : S → List T → Prop)
    (nil : ∀ it st, core.slice.iter.IteratorSliceIter.next it = ok (none, it) → P st [] →
      body (mk it st) = ok (done (fin st)))
    (cons : ∀ it it' st x xs, core.slice.iter.IteratorSliceIter.next it = ok (some x, it') →
      P st (x :: xs) → ∃ st', body (mk it st) = ok (cont (mk it' st')) ∧ P st' xs)
    {s : Slice T} {st : S} (start : P st s.val) :
    ∃ st', loop body (mk ⟨s, 0⟩ st) = ok (fin st') ∧ P st' [] :=
  loop_all next_nil next_cons mk fin P nil cons (by rwa [rest_iter])

/-- `for x in xs` -/
theorem over_vec {T S B α : Type} (mk : alloc.vec.into_iter.IntoIter T → S → α) (fin : S → B)
    {body : α → Result (ControlFlow α B)} (P : S → List T → Prop)
    (nil : ∀ it st, alloc.vec.into_iter.IteratorIntoIter.next it = ok (none, it) → P st [] →
      body (mk it st) = ok (done (fin st)))
    (cons : ∀ it it' st x xs, alloc.vec.into_iter.IteratorIntoIter.next it = ok (some x, it') →
      P st (x :: xs) → ∃ st', body (mk it st) = ok (cont (mk it' st')) ∧ P st' xs)
    {v : alloc.vec.Vec T} {st : S} (start : P st v.val) :
    ∃ st', loop body (mk v st) = ok (fin st') ∧ P st' [] :=
  loop_all into_nil into_cons mk fin P nil cons start

/-- A loop over a slice that pushes `f x` for each `x`. -/
theorem push_slice {T E : Type} (f : T → E)
    {body : core.slice.iter.Iter T × alloc.vec.Vec E →
      Result (ControlFlow (core.slice.iter.Iter T × alloc.vec.Vec E) (alloc.vec.Vec E))}
    (nil : ∀ it w, core.slice.iter.IteratorSliceIter.next it = ok (none, it) →
      body (it, w) = ok (done w))
    (cons : ∀ it it' w w' x, core.slice.iter.IteratorSliceIter.next it = ok (some x, it') →
      w.push (f x) = ok w' → body (it, w) = ok (cont (it', w')))
    (s : Slice T) (w : alloc.vec.Vec E) (hl : w.val.length + s.val.length ≤ Usize.max) :
    ∃ w', loop body (⟨s, 0⟩, w) = ok w' ∧ w'.val = w.val ++ s.val.map f := by
  obtain ⟨w', h1, h2, h3⟩ := over_slice (fun it w => (it, w)) id (body := body)
    (P := fun w' l => w'.val.length + l.length = w.val.length + s.val.length ∧
      w'.val ++ l.map f = w.val ++ s.val.map f)
    (fun it w hn _ => nil it w hn)
    (fun it it' v x xs hn ⟨h1, h2⟩ => by
      simp only [List.length_cons] at h1
      obtain ⟨v', h3, h4⟩ := push v (f x) (by omega)
      exact ⟨v', cons it it' v v' x hn h3, by simp [h4]; omega, by rw [← h2]; simp [h4]⟩)
    (s := s) (st := w) ⟨rfl, rfl⟩
  exact ⟨w', h1, by simpa using h3⟩

/-- A loop over a list taken from its place that pushes `f x` for each `x`. -/
theorem push_vec {T E : Type} (f : T → E)
    {body : alloc.vec.into_iter.IntoIter T × alloc.vec.Vec E →
      Result (ControlFlow (alloc.vec.into_iter.IntoIter T × alloc.vec.Vec E) (alloc.vec.Vec E))}
    (nil : ∀ it w, alloc.vec.into_iter.IteratorIntoIter.next it = ok (none, it) →
      body (it, w) = ok (done w))
    (cons : ∀ it it' w w' x, alloc.vec.into_iter.IteratorIntoIter.next it = ok (some x, it') →
      w.push (f x) = ok w' → body (it, w) = ok (cont (it', w')))
    (s : alloc.vec.Vec T) (w : alloc.vec.Vec E) (hl : w.val.length + s.val.length ≤ Usize.max) :
    ∃ w', loop body (s, w) = ok w' ∧ w'.val = w.val ++ s.val.map f := by
  obtain ⟨w', h1, h2, h3⟩ := over_vec (fun it w => (it, w)) id (body := body)
    (P := fun w' l => w'.val.length + l.length = w.val.length + s.val.length ∧
      w'.val ++ l.map f = w.val ++ s.val.map f)
    (fun it w hn _ => nil it w hn)
    (fun it it' v x xs hn ⟨h1, h2⟩ => by
      simp only [List.length_cons] at h1
      obtain ⟨v', h3, h4⟩ := push v (f x) (by omega)
      exact ⟨v', cons it it' v v' x hn h3, by simp [h4]; omega, by rw [← h2]; simp [h4]⟩)
    (v := s) (st := w) ⟨rfl, rfl⟩
  exact ⟨w', h1, by simpa using h3⟩

/-- A loop over a slice that looks for an `x` with `p x`. -/
theorem any_slice {T : Type} (p : T → Bool)
    {body : core.slice.iter.Iter T → Result (ControlFlow (core.slice.iter.Iter T) Bool)}
    (nil : ∀ it, core.slice.iter.IteratorSliceIter.next it = ok (none, it) →
      body it = ok (done false))
    (cons : ∀ it it' x, core.slice.iter.IteratorSliceIter.next it = ok (some x, it') →
      body it = ok (if p x then done true else cont it'))
    (s : Slice T) : loop body ⟨s, 0⟩ = ok (s.val.any p) := by
  obtain ⟨b, h1, h2⟩ := loop_iter (S := Unit) (fun it _ => it) (body := body)
    (inv := fun l _ => l.any p = s.val.any p) (post := fun b => b = s.val.any p)
    (fun it _ h hi => ⟨false, nil it (next_nil h), by simpa using hi⟩)
    (fun it _ x xs h hi => by
      obtain ⟨it', h1, h2⟩ := next_cons h
      cases hp : p x with
      | true => exact .inr ⟨true, by simp [cons it it' x h1, hp], by simpa [hp] using hi⟩
      | false => exact .inl ⟨it', (), by simp [cons it it' x h1, hp], h2, by simpa [hp] using hi⟩)
    (it := ⟨s, 0⟩) (st := ()) (by rw [rest_iter])
  rw [h1, h2]

/-! ### Room -/

/-- `n` more fit into every list, in the terms of the translated state. -/
structure Small (g : kernel.State) (out : alloc.vec.Vec io.Effect) (n : Nat) : Prop where
  lists : out.val.length + 2 * g.queue.val.length + 3 * g.pending.val.length +
    g.samples.val.length + 3 * g.waits.val.length + g.roused.val.length + g.marks.val.length +
    g.untold.val.length + g.telling.val.length +
    5 * g.calls.val.length + (g.calls.val.map (·.writes.val)).sum +
    (g.interrupt.map View.interrupt).toList.length + n ≤ Usize.max
  opened : out.val.length + g.history.open.val.length + n ≤ Usize.max
  starting : out.val.length + g.calls.val.length +
    unstarted (History.View.ids g.history.open.val) (g.calls.val.map View.call) + n ≤ Usize.max

theorem _root_.Machine.Room.small (r : Room past (View.state past g out) h n)
    (hn : (History.View.history g.history).opened.Nodup) : Small g out n := by
  refine ⟨r.lists, r.opened hn, ?_⟩
  unfold Room State.load at r
  rw [logLoad_one] at r
  have h1 := length_le_sum (g.calls.val.map View.call) (·.load) (by
    intro c; unfold Call.load; split <;> (try split) <;> omega)
  simp only [View.state, View.effects, List.length_append, List.length_map, callsLoad,
    History.View.history] at r h1
  omega

theorem _root_.Machine.Fit.small (f : Fit past (View.state past g out) h n) : Small g out n :=
  f.room.small f.good.distinct

/-- The state fits with the operations that wait, `ps` in place of `g.pending`. The loop over them
takes them from the state. -/
def Fits (past : List Event) (g : kernel.State) (out : alloc.vec.Vec io.Effect) (h : Option Held)
    (n : Nat) : Prop :=
  ∃ ps, ((View.state past g out).pending.map (·.load)).sum ≤ (ps.map (·.load)).sum ∧
    Fit past { View.state past g out with pending := ps } h n

theorem _root_.Machine.Fit.fits (f : Fit past (View.state past g out) h n) : Fits past g out h n :=
  ⟨_, Nat.le_refl _, f⟩

theorem Fits.small (f : Fits past g out h n) : Small g out n := by
  obtain ⟨ps, hl, f⟩ := f
  refine Room.small (past := past) (h := h) ?_ f.good.distinct
  have := f.room
  simp only [Room, State.load] at this ⊢
  omega

/-- What else changes does not matter. -/
theorem Small.fields {g' : kernel.State} (f : Small g out n) (h1 : g'.queue = g.queue := by rfl)
    (h2 : g'.pending = g.pending := by rfl) (h3 : g'.samples = g.samples := by rfl)
    (h4 : g'.waits = g.waits := by rfl) (h5 : g'.marks = g.marks := by rfl)
    (h6 : g'.telling = g.telling := by rfl) (h7 : g'.calls = g.calls := by rfl)
    (h8 : g'.interrupt = g.interrupt := by rfl) (h10 : g'.roused = g.roused := by rfl)
    (h11 : g'.untold = g.untold := by rfl) (h9 : g'.history = g.history := by rfl) :
    Small g' out n :=
  ⟨by rw [h1, h2, h3, h4, h5, h6, h7, h8, h10, h11]; exact f.lists, by rw [h9]; exact f.opened,
    by rw [h7, h9]; exact f.starting⟩

/-- More effects take up room. -/
theorem Small.wider {w : alloc.vec.Vec io.Effect} {m : Nat} (f : Small g out n)
    (hw : w.val.length + m ≤ out.val.length + n) : Small g w m :=
  ⟨by have := f.lists; omega, by have := f.opened; omega, by have := f.starting; omega⟩

theorem Small.le {m : Nat} (f : Small g out n) (hm : m ≤ n) : Small g out m :=
  ⟨by have := f.lists; omega, by have := f.opened; omega, by have := f.starting; omega⟩

end Machine.Refine
