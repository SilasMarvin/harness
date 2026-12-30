import Machine.Refine.Lose
import Machine.Refine.Messages
import Machine.Refine.Start
import Machine.Refine.Inbox

/-!
# What every step ends with
-/

open Aeneas Aeneas.Std Result ControlFlow
open harness_kernel

namespace Machine.Refine

open History.Loops State

variable {past : List Event} {g : kernel.State} {out : alloc.vec.Vec io.Effect} {n : Nat}

theorem Gives.of_bind {α : Type} {x : Result α} {a : α}
    {k : α → Result (kernel.State × alloc.vec.Vec io.Effect)} {s : State} (h1 : x = ok a)
    (h2 : Gives past (k a) s) : Gives past (do let a ← x; k a) s := by rwa [h1, bind_ok]

/-- The loop that takes the first write from the queue. -/
theorem first_write (queue : alloc.vec.Vec kernel.Write) : ∃ v,
    kernel.write.State.write_next_loop queue (alloc.vec.Vec.new kernel.Write) none =
      ok (v, queue.val.head?) ∧ v.val = queue.val.tail := by
  obtain ⟨⟨v, o⟩, h1, h2⟩ := over_vec
    (fun it (st : alloc.vec.Vec kernel.Write × Option kernel.Write) => (it, st.1, st.2)) id
    (body := fun (it, v, o) => kernel.write.State.write_next_loop.body it v o)
    (P := fun st l => (st.2 = none ∧ st.1.val = [] ∧ l = queue.val) ∨
      ∃ w, st.2 = some w ∧ queue.val = w :: st.1.val ++ l)
    (by intro it st hn _; simp [kernel.write.State.write_next_loop.body, hn])
    (by
      rintro it it' ⟨v, o⟩ x xs hn (⟨h1, h2, h3⟩ | ⟨w, h1, h2⟩) <;> dsimp only at h1 h2 <;> subst h1
      · exact ⟨(v, some x), by simp [kernel.write.State.write_next_loop.body, hn],
          .inr ⟨x, rfl, by simp [h2, ← h3]⟩⟩
      · obtain ⟨v', h3, h4⟩ := push v x (by
          have := queue.property
          have := congrArg List.length h2
          simp at this; scalar_tac)
        exact ⟨(v', some w), by simp [kernel.write.State.write_next_loop.body, hn, h3],
          .inr ⟨w, rfl, by simp [h2, h4]⟩⟩)
    (v := queue) (st := (alloc.vec.Vec.new kernel.Write, none)) (.inl ⟨rfl, by simp, rfl⟩)
  have h1 : kernel.write.State.write_next_loop queue (alloc.vec.Vec.new kernel.Write) none =
    ok (v, o) := h1
  rcases h2 with ⟨h2, h3, h4⟩ | ⟨w, h2, h3⟩ <;> dsimp only at h2 h3 <;> subst h2
  · exact ⟨v, by simp [h1, ← h4], by simp [h3, ← h4]⟩
  · exact ⟨v, by simp [h1, h3], by simp [h3]⟩

theorem write_next (f : Fit past (View.state past g out) none 4) :
    ∃ b g' o', kernel.write.State.write_next g out = ok (b, g', o') ∧
      (View.state past g out).writeNext = (b, View.state past g' o') := by
  have hl := f.small.lists
  unfold kernel.write.State.write_next State.writeNext
  cases hw : g.writing with
  | some w => exact ⟨true, g, out, by simp [hw], by simp [hw]⟩
  | none =>
    obtain ⟨v, h1, h2⟩ := first_write g.queue
    cases hq : g.queue.val with
    | nil =>
      rw [hq] at h1 h2
      exact ⟨true, { g with queue := v }, out,
        by simp only [hw, core.option.Option.is_some, kernel.drain, core.mem.replace, bind_ok,
             bind_into]; simp [h1], by simp [hw, hq, View.state, h2]⟩
    | cons w rest =>
      rw [hq] at h1 h2
      simp only [List.head?_cons, List.tail_cons] at h1 h2
      obtain ⟨base, j⟩ := f.good.journaled
      obtain ⟨r, h3, h4⟩ := after_all g.history w.items.deref j.history
      have hr : ({ View.state past g out with queue := rest.map View.write } : State) =
          View.state past { g with queue := v } out := by simp [View.state, h2]
      have hv : (View.write w).items = View.items w.items := rfl
      rw [deref_val] at h4
      change History.View.result r =
        afterAll (History.View.history g.history) (View.items w.items) at h4
      cases r with
      | Ok after =>
        obtain ⟨o', h5, -, h6⟩ := push_effect (past := past) (out := out) (.Write w.items)
          (by omega)
        refine ⟨true, { g with writing := some ⟨after, w.then⟩, queue := v }, o', ?_, ?_⟩
        · simp only [hw, core.option.Option.is_some, kernel.drain, core.mem.replace, bind_ok,
            bind_into]
          simp [h1, h3, h5]
        · simp only [state_writing, hw, state_queue, hq, List.map_cons, state_history, hv, ← h4,
            History.View.result]
          rw [h6]
          simp [View.state, h2, View.writing, View.write, View.effect]
      | Err rule =>
        simp only [History.View.result] at h4
        have l : Lost .deliver (View.state past g out) (View.next w.then)
            (View.state past { g with queue := v } out) := by
          rw [← hr]
          exact .illegal (items := View.items w.items) rfl (by simp [hw]) (by simp [hq]; rfl)
            h4.symm
        have m : Small { g with queue := v } out 2 := by
          have hs := f.small
          rw [hq] at hl
          exact ⟨by dsimp only; rw [h2]; simp at hl; omega, by have := hs.opened; dsimp only; omega,
            by have := hs.starting; dsimp only; omega⟩
        obtain ⟨g', o', h5, h6⟩ := lose (past := past) w.then l hw (by simp) m
          (fun u a _ => (f.free a.one).le (by omega))
        refine ⟨false, g', o', ?_, ?_⟩
        · simp only [hw, core.option.Option.is_some, kernel.drain, core.mem.replace, bind_ok,
            bind_into]
          have hg : ({ g with writing := none, queue := v } : kernel.State) =
              { g with queue := v } := by rw [← hw]
          simp [h1, h3, hg, h5]
        · simp only [state_writing, hw, state_queue, hq, List.map_cons, state_history, hv, ← h4]
          rw [h6, ← hr]
          simp [hw, View.write]

/-- One turn of the loop over the operations that wait. -/
theorem begin_next {x : kernel.Pending} {ps : List Pending}
    {it it' : alloc.vec.into_iter.IntoIter kernel.Pending}
    (hn : alloc.vec.into_iter.IteratorIntoIter.next it = ok (some x, it'))
    (f : Fit past { View.state past g out with
      pending := (View.state past g out).pending ++ View.pending x :: ps } none 4) :
    ∃ g' o', kernel.write.State.begin_pending_loop.body it g out = ok (cont (it', g', o')) ∧
      View.state past g' o' = (View.state past g out).beginNext (View.pending x) := by
  have small := Fits.small ⟨_, by simp, f⟩
  have hl := small.lists
  have hp : g.phase = .Running := by
    have := f.good.sound.waiting (by simp)
    simp only [state_phase] at this
    cases h : g.phase <;> simp [h] at this ⊢
  obtain ⟨op, request, gone⟩ := x
  obtain ⟨v, h1, h2⟩ := push g.pending ⟨op, request, gone⟩ (by omega)
  have keep : View.state past { g with pending := v } out =
      { View.state past g out with
        pending := (View.state past g out).pending ++ [View.pending ⟨op, request, gone⟩] } := by
    simp [View.state, h2]
  unfold kernel.write.State.begin_pending_loop.body State.beginNext
  by_cases ho : g.op = .None
  swap
  · have ho' : ¬ View.op g.op = .none := by cases h : g.op <;> simp [h] at ho ⊢
    refine ⟨{ g with pending := v }, out, ?_, by simp [ho', keep]⟩
    cases h : g.op <;> simp [h] at ho <;> simp [hn, h, h1, with_op h]
  have hg := with_op ho
  by_cases hf : g.samples.val = [] ∨ View.request request = .sample
  swap
  · simp only [not_or] at hf
    have hf' : ¬ ((View.state past g out).samples = [] ∨
        (View.pending ⟨op, request, gone⟩).request = .sample) := by
      simpa [View.pending] using hf
    refine ⟨{ g with pending := v }, out, ?_, by simp only [hf', and_false, false_and, ite_false,
      keep]⟩
    cases request <;> simp at hf <;> simp [hn, ho, hf, h1, hg]
  have free : (View.state past g out).Free (View.request request) :=
      ⟨by simp [ho], by simpa using hf⟩
  have hf1 : (View.state past g out).op = .none ∧ ((View.state past g out).samples = [] ∨
    (View.pending ⟨op, request, gone⟩).request = .sample) := free
  by_cases hq : g.pending.val = []
  swap
  · refine ⟨{ g with pending := v }, out, ?_, ?_⟩
    · cases request <;> by_cases hs : g.samples.val = [] <;> simp [hs] at hf <;>
        simp [hn, ho, hs, h1, hg, hq]
    · simp only [hf1, true_and, state_pending, List.map_eq_nil_iff, hq, ite_false, keep]
  have hq' : (View.state past g out).pending = [] := by simp [hq]
  simp only [hf1, hq', and_self, ite_true]
  cases gone with
  | false =>
    have f1 := f.free (Act.one (Act.next (i := .deliver) (p := View.pending ⟨op, request, false⟩)
      (rest := ps) (by simp [hq]) rfl free))
    obtain ⟨g', o', h3, h4⟩ := begin (past := past) (g := g) (out := out) op request
      (messages := (View.pending ⟨op, request, false⟩).held.messages) ⟨ps, by simp [hq], f1⟩ hp free
    refine ⟨g', o', ?_, by simpa [View.pending] using h4⟩
    cases request <;> by_cases hs : g.samples.val = [] <;> simp [hs] at hf <;>
      simp [hn, ho, hs, hg, hq, h3]
  | true =>
    cases hd : g.failed with
    | true =>
      refine ⟨g, out, ?_, by simp [View.pending, hd]⟩
      have hg : { g with op := .None, failed := true } = g := by rw [← ho, ← hd]
      cases request <;> by_cases hs : g.samples.val = [] <;> simp [hs] at hf <;>
        simp [hn, ho, hs, hg, hq, hd]
    | false =>
      have f1 := f.free (Act.one (Act.nextDropped (i := .deliver)
        (p := View.pending ⟨op, request, true⟩) (rest := ps) (by simp [hq]) rfl free hd))
      obtain ⟨g', o', h3, h4⟩ := dispatch (past := past)
        (g := { g with op := .Dispatch op 0#usize, dropped := true, landed := none }) (out := out)
        ⟨ps, by simp [hq], f1⟩
      refine ⟨g', o', ?_, by
        rw [h4, ite_eq_right (by simp [View.pending]), ite_eq_left (by simp [hd])]; rfl⟩
      simp only [hd] at h3
      cases request <;> by_cases hs : g.samples.val = [] <;> simp [hs] at hf <;>
        simp [hn, ho, hs, hg, hq, hd, (abandon (past := past) (out := out) op).1, h3]

theorem begin_pending (f : Fit past (View.state past g out) none 4) :
    Gives past (kernel.write.State.begin_pending g out)
      (View.state past g out).beginPending := by
  obtain ⟨⟨g', o'⟩, h1, h2, h3⟩ := over_vec
    (fun it (st : kernel.State × alloc.vec.Vec io.Effect) => (it, st.1, st.2)) id
    (body := fun (it, g, out) => kernel.write.State.begin_pending_loop.body it g out)
    (P := fun st l =>
      Fit past { View.state past st.1 st.2 with
        pending := (View.state past st.1 st.2).pending ++ l.map View.pending } none 4 ∧
      (l.map View.pending).foldl beginNext (View.state past st.1 st.2) =
        (View.state past g out).beginPending)
    (by intro it st hn _; simp [kernel.write.State.begin_pending_loop.body, hn])
    (by
      rintro it it' ⟨g, out⟩ x xs hn ⟨f, h1⟩
      obtain ⟨g', o', h2, h3⟩ := begin_next hn f
      have a := walk_beginNext (i := .deliver) (View.pending x) (xs.map View.pending) _ f.good rfl
      have b := f.free a
      refine ⟨(g', o'), h2, ?_, ?_⟩
      · dsimp only; rw [h3]; exact b
      · dsimp only; rw [h3, ← h1]; rfl)
    (v := g.pending) (st := ({ g with pending := alloc.vec.Vec.new kernel.Pending }, out))
    ⟨by simpa [View.state] using f, rfl⟩
  have h1 : kernel.write.State.begin_pending_loop g.pending
    { g with pending := alloc.vec.Vec.new kernel.Pending } out = ok (g', o') := h1
  exact ⟨g', o', by simp [kernel.write.State.begin_pending, kernel.drain, core.mem.replace, h1],
    by simpa using h3⟩

theorem advance (f : Fit past (View.state past g out) none 5)
    (hr : ∀ r, g.resume = some r → r.seed.val.length + 2 ≤ Usize.max) :
    Gives past (kernel.write.State.advance g out) (View.state past g out).advance := by
  obtain ⟨g1, h1, h2⟩ := finish_resume (past := past) (f.small.le (by omega)) hr
  have f1 := f.free (walk_finishResume (i := .deliver))
  rw [← h2] at f1
  obtain ⟨g2, o2, h3, h4⟩ := dispatch (past := past) (f1.le (by omega : 4 ≤ 5)).fits
  have f2 := f1.free (walk_dispatch (i := .deliver) f1.good.sound f1.good.distinct)
  rw [← h4] at f2
  obtain ⟨g3, o3, h5, h6⟩ := begin_pending (f2.le (by omega : 4 ≤ 5))
  have f3 := f2.free (walk_begins (i := .deliver) (View.state past g2 o2).pending [] f2.good
    (by simp))
  rw [show (View.state past g2 o2).pending.foldl beginNext
    { View.state past g2 o2 with pending := [] } = _ from h6.symm] at f3
  have h7 : (View.state past g3 o3) =
      ((View.state past g out).finishResume.dispatch).beginPending := by rw [h6, h4, h2]
  obtain ⟨g4, o4, h8, h9, f4⟩ : ∃ g4 o4, (
        if (View.state past g3 o3).isEngaged then ok (g3, o3) else do
          let b1 ← kernel.inbox.State.waits_for_input g3
          if b1 then kernel.inbox.State.rest g3 o3 else ok (g3, o3)) = ok (g4, o4) ∧
      View.state past g4 o4 = (if ¬ (View.state past g3 o3).isEngaged ∧
        (View.state past g3 o3).waitsForInput then (View.state past g3 o3).rest
        else View.state past g3 o3) ∧ Small g4 o4 1 := by
    simp only [waits_for_input (past := past) g3 o3, bind_ok]
    cases he : (View.state past g3 o3).isEngaged with
    | true => exact ⟨g3, o3, by simp, by simp, f3.small.le (by omega)⟩
    | false =>
      cases hw : (View.state past g3 o3).waitsForInput with
      | false => exact ⟨g3, o3, by simp, by simp, f3.small.le (by omega)⟩
      | true =>
        obtain ⟨g4, o4, h8, h9⟩ := rest (past := past) (f3.small.le (by omega))
        refine ⟨g4, o4, by simp [h8], by simp [h9], ?_⟩
        have hp : (View.state past g3 o3).phase = .running := by
          have := f3.good.sound.phase
          have hw : (View.state past g3 o3).waits ≠ [] := by
            intro h; rw [waitsForInput, h] at hw; simp at hw
          cases hp : (View.state past g3 o3).phase <;> rw [hp] at this <;>
            simp only [InPhase, idle_iff] at this <;> simp_all
        have := f3.free (Act.one (Act.rest (i := .deliver) hp he))
        rw [← h9] at this
        exact this.small.le (by omega)
  obtain ⟨g5, h10, h11⟩ := finish (past := past) f4
  unfold kernel.write.State.advance State.advance
  simp only [← h7, ← h9]
  refine Gives.of_bind h1 (Gives.of_bind h3 (Gives.of_bind h5
    (Gives.of_bind (is_engaged g3 o3) (Gives.of_bind h8 ?_))))
  by_cases hp : View.phase g4.phase = .finishing
  swap
  · exact ⟨g4, o4, by simp [hp], by simp [hp]⟩
  cases hc : g4.children_closed with
  | false => exact ⟨g4, o4, by simp [hp, hc], by simp [hc]⟩
  | true =>
    have hg : ∀ o, g4.op = o → { g4 with op := o, children_closed := true } = g4 := by
      rintro o rfl; rw [← hc]
    by_cases ho : g4.op = .None
    · exact ⟨g5, o4, by simp [hp, hc, ho, hg _ ho, h10], by simp [hp, hc, ho, h11]⟩
    · have ho' : ¬ View.op g4.op = .none := by cases h : g4.op <;> simp [h] at ho ⊢
      refine ⟨g4, o4, ?_, by simp [ho']⟩
      cases h : g4.op <;> simp [h] at ho <;> simp [hp, hc, h, hg _ h]

theorem _root_.Machine.State.Seeded.view (h : Seeded Usize.max (View.state past g out)) (r :
    kernel.Resume)
    (hr : g.resume = some r) : r.seed.val.length + 2 ≤ Usize.max := by
  simpa [View.resume, View.messages] using h (View.resume r) (by simp [hr])

theorem settle (f : Fit past (View.state past g out) none 11)
    (hr : Seeded Usize.max (View.state past g out)) :
    Gives past (kernel.write.State.settle g out) (View.state past g out).settle := by
  obtain ⟨g1, o1, h1, h2⟩ := advance (f.le (by omega : 5 ≤ 11)) hr.view
  have a1 := walk_advance (i := .deliver) f.good
  have f1 := Fit.acts (k := 9) f a1
  rw [← h2] at f1
  obtain ⟨b, g2, o2, h3, h4⟩ := write_next (f1.le (by omega))
  have a2 := walk_writeNext (s := View.state past g1 o1)
  have f2 := Fit.acts (k := 6) f1 a2
  rw [h4] at a2 f2
  unfold kernel.write.State.settle State.settle
  simp only [← h2, h4]
  refine Gives.of_bind h1 (Gives.of_bind h3 ?_)
  cases b with
  | true => exact ⟨g2, o2, rfl, rfl⟩
  | false =>
    have hr2 : Seeded Usize.max (View.state past g2 o2) := (hr.acts (h2 ▸ a1) (by simp)).acts a2
        (by simp)
    obtain ⟨g3, o3, h5, h6⟩ := advance (f2.le (by omega : 5 ≤ 6)) hr2.view
    have a3 := walk_advance (i := .deliver) f2.good
    have f3 := Fit.acts (k := 4) f2 a3
    rw [← h6] at f3
    obtain ⟨b, g4, o4, h7, h8⟩ := write_next f3
    refine Gives.of_bind h5 (Gives.of_bind h7 ⟨g4, o4, rfl, ?_⟩)
    simp [← h6, h8]

end Machine.Refine
