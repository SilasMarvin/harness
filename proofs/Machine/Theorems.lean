import Machine.Refine.Step

/-!
# The state machine keeps its promises

The theorems about the translated `step`, for every run: any inputs whatsoever, one after the other,
from `State::new`. The other files of this directory hold the proofs; to know what is proved, read
`Io`, `Trace`, `View` and this file.
-/

open Aeneas Aeneas.Std Result
open harness_kernel

namespace Machine

/-- `g` is the state of the kernel after `run`: each input it was given, with the effects that
`step` returned for it. The fields of `State` are private, so a driver has no other state. -/
inductive Run (keepParked : Bool) : List (io.Input × alloc.vec.Vec io.Effect) → kernel.State → Prop
  | new {g : kernel.State} : kernel.State.new keepParked = ok g → Run keepParked [] g
  | step {run : List (io.Input × alloc.vec.Vec io.Effect)} {g g' : kernel.State} {i : io.Input}
    {out : alloc.vec.Vec io.Effect} :
    Run keepParked run g → kernel.step g i = ok (out, g') → Run keepParked (run ++ [(i, out)]) g'

/-- What passed between the driver and the kernel, oldest first. -/
def View.log (run : List (io.Input × alloc.vec.Vec io.Effect)) : List Event :=
  run.flatMap fun (i, out) => .input (View.input i) :: (View.effects out).map .effect

/-- The bound on a run. A list of the kernel grows with the inputs, and `usize::MAX` is the most it
can hold: so 32 times the inputs, the messages and journal entries in them and the calls these ask
for must not exceed it. -/
def Bounded (log : List Event) : Prop := 32 * size log ≤ Usize.max

variable {keepParked : Bool} {run : List (io.Input × alloc.vec.Vec io.Effect)} {g : kernel.State}

namespace Refine

theorem log_snoc (i : io.Input) (out : alloc.vec.Vec io.Effect) : View.log (run ++ [(i, out)]) =
    View.log run ++ .input (View.input i) :: (View.effects out).map .effect := by
  simp [View.log]

theorem counted (i : io.Input) : (View.input i).Counted := by
  cases i <;> simp [View.input, Input.Counted]
  intro e _
  exact History.Refine.counted e

theorem kept_step (i : io.Input) {log : List Event} (k : State.Kept (between log g))
    (hl : (between log g).log = log) (b : Bounded (log ++ [.input (View.input i)])) :
    ∃ out g', kernel.step g i = ok (out, g') ∧
      between (log ++ .input (View.input i) :: (View.effects out).map .effect) g' =
        (between log g).step (View.input i) := by
  have hr := k.room (counted i)
  have hsize : size (log ++ [.input (View.input i)]) = size log + (View.input i).size := by
    simp [size_append, size]
  unfold Bounded at b
  rw [hsize] at b
  rw [hl] at hr
  have hp := (View.input i).uses_le
  refine step i k.good (counted i) ?_ (fun r h => ?_) (by omega)
  · cases i <;> simp only [View.input, Input.Seeds]
    · rename_i op seed
      have := (State.Input.seed_le (op := op.val) (seed := View.messages seed) (journal := [])).1
      simp only [View.input] at b
      omega
    · rename_i op journal seed
      have := (State.Input.seed_le (op := op.val) (seed := View.messages seed)
        (journal := journal.val.map History.View.entry)).2
      simp only [View.input] at b
      omega
  · have := k.seeded r h
    rw [hl] at this
    omega

/-- The kernel's state after a run is the model's, and what holds of the model after every step
holds of it. -/
theorem _root_.Machine.Run.model {P : State → Prop} (r : Run keepParked run g)
    (b : Bounded (View.log run)) (new : P (.new keepParked))
    (step : ∀ s i, State.Kept s → i.Counted → P s → P (s.step i)) :
    State.Kept (between (View.log run) g) ∧ P (between (View.log run) g) := by
  induction r with
  | new hg =>
    obtain ⟨g', h1, h2⟩ := Refine.new keepParked
    rw [hg, ok.injEq] at h1
    subst h1
    rw [show View.log [] = [] from rfl, h2]
    exact ⟨.new keepParked, new⟩
  | @step run g g' i out r hs ih =>
    rw [log_snoc] at b ⊢
    have b1 : Bounded (View.log run) := by
      unfold Bounded at b ⊢; rw [size_append] at b; omega
    have b2 : Bounded (View.log run ++ [.input (View.input i)]) := by
      unfold Bounded at b ⊢; rw [size_append] at b ⊢; simp only [size] at b ⊢; omega
    obtain ⟨k, p⟩ := ih b1
    obtain ⟨out', g'', h1, h2⟩ := kept_step i k (by simp [between, View.state, View.effects]) b2
    rw [hs, ok.injEq, Prod.mk.injEq] at h1
    obtain ⟨rfl, rfl⟩ := h1
    rw [h2]
    exact ⟨k.step (counted i), step _ _ k (counted i) p⟩

end Refine

/-! ## 1. `step` always returns -/

/-- A new kernel. -/
theorem new_total (keepParked : Bool) : ∃ g, kernel.State.new keepParked = ok g :=
  (Refine.new keepParked).imp fun _ h => h.1

/-- `step` takes any input in any state that a run gives, without a panic, an overflow or a loop
that does not end. -/
theorem step_total (r : Run keepParked run g) (i : io.Input)
    (b : Bounded (View.log run ++ [.input (View.input i)])) :
    ∃ out g', kernel.step g i = ok (out, g') := by
  have b1 : Bounded (View.log run) := by
    unfold Bounded at b ⊢; rw [size_append] at b; omega
  obtain ⟨out, g', h, -⟩ := Refine.kept_step i (r.model (P := fun _ => True) b1 trivial
    fun _ _ _ _ _ => trivial).1 (by simp [Refine.between, View.state, View.effects]) b
  exact ⟨out, g', h⟩

end Machine
