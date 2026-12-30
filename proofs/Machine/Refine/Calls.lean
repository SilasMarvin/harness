import Machine.Refine.Base

/-!
# `calls.rs`, and what `ops.rs` ends an operation with
-/

open Aeneas Aeneas.Std Result ControlFlow
open harness_kernel

namespace Machine.Refine

open History (Msg St)
open History.Loops

attribute [-simp] UScalar.neq_to_neq_val

variable {past : List Event} {g : kernel.State} {out : alloc.vec.Vec io.Effect}
  {h : Option Held} {n : Nat}

/-- Pushing items of open calls one by one. -/
theorem push_result (items : alloc.vec.Vec io.Item) (call : U64) (source : io.Source)
    (hl : items.val.length < Usize.max) {α : Type} (k : alloc.vec.Vec io.Item → Result α) :
    ∃ w, (do
      let v ← kernel.one call
      let e ← kernel.results v
      let w ← items.push { entry := e, source }
      k w) = k w ∧ w.val.length = items.val.length + 1 ∧
      View.items w = View.items items ++ [⟨results [call.val], View.source source⟩] := by
  obtain ⟨v, e, h1, h2, h3⟩ := results_item call source
  obtain ⟨w, h4, h5⟩ := push items ⟨e, source⟩ hl
  exact ⟨w, by simp [h1, h2, h4], by simp [h5], by simp [View.items, h5, h3]⟩

theorem report_loop (s : Slice U64) (items : alloc.vec.Vec io.Item)
    (hl : items.val.length + s.val.length ≤ Usize.max) :
    ∃ w, kernel.ops.State.report_loop ⟨s, 0⟩ items = ok w ∧
      w.val.length = items.val.length + s.val.length ∧
      View.items w = View.items items ++
        (History.View.ids s.val).map (fun c => ⟨results [c], .cancelled⟩) := by
  unfold kernel.ops.State.report_loop
  obtain ⟨w, h1, h2, h3⟩ := over_slice (fun it w => (it, w)) id
    (body := fun (it, w) => kernel.ops.State.report_loop.body it w)
    (P := fun w l => w.val.length + l.length = items.val.length + s.val.length ∧
      View.items w ++ (History.View.ids l).map (fun c => ⟨results [c], .cancelled⟩) =
        View.items items ++ (History.View.ids s.val).map (fun c => ⟨results [c], .cancelled⟩))
    (by intro it w hn _; simp [kernel.ops.State.report_loop.body, hn])
    (by
      intro it it' w x xs hn ⟨h1, h2⟩
      simp only [List.length_cons] at h1
      obtain ⟨w', h3, h4, h5⟩ := push_result w x .Cancelled (by omega)
        (fun items1 => ok (cont (it', items1)))
      refine ⟨w', by simpa [kernel.ops.State.report_loop.body, hn] using h3, by omega, ?_⟩
      rw [h5, ← h2]
      simp [View.source])
    (s := s) (st := items) ⟨rfl, rfl⟩
  exact ⟨w, h1, by simpa using h2, by simpa using h3⟩

theorem report (op : U64) (text : Bool) (f : Small g out 4) :
    GivesState past out (kernel.ops.State.report g op text)
      ((View.state past g out).report op.val text) := by
  have h1 := f.lists
  have h2 := f.opened
  unfold kernel.ops.State.report State.report
  cases hi : g.interrupt with
  | none => exact ⟨{ g with interrupt := none }, by simp [hi], by simp [View.state, hi]⟩
  | some x =>
    obtain ⟨items, h3, h4, h5⟩ : ∃ items : alloc.vec.Vec io.Item,
        (if text then alloc.vec.Vec.push (alloc.vec.Vec.new io.Item)
            { entry := .Message ⟨.Assistant, alloc.vec.Vec.new U64, alloc.vec.Vec.new U64⟩ true,
              source := .Cut op }
          else ok (alloc.vec.Vec.new io.Item)) = ok items ∧ items.val.length ≤ 1 ∧
        View.items items =
          if text then [⟨.message ⟨.assistant, [], []⟩ true, .cut op.val⟩] else [] := by
      cases text with
      | false => exact ⟨_, rfl, by simp, rfl⟩
      | true =>
        obtain ⟨w, h1, h2⟩ := push (alloc.vec.Vec.new io.Item) _ (by simp; scalar_tac)
        exact ⟨w, h1, by simp [h2], by simp [View.items, h2, View.item, History.View.entry,
          History.View.message, History.View.role, View.source]⟩
    obtain ⟨items1, h6, h7, h8⟩ := report_loop g.history.open.deref items (by simp; omega)
    simp only [deref_val] at h7 h8
    obtain ⟨items2, h9, h10, h11⟩ : ∃ items2 : alloc.vec.Vec io.Item,
        (match x.note with
          | none => ok items1
          | some message => alloc.vec.Vec.push items1
            { entry := .Message message false, source := .Interrupt x.op }) = ok items2 ∧
        items2.val.length ≤ items1.val.length + 1 ∧
        View.items items2 = View.items items1 ++ match (View.interrupt x).note with
          | some m => [⟨.message m false, .interrupt (View.interrupt x).op⟩]
          | none => [] := by
      cases hn : x.note with
      | none => exact ⟨_, rfl, by simp, by simp [View.interrupt, hn]⟩
      | some m =>
        obtain ⟨w, h1, h2⟩ := push items1 ⟨.Message m false, .Interrupt x.op⟩ (by omega)
        exact ⟨w, h1, by simp [h2], by simp [View.items, h2, View.item, History.View.entry,
          View.source, View.interrupt, hn]⟩
    obtain ⟨items3, h12, h13⟩ := push items2
      ⟨.Interrupted x.note.isSome, .Interrupt x.op⟩ (by omega)
    obtain ⟨telling, h14, h15⟩ := push g.telling op (by omega)
    obtain ⟨g', h16, h17⟩ := enqueue (past := past) (out := out) (g := { g with
      op := .Reporting, landed := none, interrupt := none, telling := telling }) items3
      (.Reported x.op) (by simp; omega)
    refine ⟨g', ?_, ?_⟩
    · cases hn : x.note <;> simp only [hn, Option.isSome_none, Option.isSome_some] at h9 h12 <;>
        simp [hi, hn, h3, h6, h9, h12, h14, h16, rules.History.impl.open]
    · rw [h17]
      simp [View.state, hi, State.enqueue, State.reportItems, View.op, h15, View.next,
        View.items, h13, View.item, History.View.entry, View.source, View.interrupt]
      rw [show items2.val.map View.item = View.items items2 from rfl, h11, h8, h5]
      cases hn : x.note <;> simp [hn, View.interrupt, History.View.history]

theorem end_op (op : U64) (r : core.result.Result io.Outcome io.Error) (f : Small g out 1) :
    Gives past (kernel.ops.State.end g op r out)
      ((View.state past g out).endOp op.val (View.reply r)) := by
  have h1 := f.lists
  cases hd : g.dropped with
  | true =>
    exact ⟨{ g with op := .None, dropped := false }, out, by simp [kernel.ops.State.end, hd],
      by simp [View.state, State.endOp, hd, View.op]⟩
  | false =>
    obtain ⟨w, h2, h3, h4⟩ := tell (past := past) (out := out) op r (by omega)
    refine ⟨{ g with op := .None, dropped := false }, w, by simp [kernel.ops.State.end, hd, h2], ?_⟩
    rw [h4]
    simp [View.state, State.endOp, State.tell, State.say, hd, View.op]

theorem write_last (op : U64) (items : alloc.vec.Vec io.Item)
    (r : core.result.Result io.Outcome io.Error) (landed : Bool) (f : Small g out 1) :
    GivesState past out (kernel.ops.State.write_last g op items r landed)
      ((View.state past g out).writeLast op.val (View.items items) (View.reply r) landed) := by
  have h1 := f.lists
  exact enqueue (g := { g with op := .Writing op }) items (.Done op r landed) (by simp; omega)

theorem answers_loop (s : Slice U64) (hist : rules.History) (keep : Bool) (source : io.Source)
    (hl : s.val.length ≤ Usize.max) :
    ∃ w, kernel.calls.State.answers_loop ⟨s, 0⟩ hist keep source (alloc.vec.Vec.new io.Item) =
        ok w ∧ View.items w =
        ((History.View.ids s.val).filter fun c =>
          !(keep && decide (c ∈ (History.View.history hist).parked))).map
            fun c => ⟨results [c], View.source source⟩ := by
  unfold kernel.calls.State.answers_loop
  obtain ⟨w, h1, h2, h3⟩ := over_slice (fun it w => (it, w)) id
    (body := fun (it, w) => kernel.calls.State.answers_loop.body hist keep source it w)
    (P := fun w l => w.val.length + l.length ≤ s.val.length ∧
      View.items w ++ ((History.View.ids l).filter fun c =>
          !(keep && decide (c ∈ (History.View.history hist).parked))).map
            (fun c => ⟨results [c], View.source source⟩) =
        ((History.View.ids s.val).filter fun c =>
          !(keep && decide (c ∈ (History.View.history hist).parked))).map
            fun c => ⟨results [c], View.source source⟩)
    (by intro it w hn _; simp [kernel.calls.State.answers_loop.body, hn])
    (by
      intro it it' w x xs hn ⟨h1, h2⟩
      simp only [List.length_cons] at h1
      obtain ⟨w', h3, h4, h5⟩ := push_result w x source (by omega)
        (fun items1 => ok (cont (it', items1)))
      have hx : x.val ∈ (History.View.history hist).parked ↔ x ∈ hist.parked.val :=
        History.Refine.mem_ids
      by_cases hk : keep = true ∧ x ∈ hist.parked.val
      · refine ⟨w, by simp [kernel.calls.State.answers_loop.body, hn, hk.1, hk.2,
          rules.History.impl.parked, History.Refine.has], by omega, ?_⟩
        rw [← h2]
        simp [hk.1, hx.mpr hk.2]
      · refine ⟨w', ?_, by omega, ?_⟩
        · cases keep <;> simp only [true_and, reduceCtorEq, false_and, not_false_eq_true] at hk <;>
            simpa [kernel.calls.State.answers_loop.body, hn, hk, rules.History.impl.parked,
              History.Refine.has] using h3
        · have : (keep && decide (x.val ∈ (History.View.history hist).parked)) = false := by
            simpa [hx] using hk
          rw [h5, ← h2, History.Refine.ids_cons, List.filter_cons, this]
          simp)
    (s := s) (st := alloc.vec.Vec.new io.Item) ⟨by simp, by simp [View.items]⟩
  exact ⟨w, h1, by simpa using h3⟩

theorem answers (f : Small g out n) : ∃ w, kernel.calls.State.answers g = ok w ∧
    View.items w = (View.state past g out).answers := by
  have h2 := f.opened
  have key : ∃ keep source, (match g.stop with
      | none => ok (g.keep_parked, io.Source.Cancelled)
      | some c => match c with
        | .Cancelled => ok (false, io.Source.Cancelled)
        | .ParentFinished => ok (false, io.Source.Cancelled)
        | .ShutDown => ok (g.keep_parked, io.Source.Unknown)) = ok (keep, source) ∧
      keep = (View.state past g out).keeps ∧
      View.source source = (View.state past g out).answerSource := by
    rcases hs : g.stop with _ | _ | _ | _ <;>
      exact ⟨_, _, rfl, by simp [State.keeps, View.state, hs, History.View.cause],
        by simp [State.answerSource, View.state, hs, History.View.cause]⟩
  obtain ⟨keep, source, h3, h4, h5⟩ := key
  obtain ⟨w, h6, h7⟩ := answers_loop g.history.open.deref g.history keep source
    (by rw [deref_val]; omega)
  refine ⟨w, ?_, ?_⟩
  · rcases hs : g.stop with _ | _ | _ | _ <;> simp only [hs, ok.injEq, Prod.mk.injEq] at h3 <;>
      obtain ⟨rfl, rfl⟩ := h3 <;>
      simp [kernel.calls.State.answers, hs, rules.History.impl.open, h6]
  · rw [h7, h4, h5, deref_val]; rfl

theorem answer_open (op : U64) (r : core.result.Result io.Outcome io.Error) (f : Small g out 1) :
    Gives past (kernel.calls.State.answer_open g op r out)
      ((View.state past g out).answerOpen op.val (View.reply r)) := by
  obtain ⟨w, h1, h2⟩ := answers (past := past) f
  unfold State.answerOpen
  rw [← h2]
  by_cases hw : w.val = []
  · obtain ⟨g', o, h3, h4⟩ := end_op (past := past) op r f
    exact ⟨g', o, by simp [kernel.calls.State.answer_open, h1, hw, h3],
      by rw [h4]; simp [View.items, hw]⟩
  · obtain ⟨g', h3, h4⟩ := write_last (past := past) op w r false f
    exact ⟨g', out, by simp [kernel.calls.State.answer_open, h1, hw, h3],
      by rw [h4]; simp [View.items, hw]⟩

/-! ### Starting calls -/

theorem start_calls_loop0 (s : Slice kernel.Call) (hl : s.val.length ≤ Usize.max) :
    ∃ running begun, kernel.calls.State.start_calls_loop0 ⟨s, 0⟩ 0#usize (alloc.vec.Vec.new U64) =
        ok (running, begun) ∧
      running.val = (s.val.map View.call).countP (!·.ended) ∧
      History.View.ids begun.val = (s.val.map View.call).map (·.id) := by
  unfold kernel.calls.State.start_calls_loop0
  obtain ⟨⟨running, begun⟩, h1, h2, h3, h4⟩ := over_slice
    (fun it (st : Usize × alloc.vec.Vec U64) => (it, st.1, st.2)) id
    (body := fun (it, running, begun) => kernel.calls.State.start_calls_loop0.body it running begun)
    (P := fun st l => st.1.val + l.length ≤ s.val.length ∧
      st.2.val.length + l.length ≤ s.val.length ∧
      st.1.val + (l.map View.call).countP (!·.ended) = (s.val.map View.call).countP (!·.ended) ∧
      History.View.ids st.2.val ++ (l.map View.call).map (·.id) = (s.val.map View.call).map (·.id))
    (by intro it st hn _; simp [kernel.calls.State.start_calls_loop0.body, hn])
    (by
      rintro it it' ⟨running, begun⟩ x xs hn ⟨h1, h2, h3, h4⟩
      simp only [List.length_cons] at h1 h2 h3 h4
      obtain ⟨w, h5, h6⟩ := push begun x.id (by omega)
      cases he : x.ended with
      | true =>
        refine ⟨(running, w), by simp [kernel.calls.State.start_calls_loop0.body, hn, h5, he],
          by dsimp only; omega, by simp [h6]; omega, ?_, ?_⟩
        · rw [← h3]; simp [View.call, he]
        · rw [← h4]; simp [h6, View.call]
      | false =>
        obtain ⟨r, h7, h8⟩ := ok_of_spec (Usize.add_spec (x := running) (y := 1#usize)
          (by scalar_tac))
        refine ⟨(r, w), by simp [kernel.calls.State.start_calls_loop0.body, hn, h5, he, h7],
          by simp only [h8]; scalar_tac, by simp [h6]; omega, ?_, ?_⟩
        · rw [← h3]; simp [View.call, he, h8]; omega
        · rw [← h4]; simp [h6, View.call])
    (s := s) (st := (0#usize, alloc.vec.Vec.new U64)) ⟨by simp, by simp, by simp, by simp⟩
  exact ⟨running, begun, h1, by simpa using h4.1, by simpa using h4.2⟩

theorem start_calls (op : U64) (max : Usize) (f : Small g out 1) :
    Gives past (kernel.calls.State.start_calls g op max out)
      ((View.state past g out).startCalls op.val max.val) := by
  have h1 := f.lists
  have h2 := f.opened
  have h3 := f.starting
  obtain ⟨running, begun, h4, h5, h6⟩ :=
    start_calls_loop0 g.calls.deref (by rw [deref_val]; omega)
  simp only [deref_val] at h5 h6
  have hr : running.val ≤ g.calls.val.length := by
    rw [h5, ← List.length_map View.call]; exact List.countP_le_length
  have hv : alloc.slice.Slice.to_vec core.clone.CloneU64 g.history.open.deref =
      ok g.history.open := by
    obtain ⟨w, hw, he⟩ := ok_of_spec (alloc.slice.Slice.to_vec_spec core.clone.CloneU64
      g.history.open.deref (by simp))
    rw [hw]; congr 1
    exact alloc.vec.Vec.ext_iff.mpr (by rw [← deref_val g.history.open, he]; rfl)
  obtain ⟨⟨v, o, r⟩, h7, h8, h9, h10⟩ := over_vec
    (fun it (st : alloc.vec.Vec kernel.Call × alloc.vec.Vec io.Effect × Usize) =>
      (it, st.1, st.2.1, st.2.2)) (fun st => (st.1, st.2.1))
    (body := fun (it, v, out, running) =>
      kernel.calls.State.start_calls_loop1.body g.history op max begun it v out running)
    (P := fun (v, o, r) l =>
      v.val.length + (History.View.ids l).countP (· ∉ (g.calls.val.map View.call).map (·.id)) <
        Usize.max ∧
      o.val.length + (History.View.ids l).countP (· ∉ (g.calls.val.map View.call).map (·.id)) <
        Usize.max ∧
      r.val ≤ v.val.length ∧
      State.startEach op.val max.val ((g.calls.val.map View.call).map (·.id))
        (History.View.ids l) r.val (View.state past { g with calls := v } o) =
          (View.state past g out).startCalls op.val max.val)
    (by rintro it ⟨v, o, r⟩ hn _; simp [kernel.calls.State.start_calls_loop1.body, hn])
    (by
      rintro it it' ⟨v, o, r⟩ x xs hn ⟨h7, h8, h9, h10⟩
      have hx : x.val ∈ (History.View.history g.history).parked ↔ x ∈ g.history.parked.val :=
        History.Refine.mem_ids
      have hb : x.val ∈ (g.calls.val.map View.call).map (·.id) ↔ x ∈ begun.val := by
        rw [← h6]; exact History.Refine.mem_ids
      simp only [History.Refine.ids_cons, List.countP_cons] at h7 h8
      by_cases hs : (r.val < max.val ∨ r.val = 0) ∧ x ∉ begun.val
      · have hc : decide (x.val ∉ (g.calls.val.map View.call).map (·.id)) = true := by
          rw [decide_eq_true_eq, hb]; exact hs.2
        simp only [hc, ite_true] at h7 h8
        obtain ⟨r', h11, h12⟩ := ok_of_spec (Usize.add_spec (x := r) (y := 1#usize)
          (by scalar_tac))
        obtain ⟨v', h13, h14⟩ := push v ⟨x, false, false, decide (x ∈ g.history.parked.val), false,
          0#usize⟩ (by omega)
        obtain ⟨o', h15, h16, h17⟩ := push_effect (past := past) (out := o) (.StartCall op x)
          (by omega)
        refine ⟨(v', o', r'), ?_,
          by simp only [h14, List.length_append, List.length_singleton]; omega,
          by simp only [h16, List.length_append, List.length_singleton]; omega,
                by simp only [h12, h14, List.length_append, List.length_singleton]; scalar_tac, ?_⟩
        · rcases Classical.em (r.val < max.val) with hm | hm
          · have hm' : r < max := by scalar_tac
            simp [kernel.calls.State.start_calls_loop1.body, hn, hm', History.Refine.has, hs.2,
              rules.History.impl.parked, h11, h13, h15]
          · have hm' : ¬ r < max := by scalar_tac
            have h0 : r = 0#usize := by have := hs.1; scalar_tac
            subst h0
            simp [kernel.calls.State.start_calls_loop1.body, hn, hm', History.Refine.has, hs.2,
              rules.History.impl.parked, h13, h15]
            rw [h11, bind_ok]
        · rw [← h10, History.Refine.ids_cons, State.startEach,
            ite_eq_left ⟨hs.1, by rw [hb]; exact hs.2⟩,
            h17, h12]
          congr 2
          simp [View.state, h14, View.call, hx]
      · refine ⟨(v, o, r), ?_, by omega, by omega, h9, ?_⟩
        · by_cases hm : r < max
          · have : x ∈ begun.val := Classical.byContradiction fun h => hs ⟨.inl (by scalar_tac), h⟩
            simp [kernel.calls.State.start_calls_loop1.body, hn, hm, History.Refine.has, this]
          · by_cases h0 : r = 0#usize
            · have : x ∈ begun.val :=
                Classical.byContradiction fun h => hs ⟨.inr (by scalar_tac), h⟩
              simp [kernel.calls.State.start_calls_loop1.body, hn, hm, h0, History.Refine.has, this]
            · simp [kernel.calls.State.start_calls_loop1.body, hn, hm, h0]
        · rw [← h10, History.Refine.ids_cons, State.startEach, ite_eq_right (by rw [hb]; exact hs)])
    (v := g.history.open) (st := (g.calls, out, running))
    ⟨by unfold unstarted at h3; omega, by unfold unstarted at h3; omega, hr, by
      rw [h5]; rfl⟩
  have h7 : kernel.calls.State.start_calls_loop1 g.history.open g.history g.calls op max out running
      begun = ok (v, o) := h7
  exact ⟨{ g with calls := v }, o, by
    simp [kernel.calls.State.start_calls, h4, rules.History.impl.open, hv, h7], h10.2⟩

theorem start_calls_act {i : Input} (op max : Nat) {s : State}
    (ho : s.op = .dispatch op max) (hh : s.halted = false) (hn : s.history.opened.Nodup) :
    Acts i 0 0 s none (s.startCalls op max) none :=
  State.walk_startEach op max _ _ _ ho hh (fun _ h => h) hn fun _ _ h => h

theorem dispatch (f : Fits past g out none 4) :
    Gives past (kernel.calls.State.dispatch g out) (View.state past g out).dispatch := by
  unfold kernel.calls.State.dispatch State.dispatch
  cases ho : g.op with
  | Dispatch op max =>
    have hop : (View.state past g out).op = .dispatch op.val max.val := by
      simp [View.state, ho, View.op]
    simp only [hop]
    have hh : (do if g.failed then ok true else if g.dropped then ok true else
        if core.option.Option.is_some g.stop then ok true
          else ok (core.option.Option.is_some g.interrupt)) =
        ok (View.state past g out).halted := by
      cases h1 : g.failed <;> cases h2 : g.dropped <;> cases h3 : g.stop <;>
        simp [State.halted, View.state, h1, h2, h3]
    obtain ⟨g1, o1, h1, h2, f1⟩ : ∃ g1 o1,
        (if (View.state past g out).halted then ok (g, out)
          else kernel.calls.State.start_calls g op max out) = ok (g1, o1) ∧
        View.state past g1 o1 = (if (View.state past g out).halted then View.state past g out
          else (View.state past g out).startCalls op.val max.val) ∧ Small g1 o1 4 := by
      cases hb : (View.state past g out).halted with
      | true => exact ⟨g, out, rfl, rfl, f.small⟩
      | false =>
        obtain ⟨g1, o1, h1, h2⟩ := start_calls (past := past) op max (f.small.le (by omega))
        obtain ⟨ps, hl, f⟩ := f
        have f1 := f.free (start_calls_act (i := .deliver) _ _ hop hb f.good.distinct)
        refine ⟨g1, o1, h1, h2, Fits.small (past := past) (h := none) ⟨ps, ?_, ?_⟩⟩
        · obtain ⟨calls, log, e⟩ := State.startEach_eq op.val max.val
            ((View.state past g out).calls.map (·.id)) (View.state past g out).history.opened
            ((View.state past g out).calls.countP (!·.ended)) (View.state past g out)
          have := congrArg (·.pending.length) (h2.trans e)
          simp only [state_pending, List.length_map] at this
          omega
        · rw [h2]
          exact State.startEach_pending _ _ _ _ _ _ ps ▸ f1
    simp only [← h2]
    simp only [hh, h1, bind_ok]
    have hc : (View.state past g1 o1).calls = [] ↔ g1.calls.val = [] := by simp [View.state]
    by_cases hc' : g1.calls.val = []
    · simp only [History.Refine.is_empty, hc', hc.mpr hc', decide_true, ite_true, bind_ok]
      unfold State.endDispatch
      cases h3 : g1.failed with
      | true =>
        simpa [h3, hc', View.reply, View.error] using end_op (past := past) op (.Err .Journal)
            (f1.le (by omega))
      | false =>
        cases h4 : g1.stop with
        | some cause =>
          simpa [h3, h4, hc', View.reply, View.error, View.outcome] using
            answer_open (past := past) op (.Err (.Stopped cause)) (f1.le (by omega))
        | none =>
          cases h5 : g1.dropped with
          | true =>
            simpa [h3, h4, h5, hc', View.reply, View.error, View.outcome] using
              answer_open (past := past) op (.Err .Dropped) (f1.le (by omega))
          | false =>
            cases h6 : g1.interrupt with
            | some x =>
              simpa [h3, h4, h5, h6, hc', View.reply, View.error, View.outcome] using
                  (report (past := past) op false f1).gives
            | none =>
              simpa [h3, h4, h5, h6, hc', View.reply, View.error, View.outcome] using
                end_op (past := past) op (.Ok .Completed) (f1.le (by omega))
    · exact ⟨g1, o1, by simp [hc'], by simp [hc, hc']⟩
  | _ => exact ⟨g, out, rfl, by simp [View.state, ho, View.op]⟩

end Machine.Refine
