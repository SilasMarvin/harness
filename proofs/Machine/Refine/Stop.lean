import Machine.Refine.Base
import Machine.Walk.Step

/-!
# `stop.rs`, and what of `inbox.rs` and `write.rs` it calls
-/

open Aeneas Aeneas.Std Result ControlFlow
open harness_kernel

namespace Machine.Refine

open History (Msg St)
open History.Loops

attribute [-simp] UScalar.neq_to_neq_val

variable {past : List Event} {g : kernel.State} {out : alloc.vec.Vec io.Effect}
  {h : Option Held} {n : Nat}

/-- Telling one operation, with the state as it is. -/
theorem told (op : U64) (r : core.result.Result io.Outcome io.Error) (f : Small g out 1) :
    Gives past (do let out1 ← kernel.tell out op r; ok (g, out1))
      ((View.state past g out).tell op.val (View.reply r)) := by
  have := f.lists
  obtain ⟨w, h1, -, h2⟩ := tell (past := past) (out := out) op r (by omega)
  exact ⟨g, w, by simp [h1], h2 g⟩

/-! ### Stopping what runs -/

/-- A sample once what runs is told to stop because of the interrupt `by_`. -/
def cutBy (by_ : Option Nat) (x : Sample) : Sample :=
  if !x.cut && !x.ended then { x with cut := true, by_ := by_ } else x

theorem abort_samples_loop (s : Slice kernel.Sample) (cause : rules.Cause) (by_ : Option U64)
    (hl : out.val.length + s.val.length ≤ Usize.max) :
    ∃ w v, kernel.stop.State.abort_loop ⟨s, 0⟩ cause out by_ (alloc.vec.Vec.new kernel.Sample) =
        ok (w, v) ∧
      View.effects w = View.effects out ++ ((s.val.map View.sample).filter
        fun x => !x.cut && !x.ended).map (fun x => .abort x.op (History.View.cause cause)) ∧
      v.val.map View.sample = (s.val.map View.sample).map (cutBy (by_.map (·.val))) := by
  unfold kernel.stop.State.abort_loop
  obtain ⟨⟨w, v⟩, h1, h2, h3, h4, h5⟩ := over_slice
    (fun it (st : alloc.vec.Vec io.Effect × alloc.vec.Vec kernel.Sample) => (it, st.1, st.2)) id
    (body := fun (it, w, v) => kernel.stop.State.abort_loop.body cause by_ it w v)
    (P := fun st l => st.1.val.length + l.length ≤ out.val.length + s.val.length ∧
      st.2.val.length + l.length ≤ s.val.length ∧
      View.effects st.1 ++ ((l.map View.sample).filter fun x => !x.cut && !x.ended).map
          (fun x => .abort x.op (History.View.cause cause)) =
        View.effects out ++ ((s.val.map View.sample).filter fun x => !x.cut && !x.ended).map
          (fun x => .abort x.op (History.View.cause cause)) ∧
      st.2.val.map View.sample ++ (l.map View.sample).map (cutBy (by_.map (·.val))) =
        (s.val.map View.sample).map (cutBy (by_.map (·.val))))
    (by intro it st hn _; simp [kernel.stop.State.abort_loop.body, hn])
    (by
      rintro it it' ⟨w, v⟩ x xs hn ⟨h1, h2, h3, h4⟩
      simp only [List.length_cons] at h1 h2
      obtain ⟨v', h5, h6⟩ := push v (if !x.cut && !x.ended then
        { x with cut := true, «by» := by_ } else x) (by omega)
      obtain ⟨w', h7, h8⟩ := push w (.Abort x.op cause) (by omega)
      cases hc : x.cut <;> cases he : x.ended <;>
        simp only [hc, he, Bool.not_false, Bool.not_true, Bool.and_true, Bool.and_false,
          Bool.false_eq_true, ite_true, ite_false] at h5 h6 <;>
      refine ⟨(if !x.cut && !x.ended then w' else w, v'), ?_, ?_, ?_, ?_, ?_⟩ <;>
      first
        | rw [← h3]; simp [View.effects, View.sample, hc, he, h8, h6]; done
        | rw [← h4]; simp [View.sample, cutBy, hc, he, h6]; done
        | simp [kernel.stop.State.abort_loop.body, hn, hc, he, h7, h5]; done
        | simp [h8, h6, hc, he]; omega)
    (s := s) (st := (out, alloc.vec.Vec.new kernel.Sample)) ⟨by simp, by simp, by simp, by simp⟩
  exact ⟨w, v, h1, by simpa using h4, by simpa using h5⟩

theorem abort_calls_loop (s : Slice kernel.Call) (op : U64) (cause : rules.Cause)
    (hl : out.val.length + s.val.length ≤ Usize.max) :
    ∃ w v, kernel.stop.State.abort_calls_loop ⟨s, 0⟩ cause out op (alloc.vec.Vec.new kernel.Call) =
        ok (w, v) ∧
      View.effects w = View.effects out ++ ((s.val.map View.call).filter
        fun c => !c.cut && !c.ended).map (fun c => .abortCall op.val c.id
            (History.View.cause cause)) ∧
      v.val.map View.call =
        (s.val.map View.call).map fun c => { c with cut := c.cut || !c.ended } := by
  unfold kernel.stop.State.abort_calls_loop
  obtain ⟨⟨w, v⟩, h1, h2, h3, h4, h5⟩ := over_slice
    (fun it (st : alloc.vec.Vec io.Effect × alloc.vec.Vec kernel.Call) => (it, st.1, st.2)) id
    (body := fun (it, w, v) => kernel.stop.State.abort_calls_loop.body cause op it w v)
    (P := fun st l => st.1.val.length + l.length ≤ out.val.length + s.val.length ∧
      st.2.val.length + l.length ≤ s.val.length ∧
      View.effects st.1 ++ ((l.map View.call).filter fun x => !x.cut && !x.ended).map
          (fun x => .abortCall op.val x.id (History.View.cause cause)) =
        View.effects out ++ ((s.val.map View.call).filter fun x => !x.cut && !x.ended).map
          (fun x => .abortCall op.val x.id (History.View.cause cause)) ∧
      st.2.val.map View.call ++ (l.map View.call).map
          (fun c => { c with cut := c.cut || !c.ended }) =
        (s.val.map View.call).map fun c => { c with cut := c.cut || !c.ended })
    (by intro it st hn _; simp [kernel.stop.State.abort_calls_loop.body, hn])
    (by
      rintro it it' ⟨w, v⟩ x xs hn ⟨h1, h2, h3, h4⟩
      simp only [List.length_cons] at h1 h2
      obtain ⟨v', h5, h6⟩ := push v { x with cut := x.cut || !x.ended } (by omega)
      obtain ⟨w', h7, h8⟩ := push w (.AbortCall op x.id cause) (by omega)
      cases hc : x.cut <;> cases he : x.ended <;> simp only [hc, he] at h5 h6 <;>
      refine ⟨(if !x.cut && !x.ended then w' else w, v'), ?_, ?_, ?_, ?_, ?_⟩ <;>
      first
        | rw [← h3]; simp [View.effects, View.call, hc, he, h8, h6]; done
        | rw [← h4]; simp [View.call, hc, he, h6]; done
        | try simp only [Bool.not_false, Bool.not_true, Bool.or_true, Bool.or_false] at h5
          simp [kernel.stop.State.abort_calls_loop.body, hn, hc, he, h7, h5]; done
        | simp [h8, h6, hc, he]; omega)
    (s := s) (st := (out, alloc.vec.Vec.new kernel.Call)) ⟨by simp, by simp, by simp, by simp⟩
  exact ⟨w, v, h1, by simpa using h4, by simpa using h5⟩

theorem abort_calls (cause : rules.Cause)
    (hl : out.val.length + g.calls.val.length ≤ Usize.max) :
    Gives past (kernel.stop.State.abort_calls g cause out)
      ((View.state past g out).abortCalls (History.View.cause cause)) := by
  unfold kernel.stop.State.abort_calls State.abortCalls
  cases ho : g.op with
  | Dispatch op max =>
    obtain ⟨w, v, h1, h2, h3⟩ := abort_calls_loop (out := out) g.calls.deref op cause
      (by rwa [deref_val])
    rw [deref_val] at h2 h3
    exact ⟨{ g with calls := v }, w, by simp [h1, ho], by
      simp [View.state, State.sayAll, h2, h3, ho]⟩
  | _ => exact ⟨g, out, by simp, by simp [ho]⟩

theorem abort (cause : rules.Cause) (f : Small g out 1) :
    Gives past (kernel.stop.State.abort g cause out)
      ((View.state past g out).abort (History.View.cause cause)) := by
  have hl := f.lists
  obtain ⟨w1, h1, h2⟩ := push out (.Abort (match g.op with
    | .Context op _ | .Call op _ => op
    | _ => 0#u64) cause) (by omega)
  obtain ⟨o, w, h3, h4, h5, h6⟩ : ∃ o w, (match g.op with
      | .None => ok (kernel.Op.None, out)
      | .Context op b => do
        let (b1, v) ← if b then ok (b, out) else do
          let out2 ← alloc.vec.Vec.push out (.Abort op cause)
          ok (true, out2)
        ok (.Context op b1, v)
      | .Call op b => do
        let (b1, v) ← if b then ok (b, out) else do
          let out2 ← alloc.vec.Vec.push out (.Abort op cause)
          ok (true, out2)
        ok (.Call op b1, v)
      | .Dispatch _ _ => ok (g.op, out)
      | .Writing _ => ok (g.op, out)
      | .Reporting _ => ok (g.op, out)) = ok (o, w) ∧
      View.state past { g with op := o } w =
        (View.state past g out).abortOp (History.View.cause cause) ∧
      w.val.length ≤ out.val.length + 1 ∧ True := by
    cases ho : g.op with
    | Context op b | Call op b =>
      simp only [ho] at h1 h2
      cases b with
      | true =>
        exact ⟨_, out, by simp; rfl, by simp [State.abortOp, View.state, ho], by omega, trivial⟩
      | false => exact ⟨_, w1, by simp [h1]; rfl, by
          simp [State.abortOp, View.state, ho, View.effects, h2], by simp [h2], trivial⟩
    | _ => exact ⟨_, out, by simp; rfl, by simp [State.abortOp, View.state, ho], by omega, trivial⟩
  obtain ⟨w2, samples, h7, h8, h9⟩ := abort_samples_loop (out := w) g.samples.deref cause
    (g.interrupt.map (·.op)) (by rw [deref_val]; omega)
  rw [deref_val] at h8 h9
  have hw : w2.val.length ≤ w.val.length + g.samples.val.length := by
    have := congrArg List.length h8
    have h10 := List.length_filter_le (fun x : Sample => !x.cut && !x.ended)
      (g.samples.val.map View.sample)
    simp only [View.effects, List.length_map, List.length_append] at this h10
    omega
  obtain ⟨g', o', h10, h11⟩ := abort_calls (past := past) (out := w2)
    (g := { g with op := o, samples := samples }) cause (by dsimp only; omega)
  refine ⟨g', o', ?_, ?_⟩
  · unfold kernel.stop.State.abort
    cases ho : g.op <;> simp only [ho] at h3 <;> cases hi : g.interrupt <;>
      simp only [hi, Option.map_none, Option.map_some] at h7 h10 <;> simp [h3, h7, h10]
  · rw [h11, State.abort, ← h4]
    congr 1
    have hc : (g.interrupt.map (·.op)).map (·.val) =
        (g.interrupt.map View.interrupt).map (·.op) := by
      cases g.interrupt <;> rfl
    simp only [State.abortSamples, State.sayAll, View.state, h8, h9, hc, List.map_append,
      List.append_assoc]
    rfl

/-! ### Interrupts -/

theorem interrupt_work (x : kernel.Interrupt) (f : Small g out 2) :
    Gives past (kernel.stop.State.interrupt_work g x out)
      ((View.state past g out).interruptWork (View.interrupt x)) := by
  unfold kernel.stop.State.interrupt_work State.interruptWork
  cases hi : g.interrupt with
  | some y =>
    simpa [hi, View.interrupt] using told (past := past) x.op (.Ok .Ignored) (f.le (by omega))
  | none =>
    have hl := f.lists
    simp only [hi, Option.map_none, Option.toList_none, List.length_nil] at hl
    simpa [hi, View.state] using abort (past := past) (g := { g with interrupt := some x })
        .Cancelled
      ⟨by simp; omega, by have := f.opened; dsimp only; omega,
        by have := f.starting; dsimp only; omega⟩

theorem forget_interrupt (f : Small g out 0) :
    ∃ g' w, kernel.stop.State.forget_interrupt g out = ok (g', w) ∧
      View.state past g' w = (View.state past g out).forgetInterrupt ∧
      g' = { g with interrupt := none } ∧
      w.val.length = out.val.length + (g.interrupt.map View.interrupt).toList.length := by
  unfold kernel.stop.State.forget_interrupt State.forgetInterrupt
  have hl := f.lists
  cases hi : g.interrupt with
  | none =>
    exact ⟨{ g with interrupt := none }, out, by simp [hi], by simp [View.state, hi], rfl, by simp⟩
  | some x =>
    simp only [hi, Option.map_some, Option.toList_some, List.length_singleton] at hl
    obtain ⟨w, h1, h2, h3⟩ := tell (past := past) (out := out) x.op (.Ok .Ignored) (by omega)
    exact ⟨{ g with interrupt := none }, w, by simp [h1], by
      rw [h3]; simp [View.state, State.tell, State.say, View.interrupt, hi], rfl, by simp [h2]⟩

theorem forget_interrupts (f : Small g out 0) :
    ∃ g' w, kernel.stop.State.forget_interrupts g out = ok (g', w) ∧
      View.state past g' w = (View.state past g out).forgetInterrupts ∧
      w.val.length = out.val.length + (g.interrupt.map View.interrupt).toList.length +
        g.marks.val.length := by
  have hl := f.lists
  obtain ⟨g1, w, h1, h2, h3, h4⟩ := forget_interrupt (past := past)
    (g := { g with untold := alloc.vec.Vec.new U64 }) (out := out)
    ⟨by simp; omega, f.opened, f.starting⟩
  dsimp only at h4
  have hm : g1.marks = g.marks := by rw [h3]
  obtain ⟨w', h5, h6⟩ := push_slice (fun m : kernel.Mark => io.Effect.Reply m.interrupt.op
      (.Ok .Ignored))
    (body := fun (it, w) => kernel.stop.State.forget_interrupts_loop.body it w)
    (by intro it w hn; simp [kernel.stop.State.forget_interrupts_loop.body, hn])
    (by
      intro it it' w w' x hn hp
      simp [kernel.stop.State.forget_interrupts_loop.body, hn, kernel.tell, hp])
    g1.marks.deref w (by rw [deref_val, hm]; omega)
  have h5 : kernel.stop.State.forget_interrupts_loop ⟨g1.marks.deref, 0⟩ w = ok w' := h5
  refine ⟨{ g1 with marks := alloc.vec.Vec.new kernel.Mark }, w', ?_, ?_, ?_⟩
  · simp [kernel.stop.State.forget_interrupts, h1, h5]
  · have : (View.state past g out).marks = (View.state past g1 w).marks := by rw [h2]; rfl
    have hu : ({ (View.state past g out).forgetInterrupt with untold := [] } : State) =
        View.state past g1 w := by
      rw [h2]; rfl
    unfold State.forgetInterrupts
    rw [this]
    change _ = ({ ({ (View.state past g out).forgetInterrupt with untold := [] } : State) with
      marks := [] } : State).sayAll _
    rw [hu]
    simp [View.state, State.sayAll, View.effects, h6, View.mark, View.interrupt, Function.comp_def]
  · simp [h6, h4, hm]

theorem waits_for_input (g : kernel.State) (out) :
    kernel.inbox.State.waits_for_input g = ok (View.state past g out).waitsForInput := by
  have := any_slice (fun x : kernel.Wait => decide (View.receive x.how = .ready))
    (body := fun it => kernel.inbox.State.waits_for_input_loop.body it)
    (by intro it hn; simp [kernel.inbox.State.waits_for_input_loop.body, hn])
    (by intro it it' x hn; cases h : x.how <;>
          simp [kernel.inbox.State.waits_for_input_loop.body, hn, h]) g.waits.deref
  unfold State.waitsForInput
  have e : (fun x : Wait => decide (x.how = .ready)) ∘ View.wait =
      fun x : kernel.Wait => decide (View.receive x.how = .ready) := by
    funext x; exact decide_eq_decide.mpr Iff.rfl
  rw [state_waits, List.any_map, e]
  simpa [kernel.inbox.State.waits_for_input, kernel.inbox.State.waits_for_input_loop] using this

theorem end_waits (e : io.Error) (hl : out.val.length + g.waits.val.length ≤ Usize.max) :
    Gives past (kernel.inbox.State.end_waits g e out)
      ((View.state past g out).endWaits (View.error e)) := by
  obtain ⟨w', h5, h6⟩ := push_slice (fun x : kernel.Wait => io.Effect.Reply x.op (.Err e))
    (body := fun (it, w) => kernel.inbox.State.end_waits_loop.body e it w)
    (by intro it w hn; simp [kernel.inbox.State.end_waits_loop.body, hn])
    (by intro it it' w w' x hn hp; simp [kernel.inbox.State.end_waits_loop.body, hn, kernel.tell,
        hp])
    g.waits.deref out (by rwa [deref_val])
  have h5 : kernel.inbox.State.end_waits_loop ⟨g.waits.deref, 0⟩ e out = ok w' := h5
  have h7 := waits_for_input (past := past) g out
  unfold State.endWaits
  cases hw : (View.state past g out).waitsForInput <;> rw [hw] at h7
  · refine ⟨{ g with waits := alloc.vec.Vec.new kernel.Wait }, w',
      by simp [kernel.inbox.State.end_waits, h5, h7], ?_⟩
    simp [View.state, State.sayAll, View.effects, h6, View.wait, Function.comp_def]
  · refine ⟨{ g with
        waits := alloc.vec.Vec.new kernel.Wait
        resting := false
        roused := alloc.vec.Vec.new U64 }, w',
      by simp [kernel.inbox.State.end_waits, h5, h7, kernel.inbox.State.wake], ?_⟩
    simp [View.state, State.sayAll, State.wake, View.effects, h6, View.wait, Function.comp_def]

theorem close_inbox (f : Small g out 0) :
    Gives past (kernel.inbox.State.close_inbox g out) (View.state past g out).closeInbox := by
  have := f.lists
  unfold kernel.inbox.State.close_inbox State.closeInbox
  cases h : g.inbox_closed with
  | true => exact ⟨g, out, by simp, by simp [h]⟩
  | false =>
    obtain ⟨g', w, h1, h2⟩ := end_waits (past := past) (g := { g with inbox_closed := true })
      (out := out) .Closed (by dsimp only; omega)
    exact ⟨g', w, by simpa using h1, by simp only [state_inboxClosed, h]; exact h2⟩

theorem over (journaled : Bool) (f : Small g out 1) :
    Gives past (kernel.write.State.over g journaled out)
      ((View.state past g out).over journaled) := by
  have hl := f.lists
  obtain ⟨g', w, h1, h2, h3⟩ := forget_interrupts (past := past) (f.le (by omega : 0 ≤ 1))
  obtain ⟨w', h4, h5, h6⟩ := push_effect (past := past) (out := w) (.Over journaled) (by omega)
  refine ⟨{ g' with phase := .Over, inbox_closed := true }, w', ?_, ?_⟩
  · simp [kernel.write.State.over, h1, h4]
  · rw [h6]; unfold State.over; rw [← h2]; simp [View.state]

theorem can_be_interrupted (g : kernel.State) (out) : kernel.stop.State.can_be_interrupted g =
    ok (View.state past g out).canBeInterrupted := by
  unfold kernel.stop.State.can_be_interrupted State.canBeInterrupted
  cases h1 : g.stop <;> cases h2 : g.failed <;> cases h3 : g.phase <;> simp [h1, h2, h3]

theorem check_note (note : Option rules.Message) : ∃ r, kernel.check_note note = ok r ∧
    checkNote (note.map History.View.message) = match r with
      | .Ok _ => .ok ()
      | .Err rule => .error (History.View.rule rule) := by
  unfold kernel.check_note checkNote
  cases note with
  | none => exact ⟨.Ok (), by simp, by simp⟩
  | some m =>
    obtain ⟨h, h1, h2⟩ := History.Refine.new
    obtain ⟨r, h3, h4⟩ := History.Refine.append h m false
    rw [h2] at h4
    by_cases hr : (History.View.message m).role = .user
    · have hr' : History.View.role m.role = .user := hr
      cases r with
      | Ok _ => exact ⟨.Ok (), by simp [hr', h1, h3, History.View.role.eq_2,
          core.result.Result.Insts.CoreOpsTry.branch], by simp [hr, ← h4, History.View.result]⟩
      | Err rule => exact ⟨.Err rule, by simp [hr', h1, h3, History.View.role.eq_2,
          core.result.Result.Insts.CoreOpsTry.branch,
          core.result.Result.Insts.CoreOpsTry_traitFromResidualResult.from_residual],
          by simp [hr, ← h4, History.View.result]⟩
    · have hr' : ¬ History.View.role m.role = .user := hr
      exact ⟨.Err .NotUser, by simp [hr', History.View.role.eq_2], by simp [hr, History.View.rule]⟩

theorem is_marked (g : kernel.State) (delivery : U64) : kernel.stop.State.is_marked g delivery =
    ok (g.marks.val.any (·.delivery = delivery)) := by
  have := any_slice (fun m : kernel.Mark => decide (m.delivery = delivery))
    (body := fun it => kernel.stop.State.is_marked_loop.body delivery it)
    (by intro it hn; simp [kernel.stop.State.is_marked_loop.body, hn])
    (by intro it it' x hn; by_cases h : x.delivery = delivery <;>
          simp [kernel.stop.State.is_marked_loop.body, hn, h]) g.marks.deref
  simpa [kernel.stop.State.is_marked, kernel.stop.State.is_marked_loop] using this

theorem interrupt_delivery (op delivery : U64) (note : Option rules.Message) (f : Small g out 2) :
    Gives past (kernel.stop.State.interrupt_delivery g op delivery note out)
      ((View.state past g out).interruptDelivery op.val delivery.val
        (note.map History.View.message)) := by
  have hl := f.lists
  have f1 := f.le (by omega : 1 ≤ 2)
  unfold kernel.stop.State.interrupt_delivery State.interruptDelivery
  obtain ⟨r, h1, h2⟩ := check_note note
  rw [h2]
  cases r with
  | Err rule =>
    have := told (past := past) op (.Err (.Invalid ⟨0#usize, rule⟩)) f1
    simpa [h1, kernel.invalid, invalid] using this
  | Ok _ =>
    have h0 : delivery = 0#u64 ↔ delivery.val = 0 := by scalar_tac
    have hm : (g.marks.val.map View.mark).any (·.delivery = delivery.val) =
        g.marks.val.any (·.delivery = delivery) := by
      rw [List.any_map]
      congr 1; funext m
      exact decide_eq_decide.mpr ⟨UScalar.eq_of_val_eq, fun h => h ▸ rfl⟩
    simp only [h1, bind_ok, can_be_interrupted (past := past) g out, is_marked, state_queued,
      state_served, state_marks, state_taken, hm]
    by_cases h3 : delivery.val = 0
    · simpa [h3, h0] using told (past := past) op (.Err .UnknownDelivery) f1
    by_cases h4 : delivery.val > g.queued.val
    · simpa [h3, h0, h4] using told (past := past) op (.Err .UnknownDelivery) f1
    cases h5 : (View.state past g out).canBeInterrupted with
    | false => simpa [h3, h0, h4] using told (past := past) op (.Ok .Ignored) f1
    | true =>
      by_cases h6 : delivery.val ≤ g.served.val
      · simpa [h3, h0, h4, h6] using told (past := past) op (.Ok .Ignored) f1
      cases h7 : g.marks.val.any (·.delivery = delivery) with
      | true => simpa [h3, h0, h4, h6, h7] using told (past := past) op (.Ok .Ignored) f1
      | false =>
        by_cases h8 : delivery.val ≤ g.taken.val
        · simpa [h3, h0, h4, h6, h7, h8, View.interrupt] using interrupt_work (past := past) ⟨op,
              note⟩ f
        · obtain ⟨w, h9, h10⟩ := push g.marks ⟨delivery, ⟨op, note⟩⟩ (by omega)
          exact ⟨{ g with marks := w }, out, by simp [h3, h0, h4, h6, h7, h8, h9], by
            simp [h3, h4, h6, h8, View.state, h10, View.mark, View.interrupt]⟩

theorem stopped (cause : rules.Cause) (f : Fit past (View.state past g out) none 4)
    (hf : (View.state past g out).Fresh (.stop (History.View.cause cause))) :
    Gives past (kernel.stop.State.stopped g cause out)
      ((View.state past g out).stopped (History.View.cause cause)) := by
  have hl := f.small.lists
  unfold kernel.stop.State.stopped State.stopped
  by_cases hc : g.stop.isSome ∨ View.phase g.phase = .closing ∨ View.phase g.phase = .over
  · refine ⟨g, out, ?_, by simp [hc]⟩
    cases h1 : g.stop <;> cases h2 : g.phase <;> first | (simp_all; done) | (cases g; simp_all)
  · simp only [not_or, Bool.not_eq_true, Option.isSome_eq_false_iff, Option.isNone_iff_eq_none]
      at hc
    obtain ⟨w, h1, -, h2⟩ := push_effect (past := past) (out := out) (.Stopped cause) (by omega)
    have h2 := h2 { g with stop := some cause }
    have a0 : Act (.stop (History.View.cause cause)) 1 0 (View.state past g out) none
        (View.state past { g with stop := some cause } w) none := by
      rw [h2]
      exact .stop rfl hf (by simp [hc.1]) (by simpa using hc.2.1) (by simpa using hc.2.2)
    have f0 := Fit.acts (k := 3) f a0.one
    obtain ⟨g1, o1, h3, h4⟩ := abort (past := past) cause (f0.small.le (by omega))
    have f1 := f0.free
      (State.walk_abort (i := .deliver) (cause := History.View.cause cause) (.inl rfl))
    rw [← h4] at f1
    have c1 : (View.state past g1 o1).canBeInterrupted = false := by
      rw [h4]
      have : ((View.state past { g with stop := some cause } w).abort
          (History.View.cause cause)).stop = some (History.View.cause cause) :=
        (State.abort_same _).2.2.2
      simp [State.canBeInterrupted, this]
    obtain ⟨g2, o2, h5, h6, -⟩ := forget_interrupts (past := past) (f1.small.le (by omega))
    have f2 := f1.free (Act.forgetInterrupts (i := .deliver) c1).one
    rw [← h6] at f2
    have l2 := f2.small.lists
    obtain ⟨g3, o3, h7, h8⟩ := end_waits (past := past) (g := g2) (out := o2) (.Stopped cause)
      (by omega)
    have f3 := f2.free (Act.endWaits (i := .deliver) (.stopped (History.View.cause cause))
      (by rw [h6]; exact c1) rfl rfl).one
    rw [View.error.eq_2] at h8
    rw [← h8] at f3
    have hm : (((({ View.state past g out with stop := some (History.View.cause cause) } :
        State).say (.stopped (History.View.cause cause))).abort (History.View.cause cause)
          ).forgetInterrupts).endWaits (.stopped (History.View.cause cause)) =
        View.state past g3 o3 := by
      rw [h8, h6, h4, h2]; rfl
    have hn : ¬ ((View.state past g out).stop.isSome = true ∨
        (View.state past g out).phase = .closing ∨ (View.state past g out).phase = .over) := by
      simp only [state_stop, state_phase, hc]; simp
    simp only [hn, ite_false, hm]
    have hg : (match g.phase with
        | .New => ok (kernel.Phase.New, false)
        | .Starting => ok (kernel.Phase.Starting, false)
        | .Running => ok (kernel.Phase.Running, false)
        | .Finishing => ok (kernel.Phase.Finishing, false)
        | .Closing => ok (kernel.Phase.Closing, true)
        | .Over => ok (kernel.Phase.Over, true)) = ok (g.phase, false) := by
      cases h : g.phase <;> simp_all
    have l3 := f3.small.lists
    cases hr : g3.resume with
    | none =>
      refine ⟨{ g3 with resume := none }, o3, ?_, by simp [View.state, hr]⟩
      cases h : g.phase <;> simp_all
    | some r =>
      obtain ⟨o4, h9, h10, h11⟩ := push_effect (past := past) (out := o3) .StopRecovery (by omega)
      obtain ⟨o5, h12, h13, h14⟩ := tell (past := past) (out := o4) r.op (.Err (.Stopped cause))
        (by simp [h10]; omega)
      obtain ⟨g4, o6, h15, h16⟩ := over (past := past) (g := { g3 with resume := none }) false
        (out := o5) (((f3.small).wider (m := 1) (by simp [h13, h10])).fields)
      refine ⟨g4, o6, ?_, ?_⟩
      · cases h : g.phase <;> simp_all
      · rw [h16, h14, h11, state_resume, hr]; rfl

end Machine.Refine
