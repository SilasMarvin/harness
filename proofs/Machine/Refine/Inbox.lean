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

/-- Telling a wait of a delivery adds one effect, and one to `roused` at most. -/
theorem rouse (op : U64) (how : io.Receive) (hl : out.val.length < Usize.max)
    (hr : g.roused.val.length < Usize.max) :
    ∃ g' w, kernel.inbox.State.rouse g op how out = ok (g', w) ∧
      View.state past g' w = (View.state past g out).rouse ⟨op.val, View.receive how⟩ ∧
      w.val.length = out.val.length + 1 ∧ g'.roused.val.length ≤ g.roused.val.length + 1 := by
  obtain ⟨w, h1, h2, h3⟩ := tell (past := past) (out := out) op (.Ok .Ready) hl
  obtain ⟨v, h4, h5⟩ := push g.roused op hr
  unfold kernel.inbox.State.rouse State.rouse
  by_cases hc : g.resting = true ∧ View.receive how = .ready
  · refine ⟨{ g with roused := v }, w, by simp [hc.1, hc.2, h4, h1], ?_, by simp [h2],
      by simp [h5]⟩
    rw [h3]
    simp [View.state, hc.1, hc.2, h5]
  · refine ⟨g, w, ?_, ?_, by simp [h2], by omega⟩
    · cases hr : g.resting
      · simp only [h1, bind_ok, Bool.false_eq_true, ite_false]
        rw [← hr]
      · simp [h1, show View.receive how ≠ .ready from fun h => hc ⟨hr, h⟩]
        rw [← hr]
    · rw [h3]
      simp only [state_resting, hc, ite_false, List.append_nil]
      rfl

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
      obtain ⟨⟨g', w'⟩, h8, -, h9⟩ := over_vec
        (fun it (st : kernel.State × alloc.vec.Vec io.Effect) => (it, st.1, st.2)) id
        (body := fun (it, g, w) => kernel.inbox.State.deliver_loop.body it g w)
        (P := fun st l => st.2.val.length + st.1.roused.val.length + 2 * l.length ≤ Usize.max ∧
          (l.map View.wait).foldl State.rouse (View.state past st.1 st.2) =
            (View.state past g out).deliver)
        (by intro it st hn _; simp [kernel.inbox.State.deliver_loop.body, hn])
        (by
          rintro it it' ⟨g1, w1⟩ x xs hn ⟨h1, h2⟩
          simp only [List.length_cons] at h1
          obtain ⟨g2, w2, h3, h4, h5, h6⟩ := rouse (past := past) (g := g1) (out := w1) x.op x.how
            (by omega) (by omega)
          refine ⟨(g2, w2), by simp [kernel.inbox.State.deliver_loop.body, hn, h3],
            by dsimp only; omega, ?_⟩
          rw [← h2, h4]; rfl)
        (v := g.waits) (st := ({ g with queued := q, waits := alloc.vec.Vec.new kernel.Wait }, w))
        ⟨by simp only [h6, List.length_append, List.length_singleton]; omega, by
          rw [h7]; simp [h1, h2, State.deliver, View.state, h4, State.say]⟩
      have h8 : kernel.inbox.State.deliver_loop g.waits { g with
        queued := q, waits := alloc.vec.Vec.new kernel.Wait } w = ok (g', w') := h8
      refine ⟨g', w', ?_, ?_⟩
      · simp only [h1, h2, hq, h3, h5, kernel.drain, core.mem.replace, bind_ok, ite_false,
          Bool.false_eq_true]
        rw [← h1]
        simpa using h8
      have h9 : View.state past g' w' = _ := h9
      rw [h9, State.deliver]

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
    by_cases hs : g.samples.val = [] <;> cases hq : g.stepping <;>
    cases hl : g.landed <;> simp [ho, hd, ht, hs, hq, hl, is_asked, Function.comp_def, View.pending]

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

theorem keeps_interrupt (g : kernel.State) (out) : kernel.inbox.State.keeps_interrupt g =
    ok (View.state past g out).keepsInterrupt := by
  unfold kernel.inbox.State.keeps_interrupt State.keepsInterrupt
  cases h1 : g.inbox_closed <;> simp [h1]

theorem end_work (op : U64) (f : Small g out 1) :
    ∃ b g' w, kernel.inbox.State.end_work g op out = ok (b, g', w) ∧
      (View.state past g out).endWork op.val = (b, View.state past g' w) := by
  have hl := f.lists
  unfold kernel.inbox.State.end_work State.endWork
  rw [is_engaged (past := past) g out, keeps_interrupt (past := past) g out]
  obtain ⟨g1, w1, h1, h2⟩ := rest (past := past) (f.le (by omega : 0 ≤ 1))
  cases h3 : (View.state past g out).isEngaged with
  | true => exact ⟨false, g, out, by simp, by simp⟩
  | false =>
    cases h4 : (View.state past g out).keepsInterrupt with
    | false => exact ⟨false, g1, w1, by simp [h1], by simp [h2]⟩
    | true =>
      obtain ⟨v, h5, h6⟩ := push g.waits ⟨op, .Ready⟩ (by omega)
      exact ⟨true, { g with waits := v }, out, by simp [h5], by
        simp [View.state, h6, View.wait]⟩

/-- The waits that are there learn of the interrupt. -/
theorem report_to_waits (f : Fit past (View.state past g out) none 4)
    (c : State.Calm (View.state past g out)) :
    GivesState past out (kernel.inbox.State.report_to_waits g)
      (View.state past g out).reportToWaits := by
  unfold kernel.inbox.State.report_to_waits State.reportToWaits
  rw [keeps_interrupt (past := past) g out]
  by_cases hc : (View.state past g out).keepsInterrupt = true ∧ (View.state past g out).op = .none
  swap
  · refine ⟨g, ?_, by rw [ite_eq_right hc]⟩
    cases h1 : (View.state past g out).keepsInterrupt with
    | false => simp
    | true =>
      cases h2 : g.op with
      | None => exact absurd ⟨h1, by simp [h2]⟩ hc
      | _ => cases g; simp_all
  have ho : g.op = .None := by
    have := hc.2
    cases h : g.op <;> simp [h] at this ⊢
  rw [ite_eq_left hc]
  obtain ⟨g', h1, -, -, -, -, -, h2⟩ := over_vec (fun it (st : kernel.State) => (it, st)) id
    (body := fun (it, g) => kernel.inbox.State.report_to_waits_loop.body it g)
    (P := fun st l => ∃ t, Fit past t none 4 ∧ t.waits = l.map View.wait ∧
      (l ≠ [] → State.Tells t) ∧ View.state past st out = { t with waits := [] } ∧
      (l.map View.wait).foldl State.reportToWait (View.state past st out) =
        (View.state past g out).waits.foldl State.reportToWait
          { View.state past g out with waits := [] })
    (by intro it st hn _; simp [kernel.inbox.State.report_to_waits_loop.body, hn])
    (by
      rintro it it' g1 x xs hn ⟨t, f1, h1, h2, h3, h4⟩
      obtain ⟨a, c'⟩ := State.walk_reportToWait (i := .deliver) rfl f1.good h1 (h2 (by simp))
      have small : Small g1 out 4 := by
        refine Room.small (past := past) (h := none) ?_ ?_
        · have := f1.room
          rw [h3]
          simp only [Room, State.load, List.length_nil] at this ⊢
          omega
        · have := f1.good.distinct
          rwa [show t.history = (View.state past g1 out).history by rw [h3]] at this
      obtain ⟨g2, h5, h6⟩ : GivesState past out (if core.option.Option.is_some g1.interrupt then
          kernel.ops.State.report g1 x.op false else do
            let v ← g1.telling.push x.op
            ok { g1 with telling := v })
          ((View.state past g1 out).reportToWait (View.wait x)) := by
        unfold State.reportToWait
        cases hi : g1.interrupt with
        | some y => simpa [hi, View.wait] using report (past := past) x.op false small
        | none =>
          obtain ⟨v, h5, h6⟩ := push g1.telling x.op (by have := small.lists; omega)
          exact ⟨{ g1 with telling := v }, by simp [h5, hi], by
            simp [hi, View.state, h6, View.wait]⟩
      refine ⟨g2, ?_, _, f1.free a, rfl, fun _ => c', ?_, ?_⟩
      · cases hi : g1.interrupt <;> simp only [hi] at h5
        · cases hv : g1.telling.push x.op <;> simp [hv] at h5
          simp [kernel.inbox.State.report_to_waits_loop.body, hn, hi, hv, h5]
        · simp at h5
          simp [kernel.inbox.State.report_to_waits_loop.body, hn, hi, h5]
      · rw [h6, h3, State.reportToWait_waits]
      · rw [h6, ← h4]; rfl)
    (v := g.waits) (st := { g with waits := alloc.vec.Vec.new kernel.Wait })
    ⟨_, f, rfl, fun hw => (⟨f.good, c⟩ : State.Good _).tells (by simpa using hw) hc.1 hc.2, rfl,
      rfl⟩
  have h1 : kernel.inbox.State.report_to_waits_loop g.waits { g with
    waits := alloc.vec.Vec.new kernel.Wait } = ok g' := h1
  have h2 : View.state past g' out = _ := h2
  refine ⟨g', ?_, h2⟩
  rw [hc.1]
  simp only [ho, bind_ok, ite_true, kernel.drain, core.mem.replace]
  rw [← ho]
  simpa using h1

/-! ### Receiving -/

theorem take_delivery (op : U64) (hp : g.phase = .Running) (ht : g.taken.val < g.queued.val)
    {ms : List Msg} (f : Fit past (View.state past g out) (some ⟨op.val, ms, none, none⟩) 2) :
    Gives past (kernel.inbox.State.take_delivery g op out)
      ((View.state past g out).takeDelivery op.val) := by
  have hl := f.small.lists
  obtain ⟨t, h1, h2⟩ := ok_of_spec (U64.add_spec (x := g.taken) (y := 1#u64) (by scalar_tac))
  obtain ⟨w, h3, -, h4⟩ := tell (past := past) (out := out) op (.Ok (.Took t)) (by omega)
  have f0 := f.free (Act.takeDelivery (i := .receive op.val .take) (h := ⟨op.val, ms, none, none⟩)
    rfl (by simp [hp]) (by simpa using ht)).one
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
      obtain ⟨u, kept', a, h10, h11, h12, h13⟩ :=
        State.walk_mark (i := .receive op.val .take) ⟨_, rfl⟩ h5 h6 h7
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
      taken := t, resting := false, roused := alloc.vec.Vec.new U64,
      marks := alloc.vec.Vec.new kernel.Mark }, w))
    ⟨_, [], f0, rfl, by show View.phase g.phase = _; simp [hp], rfl, by rw [h4]; simp [View.state,
        h2, State.tell, State.say, State.wake], by
      rw [h4]; simp [View.state, h2, State.takeDelivery, State.wake]⟩
  have h5 : kernel.inbox.State.take_delivery_loop g.marks { g with
    taken := t, resting := false, roused := alloc.vec.Vec.new U64,
    marks := alloc.vec.Vec.new kernel.Mark } w = ok (g', w') := h5
  exact ⟨g', w', by
    simp [kernel.inbox.State.take_delivery, kernel.inbox.State.wake, h1, h3, kernel.drain,
      core.mem.replace, h5], h8⟩

theorem receive_queued (op : U64) (how : io.Receive) (hp : g.phase = .Running)
    {ms : List Msg} (f : Fit past (View.state past g out) (some ⟨op.val, ms, none, none⟩) 2) :
    Gives past (kernel.inbox.State.receive_queued g op how out)
      ((View.state past g out).receiveQueued op.val (View.receive how)) := by
  have hl := f.small.lists
  have f1 := f.small.le (by omega : 1 ≤ 2)
  unfold kernel.inbox.State.receive_queued State.receiveQueued
  by_cases h1 : g.taken.val < g.queued.val
  · by_cases h2 : View.receive how = .take
    · simpa [h1, h2] using take_delivery op hp h1 f
    · obtain ⟨g', w, h3, h4, -⟩ := rouse (past := past) (out := out) (g := { g with
          roused := if View.receive how = .ready then alloc.vec.Vec.new U64 else g.roused }) op how
          (by omega) (by dsimp only; split <;> first | omega | (simp; omega))
      refine ⟨g', w, ?_, ?_⟩
      · by_cases h5 : View.receive how = .ready <;> simp [h1, h2, h5] at h3 ⊢ <;> exact h3
      · rw [h4]
        by_cases h5 : View.receive how = .ready
        · simp [h1, h2, h5]; rfl
        · simp [h1, h2, h5]
  · cases h3 : g.inbox_closed with
    | true =>
      by_cases h5 : View.receive how = .ready
      · obtain ⟨g', w, h6, h7⟩ := told (past := past) (g := { g with
          resting := false, roused := alloc.vec.Vec.new U64 }) (out := out) op (.Err .Closed)
          ⟨by simp; omega, f1.opened, f1.starting⟩
        refine ⟨g', w, by simpa [h1, h3, h5, kernel.inbox.State.wake] using h6, ?_⟩
        rw [h7]
        simp [h1, h3, h5, View.state, State.wake]
      · simpa [h1, h3, h5] using told (past := past) op (.Err .Closed) f1
    | false =>
      by_cases h2 : View.receive how = .take
      · simpa [h1, h2, h3] using told (past := past) op (.Ok .Empty) f1
      · obtain ⟨w, h4, h5⟩ := push g.waits ⟨op, how⟩ (by omega)
        exact ⟨{ g with waits := w }, out, by simp [h1, h2, h4, h3],
          by simp [h1, h2, h3, View.state, h5, View.wait]⟩

/-- Work that ends without a report is at rest, or goes on. -/
theorem walk_endWork {i : Input} {s t : State} {op : Nat} (hp : s.phase = .running)
    (hh : ∀ x, h = some x → i = .receive x.op .ready) (hs : h.isSome)
    (he : s.endWork op = (false, t)) :
    Acts i 0 0 s h t h ∧ t.phase = .running := by
  unfold State.endWork at he
  split at he
  · obtain rfl := (Prod.mk.inj he).2; exact ⟨.refl, hp⟩
  · split at he
    · simp at he
    · obtain rfl := (Prod.mk.inj he).2
      exact ⟨(Act.rest hp (by simpa using ‹¬ s.isEngaged = true›)
        (by simpa using ‹¬ s.keepsInterrupt = true›) hh (.inl hs)).one, hp⟩

theorem receive (op : U64) (how : io.Receive)
    (f : Fit past (View.state past g out) (some ⟨op.val, [], none, none⟩) 4) :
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
    · obtain ⟨b, g', w, h4, h5⟩ := end_work (past := past) op (f.small.le (by omega))
      simp only [h3, h5, receive_eq, bind_ok, h4, View.receive.eq_1, decide_true, ite_true]
      cases b with
      | true => exact ⟨g', w, by simp, by simp⟩
      | false =>
        obtain ⟨a, hr⟩ := walk_endWork (i := .receive op.val .ready)
          (h := some ⟨op.val, [], none, none⟩) (by simp [hp]) (by rintro x ⟨⟩; rfl) rfl h5
        have f' := f.free a
        have hp' : g'.phase = .Running := by
          rw [state_phase] at hr
          cases h : g'.phase <;> simp [h] at hr ⊢
        simpa [h3] using receive_queued op how hp' (f'.le (by omega))
    · simpa [h3] using receive_queued op how hp (f.le (by omega))

end Machine.Refine
