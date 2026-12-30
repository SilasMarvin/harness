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
    have hp : g.phase = .Running := by
      have := f.good.sound.waiting (p := View.pending ⟨op, request, false⟩) (by simp) rfl
      simp only [state_phase] at this
      cases h : g.phase <;> simp [h] at this ⊢
    have f1 := f.free (Act.one (Act.next (i := .deliver) (p := View.pending ⟨op, request, false⟩)
      (rest := ps) rfl (by simp [hq]) rfl free))
    obtain ⟨g', o', h3, h4⟩ := begin (past := past) (g := g) (out := out) op request
      (messages := (View.pending ⟨op, request, false⟩).held.messages) ⟨ps, by simp [hq], f1⟩
      (f.good.sound.awake_waiting (p := View.pending ⟨op, request, false⟩) (by simp) rfl) hp free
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
      have a := walk_beginNext (i := .deliver) rfl (View.pending x) (xs.map View.pending) _
        f.good rfl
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
    (c : Calm (View.state past g out))
    (hr : ∀ r, g.resume = some r → r.seed.val.length + 2 ≤ Usize.max) :
    Gives past (kernel.write.State.advance g out) (View.state past g out).advance := by
  have k : Good (View.state past g out) := ⟨f.good, c⟩
  obtain ⟨g1, h1, h2⟩ := finish_resume (past := past) (f.small.le (by omega)) hr
  have f1 := f.free (walk_finishResume (i := .deliver))
  have k1 := k.acts (i := .childrenClosed) rfl walk_finishResume
  rw [← h2] at f1 k1
  obtain ⟨g2, o2, h3, h4⟩ := dispatch (past := past) (f1.le (by omega : 4 ≤ 5)).fits
  have f2 := f1.free (walk_dispatch (i := .deliver) rfl f1.good)
  have k2 := k1.acts (i := .childrenClosed) rfl (walk_dispatch rfl k1.toFair)
  rw [← h4] at f2 k2
  obtain ⟨g3, h5, h6⟩ := forget_untold (past := past) g2 o2
  have f3 := f2.free (Act.forgetUntold (i := .deliver)).one
  have k3 := k2.acts (i := .childrenClosed) rfl Act.forgetUntold.one
  rw [← h6] at f3 k3
  obtain ⟨g4, h7, h8⟩ := report_to_waits (f3.le (by omega : 4 ≤ 5)) k3.calm
  have f4 := f3.free (walk_reportToWaits (i := .deliver) rfl k3)
  rw [← h8] at f4
  obtain ⟨g5, o5, h9, h10⟩ := begin_pending (f4.le (by omega : 4 ≤ 5))
  have f5 := f4.free (walk_begins (i := .deliver) rfl (View.state past g4 o2).pending [] f4.good
    (by simp))
  rw [show (View.state past g4 o2).pending.foldl beginNext
    { View.state past g4 o2 with pending := [] } = _ from h10.symm] at f5
  have h11 : (View.state past g5 o5) =
      (View.state past g out).finishResume.dispatch.forgetUntold.reportToWaits.beginPending := by
    rw [h10, h8, h6, h4, h2]
  clear h2 h4 h6 h8 h10 k1 k2 k3 f1 f2 f3 f4
  obtain ⟨g6, o6, h12, h13, f6⟩ : ∃ g6 o6, (
        if (View.state past g5 o5).isEngaged then ok (g5, o5) else do
          let b1 ← kernel.inbox.State.waits_for_input g5
          if b1 then do
            let b2 ← kernel.inbox.State.keeps_interrupt g5
            if b2 then ok (g5, o5) else kernel.inbox.State.rest g5 o5
          else ok (g5, o5)) = ok (g6, o6) ∧
      View.state past g6 o6 = (if ¬ (View.state past g5 o5).isEngaged ∧
        (View.state past g5 o5).waitsForInput ∧ ¬ (View.state past g5 o5).keepsInterrupt then
          (View.state past g5 o5).rest else View.state past g5 o5) ∧ Small g6 o6 1 := by
    have small := f5.small.le (by omega : 1 ≤ 5)
    simp only [waits_for_input (past := past) g5 o5, keeps_interrupt (past := past) g5 o5, bind_ok]
    cases he : (View.state past g5 o5).isEngaged with
    | true => exact ⟨g5, o5, by simp, by simp, small⟩
    | false =>
      cases hw : (View.state past g5 o5).waitsForInput with
      | false => exact ⟨g5, o5, by simp, by simp, small⟩
      | true =>
        cases hk : (View.state past g5 o5).keepsInterrupt with
        | true => exact ⟨g5, o5, by simp, by simp, small⟩
        | false =>
          obtain ⟨g6, o6, h12, h13⟩ := rest (past := past) (f5.small.le (by omega))
          refine ⟨g6, o6, by simp [h12], by simp [h13], ?_⟩
          have hp := f5.good.sound.waited fun h => by rw [waitsForInput, h] at hw; simp at hw
          have := f5.free (Act.one (Act.rest (i := .deliver) hp he hk (by simp) (.inr ⟨rfl, hw⟩)))
          rw [← h13] at this
          exact this.small.le (by omega)
  unfold kernel.write.State.advance State.advance
  simp only [← h11, ← h13]
  refine Gives.of_bind h1 (Gives.of_bind h3 (Gives.of_bind h5 (Gives.of_bind h7 (Gives.of_bind h9
    (Gives.of_bind (is_engaged g5 o5) (Gives.of_bind h12 ?_))))))
  by_cases hp : View.phase g6.phase = .finishing
  swap
  · exact ⟨g6, o6, by simp [hp], by simp [hp]⟩
  obtain ⟨g7, h14, h15⟩ := finish (past := past) f6
  cases hc : g6.children_closed with
  | false => exact ⟨g6, o6, by simp [hp, hc], by simp [hc]⟩
  | true =>
    have hg : ∀ o, g6.op = o → { g6 with op := o, children_closed := true } = g6 := by
      rintro o rfl; rw [← hc]
    by_cases ho : g6.op = .None
    · exact ⟨g7, o6, by simp [hp, hc, ho, hg _ ho, h14], by simp [hp, hc, ho, h15]⟩
    · have ho' : ¬ View.op g6.op = .none := by cases h : g6.op <;> simp [h] at ho ⊢
      refine ⟨g6, o6, ?_, by simp [ho']⟩
      cases h : g6.op <;> simp [h] at ho <;> simp [hp, hc, h, hg _ h]

theorem _root_.Machine.State.Seeded.view (h : Seeded Usize.max (View.state past g out)) (r :
    kernel.Resume)
    (hr : g.resume = some r) : r.seed.val.length + 2 ≤ Usize.max := by
  simpa [View.resume, View.messages] using h (View.resume r) (by simp [hr])

theorem settle (f : Fit past (View.state past g out) none 11)
    (c : Calm (View.state past g out)) (hr : Seeded Usize.max (View.state past g out)) :
    Gives past (kernel.write.State.settle g out) (View.state past g out).settle := by
  obtain ⟨g1, o1, h1, h2⟩ := advance (f.le (by omega : 5 ≤ 11)) c hr.view
  have k : Good (View.state past g out) := ⟨f.good, c⟩
  have a1 := walk_advance (i := .deliver) rfl k
  have k1 := k.advance
  have f1 := Fit.acts (k := 9) f a1
  rw [← h2] at f1 k1
  have k2 := k1.writeNext
  obtain ⟨b, g2, o2, h3, h4⟩ := write_next (f1.le (by omega))
  have a2 := walk_writeNext (s := View.state past g1 o1)
  have f2 := Fit.acts (k := 6) f1 a2
  rw [h4] at a2 f2 k2
  unfold kernel.write.State.settle State.settle
  simp only [← h2, h4]
  refine Gives.of_bind h1 (Gives.of_bind h3 ?_)
  cases b with
  | true => exact ⟨g2, o2, rfl, rfl⟩
  | false =>
    have hr2 : Seeded Usize.max (View.state past g2 o2) := (hr.acts (h2 ▸ a1) (by simp)).acts a2
        (by simp)
    obtain ⟨g3, o3, h5, h6⟩ := advance (f2.le (by omega : 5 ≤ 6)) k2.calm hr2.view
    have a3 := walk_advance (i := .deliver) rfl k2
    have f3 := Fit.acts (k := 4) f2 a3
    rw [← h6] at f3
    obtain ⟨b, g4, o4, h7, h8⟩ := write_next f3
    refine Gives.of_bind h5 (Gives.of_bind h7 ⟨g4, o4, rfl, ?_⟩)
    simp [← h6, h8]

end Machine.Refine
