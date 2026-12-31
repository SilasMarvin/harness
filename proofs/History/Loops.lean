import Generated.Kernel

/-!
# Loops over a slice

Rules to prove what a translated `for x in xs.iter()` loop returns, for any kernel function.
-/

open Aeneas Aeneas.Std Result ControlFlow

namespace History.Loops

/-- A specification as an equation. -/
theorem ok_of_spec {α : Type} {x : Result α} {p : α → Prop} (h : WP.spec x p) :
    ∃ a, x = ok a ∧ p a := by
  cases x with
  | ret a => exact ⟨a, rfl, by simpa using h⟩
  | _ => simp at h

/-- What the iterator has yet to yield. -/
def rest {T : Type} (it : core.slice.iter.Iter T) : List T := it.slice.val.drop it.i

theorem next_nil {T : Type} {it : core.slice.iter.Iter T} (h : rest it = []) :
    core.slice.iter.IteratorSliceIter.next it = ok (none, it) := by
  have hle : it.slice.val.length ≤ it.i := List.drop_eq_nil_iff.mp h
  have : ¬ it.i < it.slice.len := by scalar_tac
  unfold core.slice.iter.IteratorSliceIter.next
  rw [dite_eq_right this]

theorem next_cons {T : Type} {it : core.slice.iter.Iter T} {x : T} {xs : List T}
    (h : rest it = x :: xs) :
    ∃ it', core.slice.iter.IteratorSliceIter.next it = ok (some x, it') ∧ rest it' = xs := by
  have hlt : it.i < it.slice.val.length := by
    apply Classical.byContradiction
    intro hn
    rw [rest, List.drop_eq_nil_of_le (by omega)] at h
    simp at h
  rw [rest, List.drop_eq_getElem_cons hlt, List.cons.injEq] at h
  refine ⟨⟨it.slice, it.i + 1⟩, ?_, h.2⟩
  have : it.i < it.slice.len := by scalar_tac
  unfold core.slice.iter.IteratorSliceIter.next
  rw [dite_eq_left this, ← h.1]
  rfl

theorem loop_cont {α β : Type} {body : α → Result (ControlFlow α β)} {x y : α}
    (h : body x = ok (cont y)) : loop body x = loop body y := by rw [loop, h, bind_ok]

theorem loop_done {α β : Type} {body : α → Result (ControlFlow α β)} {x : α} {b : β}
    (h : body x = ok (done b)) : loop body x = ok b := by rw [loop, h, bind_ok]

/-- To show what a loop over a slice returns, give an invariant of what is left of the slice and
the loop's other variables, `st`. `mk` packs them as the loop does. -/
theorem loop_iter {T S B α : Type} (mk : core.slice.iter.Iter T → S → α)
    {body : α → Result (ControlFlow α B)} (inv : List T → S → Prop) (post : B → Prop)
    (nil : ∀ it st, rest it = [] → inv [] st → ∃ b, body (mk it st) = ok (done b) ∧ post b)
    (cons : ∀ it st x xs, rest it = x :: xs → inv (x :: xs) st →
      (∃ it' st', body (mk it st) = ok (cont (mk it' st')) ∧ rest it' = xs ∧ inv xs st') ∨
        ∃ b, body (mk it st) = ok (done b) ∧ post b)
    {it : core.slice.iter.Iter T} {st : S} (start : inv (rest it) st) :
    ∃ b, loop body (mk it st) = ok b ∧ post b := by
  generalize hl : rest it = l at start
  induction l generalizing it st with
  | nil =>
    obtain ⟨b, hb, hp⟩ := nil it st hl start
    exact ⟨b, loop_done hb, hp⟩
  | cons x xs ih =>
    rcases cons it st x xs hl start with ⟨it', st', hb, hr, hi⟩ | ⟨b, hb, hp⟩
    · obtain ⟨b, h1, h2⟩ := ih hr hi
      exact ⟨b, (loop_cont hb).trans h1, h2⟩
    · exact ⟨b, loop_done hb, hp⟩

theorem rest_iter {T : Type} (s : Slice T) : rest ⟨s, 0⟩ = s.val := by simp [rest]

theorem push {T : Type} (v : alloc.vec.Vec T) (x : T) (h : v.val.length < Usize.max) :
    ∃ w, v.push x = ok w ∧ w.val = v.val ++ [x] := ok_of_spec (alloc.vec.Vec.push_spec v x h)

/-- Indexing a slice in bounds, as `while i < xs.len()` loops do. -/
theorem index {T : Type} (s : Slice T) (i : Usize) (h : i.val < s.val.length) :
    ∃ x, s.index_usize i = ok x ∧ s.val.drop i.val = x :: s.val.drop (i.val + 1) ∧
      s.val[i.val]? = some x := by
  obtain ⟨x, hx, hv⟩ := ok_of_spec (Slice.index_usize_spec s i h)
  have hv : x = s.val[i.val] := hv
  exact ⟨x, hx, by rw [hv, ← List.drop_eq_getElem_cons], by rw [hv, List.getElem?_eq_getElem]⟩

@[simp] theorem deref_val {T : Type} (v : alloc.vec.Vec T) : v.deref.val = v.val := by
  simp [alloc.vec.Vec.deref]

@[simp] theorem clone_ids (v : alloc.vec.Vec U64) :
    alloc.vec.CloneVec.clone core.clone.CloneU64 v = ok v := by
  obtain ⟨s, hs, rfl⟩ := ok_of_spec (Slice.clone_spec (clone := core.clone.CloneU64.clone)
    (s := v.slice) (by simp))
  simp [alloc.vec.CloneVec.clone, hs]

end History.Loops
