import Machine.Refine.Calls
import Machine.Refine.Stop

/-!
# `inbox.rs`
-/

open Aeneas Aeneas.Std Result ControlFlow
open harness_kernel

namespace Machine.Refine

open History (Msg St)
open History.Loops

attribute [-simp] UScalar.neq_to_neq_val

variable {past : List Event} {g : kernel.State} {out : alloc.vec.Vec io.Effect}
  {h : Option Held} {n : Nat}

theorem deliver (f : Small g out 1) :
    Gives past (kernel.inbox.State.deliver g out) (View.state past g out).deliver := by
  have hl := f.lists
  unfold kernel.inbox.State.deliver State.deliver
  have refused : Gives past (do
      let out1 ← out.push (.Refused .Closed)
      ok (g, out1)) ((View.state past g out).say (.refused .closed)) := by
    obtain ⟨w, h1, -, h2⟩ := push_effect (past := past) (out := out) (.Refused .Closed) (by omega)
    exact ⟨g, w, by simp [h1], h2 g⟩
  have hq : g.queued = core.num.U64.MAX ↔ g.queued.val = maxDelivery := by
    have : (core.num.U64.MAX).val = maxDelivery := by
      simp [core.num.U64.MAX, maxDelivery, U64.rMax]
    rw [← this]
    exact ⟨fun h => congrArg _ h, UScalar.eq_of_val_eq⟩
  cases h1 : g.inbox_closed with
  | true => simpa [h1] using refused
  | false =>
    by_cases h2 : g.queued.val = maxDelivery
    · simpa [h1, h2, hq] using refused
    · obtain ⟨q, h3, h4⟩ := ok_of_spec (U64.add_spec (x := g.queued) (y := 1#u64)
        (by unfold maxDelivery at h2; scalar_tac))
      obtain ⟨w, h5, h6, h7⟩ := push_effect (past := past) (out := out) (.Queued q) (by omega)
      obtain ⟨w', h8, h9⟩ := push_vec (fun x : kernel.Wait => io.Effect.Reply x.op (.Ok .Ready))
        (body := fun (it, w) => kernel.inbox.State.deliver_loop.body it w)
        (by intro it w hn; simp [kernel.inbox.State.deliver_loop.body, hn])
        (by intro it it' w w' x hn hp
            simp [kernel.inbox.State.deliver_loop.body, hn, kernel.tell, hp])
        g.waits w (by simp [h6]; omega)
      have h8 : kernel.inbox.State.deliver_loop g.waits w = ok w' := h8
      refine ⟨{ g with queued := q, waits := alloc.vec.Vec.new kernel.Wait }, w', ?_, ?_⟩
      · simp [h1, h2, hq, h3, h5, kernel.drain, core.mem.replace, h8]
      · simp [h1, h2, View.state, State.say, State.sayAll, View.effects, h9, h6, h4, View.wait,
          Function.comp_def]

/-! ### What the kernel asks of its state -/

theorem is_asked (g : kernel.State) : kernel.inbox.State.is_asked g =
    ok (g.pending.val.any (!·.dropped)) := by
  have := any_slice (fun p : kernel.Pending => !p.dropped)
    (body := fun it => kernel.inbox.State.is_asked_loop.body it)
    (by intro it hn; simp [kernel.inbox.State.is_asked_loop.body, hn])
    (by intro it it' x hn; cases h : x.dropped <;>
          simp [kernel.inbox.State.is_asked_loop.body, hn, h]) g.pending.deref
  simpa [kernel.inbox.State.is_asked, kernel.inbox.State.is_asked_loop] using this

theorem is_engaged (g : kernel.State) (out) :
    kernel.inbox.State.is_engaged g = ok (View.state past g out).isEngaged := by
  unfold kernel.inbox.State.is_engaged State.isEngaged
  cases ho : g.op <;> cases hd : g.dropped <;> by_cases ht : g.telling.val = [] <;>
    by_cases hs : g.samples.val = [] <;> simp [ho, hd, ht, hs, is_asked, Function.comp_def,
        View.pending]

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

theorem refuses (g : kernel.State) (out) (how : io.Receive) : ∃ r,
    kernel.inbox.State.refuses g how = ok r ∧
      (View.state past g out).refuses (View.receive how) = r.map View.error := by
  unfold kernel.inbox.State.refuses State.refuses
  by_cases h1 : View.phase g.phase = .running
  · cases how <;> cases h2 : g.failed <;> cases h3 : g.stop <;>
      simp [h1, h2, h3, core.option.Option.map, P.Insts.CoreOpsFunctionFnOnceTupleCauseError,
        P.Insts.CoreOpsFunctionFnOnceTupleCauseError.call_once, io.Error.Stopped.constructor]
  · exact ⟨some .Closed, by simp [h1], by simp [h1]⟩

theorem rest (f : Small g out 0) :
    Gives past (kernel.inbox.State.rest g out) (View.state past g out).rest := by
  obtain ⟨g', w, h1, h2, -⟩ := forget_interrupt (past := past)
    (g := { g with resting := true, served := g.taken }) f.fields
  exact ⟨g', w, h1, h2⟩

theorem end_work (op : U64) (f : Small g out 4) :
    ∃ b g' w, kernel.inbox.State.end_work g op out = ok (b, g', w) ∧
      (View.state past g out).endWork op.val = (b, View.state past g' w) := by
  unfold kernel.inbox.State.end_work State.endWork
  rw [is_engaged (past := past) g out]
  obtain ⟨g1, w1, h1, h2⟩ := rest (past := past) (f.le (by omega : 0 ≤ 4))
  cases h3 : (View.state past g out).isEngaged with
  | true => exact ⟨false, g, out, by simp, by simp⟩
  | false =>
    cases h4 : g.inbox_closed with
    | false => exact ⟨false, g1, w1, by simp [h1], by simp [h4, h2]⟩
    | true =>
      cases h5 : g.interrupt with
      | none => exact ⟨false, g1, w1, by simp [h1], by simp [h4, h5, h2]⟩
      | some x =>
        cases h6 : g.op with
        | None =>
          obtain ⟨g2, h7, h8⟩ := report (past := past) op false f
          refine ⟨true, g2, out, ?_, by simp [h4, h5, h6, h8]⟩
          have : { g with op := .None, inbox_closed := true, interrupt := some x } = g := by
            rw [← h6, ← h4, ← h5]
          simp [this, h7]
        | _ =>
          have : { g with inbox_closed := true, interrupt := some x } = g := by rw [← h4, ← h5]
          exact ⟨false, g, out, by simp [← h6, this], by simp [h4, h5, h6]⟩

/-! ### Receiving -/

theorem take_delivery (op : U64) (hp : g.phase = .Running) (ht : g.taken.val < g.queued.val)
    {ms : List Msg} (f : Fit past (View.state past g out) (some ⟨op.val, ms, none⟩) 2) :
    Gives past (kernel.inbox.State.take_delivery g op out)
      ((View.state past g out).takeDelivery op.val) := by
  have hl := f.small.lists
  obtain ⟨t, h1, h2⟩ := ok_of_spec (U64.add_spec (x := g.taken) (y := 1#u64) (by scalar_tac))
  obtain ⟨w, h3, -, h4⟩ := tell (past := past) (out := out) op (.Ok (.Took t)) (by omega)
  have f0 := f.free (Act.takeDelivery (i := .deliver) (h := ⟨op.val, ms, none⟩)
    (by simp [hp]) (by simpa using ht)).one
  obtain ⟨⟨g', w'⟩, h5, u, kept, f1, h6, -, -, h7, h8⟩ := over_vec
    (fun it (st : kernel.State × alloc.vec.Vec io.Effect) => (it, st.1, st.2)) id
    (body := fun (it, g, w) => kernel.inbox.State.take_delivery_loop.body it g w)
    (P := fun st l => ∃ t kept, Fit past t none 2 ∧ t.marks = kept ++ l.map View.mark ∧
      t.phase = .running ∧ t.resting = false ∧
      View.state past st.1 st.2 = { t with marks := kept } ∧
      (l.map View.mark).foldl State.takeMark (View.state past st.1 st.2) =
        (View.state past g out).takeDelivery op.val)
    (by intro it st hn _; simp [kernel.inbox.State.take_delivery_loop.body, hn])
    (by
      rintro it it' ⟨g1, w1⟩ x xs hn ⟨t, kept, f1, h5, h6, h7, h8, h9⟩
      obtain ⟨u, kept', a, h10, h11, h12, h13⟩ := State.walk_mark (i := .deliver) h5 h6 h7
      have small : Small g1 w1 2 := by
        refine Room.small (past := past) (h := none) ?_ ?_
        · have := f1.room
          rw [h8]
          simp only [Room, State.load, h5, List.length_append, List.length_cons] at this ⊢
          omega
        · have := f1.good.distinct
          rwa [show t.history = (View.state past g1 w1).history by rw [h8]] at this
      obtain ⟨g2, w2, h14, h15⟩ : Gives past (if x.delivery = g1.taken then
          kernel.stop.State.interrupt_work g1 x.interrupt w1 else do
            let v ← g1.marks.push x
            ok ({ g1 with marks := v }, w1)) ((View.state past g1 w1).takeMark (View.mark x)) := by
        have hd : (View.mark x).delivery = (View.state past g1 w1).taken ↔ x.delivery = g1.taken :=
          ⟨UScalar.eq_of_val_eq, fun h => congrArg UScalar.val h⟩
        unfold State.takeMark
        by_cases h : x.delivery = g1.taken
        · rw [ite_eq_left h, ite_eq_left (hd.mpr h)]
          exact interrupt_work (past := past) x.interrupt small
        · obtain ⟨v, h14, h15⟩ := push g1.marks x (by have := small.lists; omega)
          exact ⟨{ g1 with marks := v }, w1, by simp [h, h14], by
            simp only [hd, h, ite_false]; simp [View.state, h15]⟩
      refine ⟨(g2, w2), ?_, u, kept', f1.free a, h10, h11, h12, ?_, ?_⟩
      · by_cases h : x.delivery = g1.taken
        · simp only [h, ite_true] at h14
          simp [kernel.inbox.State.take_delivery_loop.body, hn, h, h14]
        · simp only [h, ite_false] at h14
          cases hv : g1.marks.push x <;> rw [hv] at h14 <;> simp at h14
          simp [kernel.inbox.State.take_delivery_loop.body, hn, h, hv, h14]
      · rw [h15, h8, h13]
      · rw [h15, ← h9]; rfl)
    (v := g.marks) (st := ({ g with
      taken := t, resting := false, marks := alloc.vec.Vec.new kernel.Mark }, w))
    ⟨_, [], f0, rfl, by show View.phase g.phase = _; simp [hp], rfl, by rw [h4]; simp [View.state,
        h2, State.tell, State.say], by
      rw [h4]; simp [View.state, h2, State.takeDelivery]⟩
  have h5 : kernel.inbox.State.take_delivery_loop g.marks { g with
    taken := t, resting := false, marks := alloc.vec.Vec.new kernel.Mark } w = ok (g', w') := h5
  exact ⟨g', w', by simp [kernel.inbox.State.take_delivery, h1, h3, kernel.drain, core.mem.replace,
      h5],
    h8⟩

theorem receive_queued (op : U64) (how : io.Receive) (hp : g.phase = .Running)
    {ms : List Msg} (f : Fit past (View.state past g out) (some ⟨op.val, ms, none⟩) 2) :
    Gives past (kernel.inbox.State.receive_queued g op how out)
      ((View.state past g out).receiveQueued op.val (View.receive how)) := by
  have hl := f.small.lists
  have f1 := f.small.le (by omega : 1 ≤ 2)
  unfold kernel.inbox.State.receive_queued State.receiveQueued
  by_cases h1 : g.taken.val < g.queued.val
  · by_cases h2 : View.receive how = .take
    · simpa [h1, h2] using take_delivery op hp h1 f
    · simpa [h1, h2] using told (past := past) op (.Ok .Ready) f1
  · cases h3 : g.inbox_closed with
    | true => simpa [h1, h3] using told (past := past) op (.Err .Closed) f1
    | false =>
      by_cases h2 : View.receive how = .take
      · simpa [h1, h2, h3] using told (past := past) op (.Ok .Empty) f1
      · obtain ⟨w, h4, h5⟩ := push g.waits ⟨op, how⟩ (by omega)
        exact ⟨{ g with waits := w }, out, by simp [h1, h2, h4, h3],
          by simp [h1, h2, h3, View.state, h5, View.wait]⟩

/-- Work that ends without a report is at rest, or goes on. -/
theorem walk_endWork {i : Input} {s t : State} {op : Nat} (hp : s.phase = .running)
    (he : s.endWork op = (false, t)) : Acts i 0 0 s h t h ∧ t.phase = .running := by
  unfold State.endWork at he
  split at he
  · obtain rfl := (Prod.mk.inj he).2; exact ⟨.refl, hp⟩
  · split at he
    · obtain rfl := (Prod.mk.inj he).2
      exact ⟨(Act.rest hp (by simpa using ‹¬ s.isEngaged = true›)).one, hp⟩
    · split at he
      · simp at he
      · obtain rfl := (Prod.mk.inj he).2; exact ⟨.refl, hp⟩

theorem receive (op : U64) (how : io.Receive)
    (f : Fit past (View.state past g out) (some ⟨op.val, [], none⟩) 4) :
    Gives past (kernel.inbox.State.receive g op how out)
      ((View.state past g out).receive op.val (View.receive how)) := by
  unfold kernel.inbox.State.receive State.receive
  obtain ⟨r, h1, h2⟩ := refuses (past := past) g out how
  rw [h2]
  cases r with
  | some e => simpa [h1] using told (past := past) op (.Err e) (f.small.le (by omega))
  | none =>
    have hp : g.phase = .Running := by
      cases h : g.phase <;> simp [State.refuses, h] at h2 ⊢
    simp only [h1, Option.map_none, bind_ok]
    by_cases h3 : View.receive how = .ready
    · obtain ⟨b, g', w, h4, h5⟩ := end_work (past := past) op f.small
      simp only [h3, h5, receive_eq, bind_ok, h4, View.receive.eq_1, decide_true, ite_true]
      cases b with
      | true => exact ⟨g', w, by simp, by simp⟩
      | false =>
        obtain ⟨a, hr⟩ := walk_endWork (i := .deliver) (h := some ⟨op.val, [], none⟩)
          (by simp [hp]) h5
        have f' := f.free a
        have hp' : g'.phase = .Running := by
          rw [state_phase] at hr
          cases h : g'.phase <;> simp [h] at hr ⊢
        simpa [h3] using receive_queued op how hp' (f'.le (by omega))
    · simpa [h3] using receive_queued op how hp (f.le (by omega))

end Machine.Refine
