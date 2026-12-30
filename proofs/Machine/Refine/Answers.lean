import Machine.Refine.Lose
import Machine.Refine.Start

/-!
# The answer to a write, and the end of the policy
-/

open Aeneas Aeneas.Std Result ControlFlow
open harness_kernel

namespace Machine.Refine

open History.Loops State

variable {past : List Event} {g : kernel.State} {out : alloc.vec.Vec io.Effect} {n : Nat}

theorem durable
    (f : ∀ w, g.writing = some w → Small { g with history := w.after, writing := none } out 2) :
    Gives past (kernel.write.State.durable g out) (View.state past g out).durable := by
  unfold kernel.write.State.durable State.durable
  cases hw : g.writing with
  | none =>
    have hg : { g with writing := none } = g := by rw [← hw]
    exact ⟨g, out, by simp [hw, core.option.Option.take, hg], by simp [hw]⟩
  | some w =>
    have f := f w hw
    have f1 := f.le (by omega : 1 ≤ 2)
    have hl := f.lists
    dsimp only at hl
    obtain ⟨after, next⟩ := w
    dsimp only at f f1
    have hs : ({ View.state past g out with history := History.View.history after, writing :=
        none } :
      State) = View.state past { g with history := after, writing := none } out := rfl
    simp only [hw, core.option.Option.take, state_writing, Option.map_some, View.writing, hs]
    cases next with
    | Spawned op => exact run (past := past) op f1
    | Resumed op => exact run (past := past) op f1
    | Sampled op => exact end_sample (past := past) op (.Ok .Completed) f1
    | Recorded op => exact told (past := past) op (.Ok .Completed) f1
    | Finished => exact over (past := past) true f1
    | Call call op =>
      obtain ⟨w, h1, h2, h3⟩ := tell_some (past := past) op (.Ok .Completed) f1
      obtain ⟨g', h4, h5⟩ := wrote_for_call (past := past) call (f1.wider (m := 0) (by omega))
      refine ⟨g', w, ?_, by rw [h5, h3]; rfl⟩
      cases op <;> simp only [ok.injEq] at h1 <;> simp [h1, h4]
    | Reported interrupt =>
      obtain ⟨w, h1, h2, h3⟩ := tell (past := past) (out := out) interrupt (.Ok .Reported)
        (by omega)
      obtain ⟨v, h6, h7, h8⟩ : ∃ v, (if g.telling.val = [] then ok g.untold
          else ids.without g.untold.deref interrupt) = ok v ∧
          v.val.length ≤ g.untold.val.length ∧ History.View.ids v.val =
            if g.telling.val = [] then History.View.ids g.untold.val
            else History.St.without (History.View.ids g.untold.val) interrupt.val := by
        by_cases ht : g.telling.val = []
        · exact ⟨g.untold, by simp [ht], Nat.le_refl _, by simp [ht]⟩
        · obtain ⟨v, h6, h7⟩ := History.Refine.without g.untold.deref interrupt
          refine ⟨v, by simp [ht, h6], ?_, ?_⟩
          · rw [h7]; exact Nat.le_trans (List.length_filter_le _ _) (by simp)
          · simp [ht, h7, ← History.Refine.ids_without]
      have l2 := congrArg List.length h2
      simp only [List.length_append, List.length_singleton] at l2
      obtain ⟨g', w', h4, h5⟩ := end_report (past := past) (out := w)
        (g := { g with history := after, writing := none, untold := v }) .Interrupted
        ⟨by dsimp only; omega, by have := f.opened; dsimp only at this ⊢; omega,
          by have := f.starting; dsimp only at this ⊢; omega⟩
      refine ⟨g', w', by simp [h1, h6, h4], ?_⟩
      rw [h5, h3]
      simp only [View.next, State.tell, State.say, state_telling]
      have ht : History.View.ids g.telling.val = [] ↔ g.telling.val = [] := by
        simp [History.View.ids]
      simp [View.state, ht, h8, View.reply, View.error]
    | Done op r landed =>
      obtain ⟨g2, o2, h1, h2⟩ := end_op (past := past) op r f1
      have ho : (History.View.history after).opened = [] ↔ after.open.val = [] := by
        simp [History.View.history]
      cases landed with
      | false =>
        refine ⟨g2, o2, ?_, by simp [h2]⟩
        cases h : g.dropped <;> simp only [h] at h1 <;> simp [h1]
      | true =>
        by_cases h3 : after.open.val = []
        · refine ⟨g2, o2, ?_, by simp [h2, ho, h3]⟩
          cases h : g.dropped <;> simp only [h] at h1 <;>
            simp [rules.History.impl.open, h3, h1]
        · cases h : g.dropped with
          | true =>
            exact ⟨_, out, by simp [rules.History.impl.open, h3,
                (abandon (past := past) (out := out) op).1]; rfl,
              by simp [ho, h3, h, State.abandon, View.state]⟩
          | false =>
            simp only [h] at h1
            refine ⟨{ g2 with landed := some op }, o2, by simp [rules.History.impl.open, h3, h1],
                ?_⟩
            have h4 : View.state past { g2 with landed := some op } o2 =
              { View.state past g2 o2 with landed := some op.val } := rfl
            rw [h4, h2]
            simp [ho, h3, h]

theorem write_failed (refused : Bool) (f : Small g out 2)
    (l : ∀ w, g.writing = some w → (∀ op, w.then = .Spawned op → refused = false) →
      Gives past (kernel.write.State.lose { g with writing := none } w.then out)
        (({ View.state past g out with writing := none } : State).lose (View.next w.then))) :
    Gives past (kernel.write.State.write_failed g refused out)
      ((View.state past g out).writeFailed refused) := by
  unfold kernel.write.State.write_failed State.writeFailed
  cases hw : g.writing with
  | none =>
    have hg : { g with writing := none } = g := by rw [← hw]
    exact ⟨g, out, by simp [hw, core.option.Option.take, hg], by simp [hw]⟩
  | some w =>
    have l := l w hw
    obtain ⟨after, next⟩ := w
    have stay : ∀ op e, Gives past (do
        let out1 ← kernel.tell out op (.Err e)
        kernel.write.State.over { g with writing := none } false out1)
        ((({ View.state past g out with writing := none } : State).tell op.val
          (.error (View.error e))).over false) := by
      intro op e
      obtain ⟨w, h1, h2, h3⟩ := tell (past := past) (out := out) op (.Err e)
        (by have := f.lists; omega)
      obtain ⟨g', o', h4, h5⟩ := over (past := past) (g := { g with writing := none }) (out :=
          w) false
        (f.wider (m := 1) (by simp [h2])).fields
      exact ⟨g', o', by simp [h1, h4], by rw [h5, h3]; rfl⟩
    cases next <;> cases refused <;> first
      | simpa [hw, core.option.Option.take, View.writing] using l (by simp)
      | simpa [hw, core.option.Option.take, View.writing] using stay _ .AlreadyJournaled
      | simpa [hw, core.option.Option.take, View.writing] using stay _ .Stale

/-- Those that wait are answered, and the dispatches among them stay, dropped. -/
theorem reply_pending (v : alloc.vec.Vec kernel.Pending)
    (hl : out.val.length + v.val.length ≤ Usize.max) :
    ∃ ps w, kernel.write.State.returned_loop0 v (alloc.vec.Vec.new kernel.Pending) out =
        ok (ps, w) ∧ w.val.length ≤ out.val.length + v.val.length ∧ w.val = out.val ++
          (v.val.filter (!·.dropped)).map (fun x => .Reply x.op (.Err .Dropped)) ∧
      ps.val.map View.pending = dropAll (v.val.map View.pending) := by
  obtain ⟨⟨ps, w⟩, h1, h2, h3, h4, -⟩ := over_vec
    (fun it (st : alloc.vec.Vec kernel.Pending × alloc.vec.Vec io.Effect) => (it, st.1, st.2)) id
    (body := fun (it, ps, w) => kernel.write.State.returned_loop0.body it ps w)
    (P := fun st l => st.2.val.length + l.length ≤ out.val.length + v.val.length ∧
      st.2.val ++ (l.filter (!·.dropped)).map (fun x => .Reply x.op (.Err .Dropped)) =
        out.val ++ (v.val.filter (!·.dropped)).map (fun x => .Reply x.op (.Err .Dropped)) ∧
      st.1.val.map View.pending ++ dropAll (l.map View.pending) =
        dropAll (v.val.map View.pending) ∧
      st.1.val.length + l.length ≤ v.val.length)
    (by intro it st hn _; simp [kernel.write.State.returned_loop0.body, hn])
    (by
      rintro it it' ⟨ps, w⟩ ⟨op, request, gone⟩ xs hn ⟨h1, h2, h3, h4⟩
      simp only [List.length_cons] at h1 h2 h3 h4
      obtain ⟨w', h5, h6⟩ := push w (.Reply op (.Err .Dropped)) (by omega)
      obtain ⟨ps', h7, h8⟩ := push ps ⟨op, request, true⟩ (by omega)
      refine ⟨(match request with | .Dispatch _ => ps' | _ => ps, if gone then w else w'), ?_,
        ?_, ?_, ?_, ?_⟩
      · cases gone <;> cases request <;>
          simp [kernel.write.State.returned_loop0.body, hn, kernel.tell, h5, h7]
      · cases gone <;> simp [h6] <;> omega
      · refine Eq.trans ?_ h2; cases gone <;> simp [h6]
      · refine Eq.trans ?_ h3
        cases request <;> simp [h8, dropAll, View.pending, View.request, isDispatch]
      · cases request <;> simp [h8] <;> omega)
    (v := v) (st := (alloc.vec.Vec.new kernel.Pending, out))
    ⟨Nat.le_refl _, rfl, by simp, by simp⟩
  exact ⟨ps, w, h1, by simpa using h2, by simpa using h3, by simpa [dropAll] using h4⟩

theorem bind_of {α β : Type} {x : Result α} {a : α} {k : α → Result β} {r : Result β}
    (h1 : x = ok a) (h2 : k a = r) : (do let a ← x; k a) = r := by rwa [h1, bind_ok]

theorem alone_load (s : State) {h : Option Held} : s.alone.load 1 h ≤ s.load 1 h := by
  have h1 := dropAll_load s.pending
  have h2 := length_le_sum s.samples (·.load) (by intro x; unfold Sample.load; split <;> omega)
  cases h3 : s.waitsForInput <;> have h4 := h3 <;> unfold waitsForInput at h4 <;>
    simp [alone, endWaits_eq, waitsForInput, h4, sayAll, load, logLoad_one] <;> omega

theorem returned (f : Fit past (View.state past g out) none 3) :
    Gives past (kernel.write.State.returned g out) (View.state past g out).returned := by
  by_cases hp : g.phase = .Running
  swap
  · have hp' : ¬ View.phase g.phase = .running := by cases h : g.phase <;> simp [h] at hp ⊢
    exact ⟨g, out, by simp [kernel.write.State.returned, hp'], by simp [State.returned, hp']⟩
  have hpv : (View.state past g out).phase = .running := by simp [hp]
  have m := f.small
  have hl := m.lists
  obtain ⟨g1, o1, h1, h2⟩ := end_waits (past := past) (out := out)
    (g := { g with phase := .Finishing, landed := none, inbox_closed := true }) .Closed
    (by dsimp only; omega)
  have hl1 : o1.val.length + g1.pending.val.length + g1.samples.val.length +
      g1.telling.val.length ≤ Usize.max := by
    have e1 := congrArg (·.log.length) h2
    have e2 := congrArg (·.pending.length) h2
    have e3 := congrArg (·.samples.length) h2
    have e4 := congrArg (·.telling.length) h2
    simp [endWaits_eq, View.effects] at e1 e2 e3 e4
    omega
  obtain ⟨ps, o2, h3, l3, h4, hps⟩ := reply_pending g1.pending (out := o1) (by omega)
  obtain ⟨o3, h5, h6⟩ := push_vec (fun x : kernel.Sample => .Reply x.op (.Err .Dropped))
    (body := fun (it, w) => kernel.write.State.returned_loop1.body it w)
    (by intro it w hn; simp [kernel.write.State.returned_loop1.body, hn])
    (by intro it it' w w' x hn hp
        simp [kernel.write.State.returned_loop1.body, hn, kernel.tell, hp]) g1.samples o2 (by omega)
  have l6 := congrArg List.length h6
  simp only [List.length_append, List.length_map] at l6
  obtain ⟨o4, h7, h8⟩ := push_vec (fun x : U64 => .Reply x (.Err .Dropped))
    (body := fun (it, w) => kernel.write.State.returned_loop2.body it w)
    (by intro it w hn; simp [kernel.write.State.returned_loop2.body, hn])
    (by intro it it' w w' x hn hp
        simp [kernel.write.State.returned_loop2.body, hn, kernel.tell, hp]) g1.telling o3 (by omega)
  have l8 := congrArg List.length h8
  simp only [List.length_append, List.length_map] at l8
  have h5 : kernel.write.State.returned_loop1 g1.samples o2 = ok o3 := h5
  have h7 : kernel.write.State.returned_loop2 g1.telling o3 = ok o4 := h7
  obtain ⟨g2, hg2⟩ : ∃ g2, ({ g1 with
    pending := ps
    samples := alloc.vec.Vec.new kernel.Sample
    telling := alloc.vec.Vec.new U64 } : kernel.State) = g2 := ⟨_, rfl⟩
  have ha : View.state past g2 o4 = (View.state past g out).alone := by
    unfold State.alone
    rw [← show View.state past { g with
        phase := .Finishing, landed := none, inbox_closed := true } out =
      { View.state past g out with phase := .finishing, landed := none, inboxClosed := true } from
        rfl, show Error.closed = View.error .Closed from rfl, ← h2, ← hg2]
    simp [View.state, sayAll, View.effects, h4, h6, h8, hps, History.View.ids, Function.comp_def,
      View.pending, View.sample, List.filter_map]
  have m2 : Small g2 o4 3 := by
    refine Room.small (past := past) (h := none) ?_ ?_
    · rw [ha]; exact Nat.le_trans (Nat.add_le_add_right (alone_load _) 3) f.room
    · have := congrArg State.history ha
      rw [state_history] at this
      rw [this, show (View.state past g out).alone.history = (View.state past g out).history by
        simp [alone, endWaits_eq, sayAll]]
      exact f.good.distinct
  obtain ⟨g3, o5, h9, h10⟩ : ∃ g3 o5, (match g1.op with
      | .None => ok (g2, o4)
      | .Context op _ => kernel.ops.State.drop_op g2 op o4
      | .Call op _ => kernel.ops.State.drop_op g2 op o4
      | .Dispatch op _ => kernel.ops.State.drop_op g2 op o4
      | .Writing op => kernel.ops.State.drop_op g2 op o4
      | .Reporting _ => ok (g2, o4)) = ok (g3, o5) ∧
      View.state past g3 o5 = (match (View.state past g out).op with
        | .context op _ | .call op _ | .dispatch op _ | .writing op =>
          (View.state past g out).alone.dropOp op
        | .none | .reporting _ => (View.state past g out).alone) := by
    have ho : View.op g1.op = View.op g.op := by
      rw [← state_op (past := past) (out := o1), h2, endWaits_eq]; rfl
    have drop := fun op => drop_op (past := past) (g := g2) (out := o4) op (m2.le (by omega))
    rw [ha] at drop
    rw [state_op, ← ho]
    cases g1.op <;> first
      | exact drop _
      | exact ⟨g2, o4, rfl, ha⟩
  have f3 : Small g3 o5 2 := by
    have a := Act.one (Act.returned (i := .returned) rfl hpv)
    have f1 := Fit.acts (k := 2) f a
    replace h10 := h10.trans (returned_drop f.good.sound hpv)
    refine Fit.small (past := past) (h := none) ?_
    rw [h10]
    repeat' split
    · exact f1
    · exact f1.free (Act.one (Act.abortCalls (i := .returned) .cancelled
        (.inr ⟨rfl, by
          simp only [leave, ‹(View.state past g out).op = .dispatch _ _›]⟩)))
    · exact f1
  obtain ⟨g4, o6, h11, h12, h13⟩ := forget_interrupts (past := past) (f3.le (by omega : 0 ≤ 2))
  obtain ⟨o7, h14, -, h15⟩ := push_effect (past := past) (out := o6)
    (.CloseChildren (g4.stop.getD .ParentFinished)) (by have := f3.lists; omega)
  refine ⟨g4, o7, ?_, ?_⟩
  · have hc : (match g4.stop with
        | none => ok (none, rules.Cause.ParentFinished)
        | some cause1 => ok (g4.stop, cause1)) = ok (g4.stop, g4.stop.getD .ParentFinished) := by
      cases h : g4.stop <;> rfl
    have h5 : kernel.write.State.returned_loop1 g1.samples o2 = ok o3 := h5
    subst hg2
    unfold kernel.write.State.returned
    rw [hp]
    refine bind_of (phase_ne _ _) ?_
    refine bind_of h1 ?_
    refine bind_of (a := (g1.pending, alloc.vec.Vec.new kernel.Pending)) rfl ?_
    refine bind_of (a := g1.pending) rfl ?_
    refine bind_of h3 ?_
    refine bind_of (a := (g1.samples, alloc.vec.Vec.new kernel.Sample)) rfl ?_
    refine bind_of (a := g1.samples) rfl ?_
    refine bind_of h5 ?_
    refine bind_of (a := (g1.telling, alloc.vec.Vec.new U64)) rfl ?_
    refine bind_of (a := g1.telling) rfl ?_
    refine bind_of h7 ?_
    refine bind_of h9 ?_
    refine bind_of h11 ?_
    refine bind_of hc ?_
    exact bind_of h14 rfl
  · have hs : History.View.cause (g4.stop.getD .ParentFinished) =
        (View.state past g4 o6).stop.getD .parentFinished := by
      rw [state_stop]; cases g4.stop <;> rfl
    rw [h15, View.effect, hs, h12, h10]
    exact (returned_alone hpv).symm

end Machine.Refine
