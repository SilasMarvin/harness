import History.Loops
import Machine.Size
import Machine.View

/-!
# Every list of a state that fits has room

`Fit past s h n`: the state may take `n` more of anything in this step, with `past` what happened
before it. An action uses up what `Act` says.
-/

open Aeneas Aeneas.Std
open harness_kernel

namespace Machine

open State

/-- The load of `s` leaves `n` to spare. -/
def Room (past : List Event) (s : State) (h : Option Held) (n : Nat) : Prop :=
  load 1 s h + n ≤ Usize.max + past.length

/-- The same of a state that the kernel may act on. -/
structure Fit (past : List Event) (s : State) (h : Option Held) (n : Nat) : Prop where
  good : Fair s
  room : Room past s h n

variable {i : Input} {n m k : Nat} {past : List Event} {s s' : State} {h h' : Option Held}

/-- Actions use up what they add. -/
theorem Fit.acts (f : Fit past s h (k + n)) (a : Acts i n 0 s h s' h') : Fit past s' h' k where
  good := f.good.acts a
  room := by
    have := load_acts 1 (.inr rfl) f.good a
    have := f.room
    unfold Room at *
    omega

theorem Fit.free (f : Fit past s h n) (a : Acts i 0 0 s h s' h') : Fit past s' h' n := Fit.acts f a

theorem Fit.le (f : Fit past s h n) (hm : m ≤ n) : Fit past s h m :=
  ⟨f.good, by have := f.room; unfold Room at *; omega⟩

/-- No list of a state is longer than its load. -/
theorem Room.lists {g : kernel.State} {out : alloc.vec.Vec io.Effect}
    (r : Room past (View.state past g out) h n) :
    out.val.length + 2 * g.queue.val.length + 3 * g.pending.val.length + g.samples.val.length +
      3 * g.waits.val.length + g.roused.val.length + g.marks.val.length + g.untold.val.length +
      g.telling.val.length + 5 * g.calls.val.length +
      (g.calls.val.map (·.writes.val)).sum + (g.interrupt.map View.interrupt).toList.length + n ≤
        Usize.max := by
  unfold Room load at r
  rw [logLoad_one] at r
  have h1 := length_le_sum (g.samples.val.map View.sample) (·.load)
    (by intro x; unfold Sample.load; split <;> omega)
  have h2 : 5 * g.calls.val.length ≤
      callsLoad (History.View.history g.history).opened (g.calls.val.map View.call) := by
    refine Nat.le_trans ?_ (le_callsLoad _ _)
    induction g.calls.val with
    | nil => simp
    | cons c cs ih =>
      have : 5 ≤ (View.call c).load := by unfold Call.load; split <;> (try split) <;> omega
      simp only [List.length_cons, List.map_cons, List.sum_cons]; omega
  have h4 := pending_load (g.pending.val.map View.pending)
  have h3 : ((g.calls.val.map View.call).map (·.writes)).sum =
      (g.calls.val.map (·.writes.val)).sum := by rw [List.map_map]; rfl
  simp only [View.state, View.effects, List.length_append, List.length_map,
    History.View.ids] at r h1 h3 h4 ⊢
  omega

/-- There are no more open calls than the load says either. -/
theorem Room.opened {g : kernel.State} {out : alloc.vec.Vec io.Effect}
    (r : Room past (View.state past g out) h n)
    (hn : (History.View.history g.history).opened.Nodup) :
    out.val.length + g.history.open.val.length + n ≤ Usize.max := by
  unfold Room load at r
  rw [logLoad_one] at r
  have h1 : (History.View.history g.history).opened.length ≤
      callsLoad (History.View.history g.history).opened (g.calls.val.map View.call) := by
    generalize (History.View.history g.history).opened = opened at hn
    generalize g.calls.val.map View.call = calls
    have h2 := List.length_eq_countP_add_countP (fun x => decide (x ∉ calls.map (·.id)))
      (l := opened)
    have h3 : opened.countP (fun x => decide ¬ decide (x ∉ calls.map (·.id)) = true) ≤
        calls.length := by
      rw [List.countP_eq_length_filter, ← calls.length_map (·.id)]
      exact (hn.filter _).length_le_of_subset (fun x hx => by simpa using (List.mem_filter.mp hx).2)
    have h4 := length_le_sum calls (·.load) (by
      intro c; unfold Call.load; split <;> (try split) <;> omega)
    simp only [callsLoad, unstarted]
    omega
  simp only [View.state, View.effects, List.length_append, List.length_map, History.View.history,
    History.View.ids] at r h1 ⊢
  omega

end Machine
