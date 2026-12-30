import Machine.Refine.Inbox
import Machine.Refine.Ops

/-!
# Dropping an operation
-/

open Aeneas Aeneas.Std Result ControlFlow
open harness_kernel

namespace Machine.Refine

open History.Loops

variable {past : List Event} {g : kernel.State} {out : alloc.vec.Vec io.Effect}

/-- What `drop_waiting` keeps of the waits. -/
theorem kept_waits (waits : Slice kernel.Wait) (op : U64) : ∃ found v,
    kernel.ops.State.drop_waiting_loop0 ⟨waits, 0⟩ op false (alloc.vec.Vec.new kernel.Wait) =
        ok (found, v) ∧ v.val.length ≤ waits.val.length ∧
      found = (waits.val.map View.wait).any (·.op = op.val) ∧
      v.val.map View.wait = (waits.val.map View.wait).filter (·.op ≠ op.val) := by
  obtain ⟨⟨found, v⟩, h1, h2, h3, h4⟩ := over_slice
    (fun it (st : Bool × alloc.vec.Vec kernel.Wait) => (it, st.1, st.2)) id
    (body := fun (it, found, v) => kernel.ops.State.drop_waiting_loop0.body op it found v)
    (P := fun st l => st.2.val.length + l.length ≤ waits.val.length ∧
      (st.1 || (l.map View.wait).any (·.op = op.val)) =
        (waits.val.map View.wait).any (·.op = op.val) ∧
      st.2.val.map View.wait ++ (l.map View.wait).filter (·.op ≠ op.val) =
        (waits.val.map View.wait).filter (·.op ≠ op.val))
    (by intro it st hn _; simp [kernel.ops.State.drop_waiting_loop0.body, hn])
    (by
      rintro it it' ⟨found, v⟩ x xs hn ⟨h1, h2, h3⟩
      simp only [List.length_cons] at h1
      have := waits.property
      obtain ⟨v', h4, h5⟩ := push v x (by omega)
      by_cases hx : x.op = op
      · have hx' : (View.wait x).op = op.val := by rw [← hx]; rfl
        refine ⟨(true, v), by simp [kernel.ops.State.drop_waiting_loop0.body, hn, hx],
          by dsimp only; omega, ?_, ?_⟩
        · rw [← h2]; simp [hx']
        · rw [← h3]; simp [hx']
      · have hx' : ¬ (View.wait x).op = op.val := fun h => hx (UScalar.eq_of_val_eq h)
        refine ⟨(found, v'), by simp [kernel.ops.State.drop_waiting_loop0.body, hn, hx, h4],
          by simp [h5]; omega, ?_, ?_⟩
        · rw [← h2]; simp [hx']
        · rw [← h3]; simp [hx', h5])
    (s := waits) (st := (false, alloc.vec.Vec.new kernel.Wait)) ⟨by simp, by simp, by simp⟩
  exact ⟨found, v, h1, by simpa using h2, by simpa using h3, by simpa using h4⟩

/-- What `dropWaiting` makes of the operations that wait for their turn. -/
def dropped (op : Nat) (ps : List Pending) : List Pending :=
  (ps.map fun p => if p.op = op then { p with dropped := true } else p).filter
    fun p => !p.dropped || State.isDispatch p.request

theorem kept_pending (pending : alloc.vec.Vec kernel.Pending) (op : U64) (found : Bool) :
    ∃ found' v, kernel.ops.State.drop_waiting_loop1 pending op found
        (alloc.vec.Vec.new kernel.Pending) = ok (found', v) ∧
      v.val.length ≤ pending.val.length ∧
      found' = (found || (pending.val.map View.pending).any fun p => p.op = op.val ∧ ¬ p.dropped) ∧
      v.val.map View.pending = dropped op.val (pending.val.map View.pending) := by
  obtain ⟨⟨found, v⟩, h1, h2, h3, h4⟩ := over_vec
    (fun it (st : Bool × alloc.vec.Vec kernel.Pending) => (it, st.1, st.2)) id
    (body := fun (it, found, v) => kernel.ops.State.drop_waiting_loop1.body op it found v)
    (P := fun st l => st.2.val.length + l.length ≤ pending.val.length ∧
      (st.1 || (l.map View.pending).any fun p => p.op = op.val ∧ ¬ p.dropped) =
        (found || (pending.val.map View.pending).any fun p => p.op = op.val ∧ ¬ p.dropped) ∧
      st.2.val.map View.pending ++ dropped op.val (l.map View.pending) =
        dropped op.val (pending.val.map View.pending))
    (by intro it st hn _; simp [kernel.ops.State.drop_waiting_loop1.body, hn])
    (by
      rintro it it' ⟨found, v⟩ ⟨xop, request, gone⟩ xs hn ⟨h1, h2, h3⟩
      simp only [List.length_cons] at h1
      have := pending.property
      have hp := fun x => push v x (by omega : v.val.length < Usize.max)
      unfold dropped at h3 ⊢
      by_cases hx : xop = op
      · subst hx
        obtain ⟨v', h4, h5⟩ := hp ⟨xop, request, true⟩
        cases request <;> cases gone <;>
          simp [View.pending, State.isDispatch] at h2 h3 <;>
          simp [kernel.ops.State.drop_waiting_loop1.body, hn, h4, h5, View.pending] <;>
          exact ⟨by omega, h2, h3⟩
      · have hx' : ¬ xop.val = op.val := fun h => hx (UScalar.eq_of_val_eq h)
        obtain ⟨v', h4, h5⟩ := hp ⟨xop, request, gone⟩
        cases request <;> cases gone <;>
          simp [View.pending, State.isDispatch, hx'] at h2 h3 <;>
          simp [kernel.ops.State.drop_waiting_loop1.body, hn, h4, h5, hx, View.pending] <;>
          exact ⟨by omega, h2, h3⟩)
    (v := pending) (st := (found, alloc.vec.Vec.new kernel.Pending)) ⟨by simp, by simp, by simp⟩
  exact ⟨found, v, h1, by simpa using h2, by simpa using h3, by simpa [dropped] using h4⟩

theorem drop_waiting (op : U64) : ∃ b g', kernel.ops.State.drop_waiting g op = ok (b, g') ∧
    (View.state past g out).dropWaiting op.val = (b, View.state past g' out) ∧
    ∀ n, Small g out n → Small g' out n := by
  obtain ⟨o, v, h1, h2, h3⟩ := remove_sample (past := past) (g := g) (out := out) op
  unfold kernel.ops.State.drop_waiting State.dropWaiting
  rw [h3]
  have s1 := fun n (f : Small g out n) => f.samples h2
  generalize { g with samples := v } = g1 at *
  cases o with
  | some x => exact ⟨true, g1, by simp [h1], by simp, s1⟩
  | none =>
    by_cases ht : op ∈ g1.telling.val
    · obtain ⟨w, h4, h5⟩ := History.Refine.without g1.telling.deref op
      refine ⟨true, { g1 with telling := w }, by simp [h1, History.Refine.has, ht, h4], ?_, ?_⟩
      · simp [History.Refine.mem_ids.mpr ht, View.state, h5, ← History.Refine.ids_without]
      · intro n f
        have := s1 n f
        have h6 := List.length_filter_le (fun x => decide (x ≠ op)) g1.telling.val
        exact ⟨by have := this.lists; rw [h5]; simp at h6 ⊢; omega, this.opened, this.starting⟩
    · obtain ⟨b1, w, h4, h5, h6, h7⟩ := kept_waits g1.waits.deref op
      obtain ⟨b2, p, h8, h9, h10, h11⟩ := kept_pending g1.pending op b1
      refine ⟨b2, { g1 with waits := w, pending := p }, ?_, ?_, ?_⟩
      · simp [h1, History.Refine.has, ht, h4, kernel.drain, core.mem.replace, h8]
      · have : ¬ op.val ∈ (View.state past g1 out).telling := fun h =>
            ht (History.Refine.mem_ids.mp h)
        simp only [Option.isSome_none, Bool.false_eq_true, ite_false, this]
        rw [h10, h6]
        simp [View.state, h7, h11, dropped]
      · intro n f
        have := s1 n f
        exact ⟨by have := this.lists; simp at h5 h9 ⊢; omega, this.opened, this.starting⟩

theorem abandon (op : U64) : kernel.ops.State.abandon g op =
      ok { g with op := .Dispatch op 0#usize, dropped := true, landed := none } ∧
    View.state past { g with op := .Dispatch op 0#usize, dropped := true, landed := none } out =
      (View.state past g out).abandon op.val := ⟨rfl, rfl⟩

/-- The last wait for input takes the rest with it. -/
theorem wake_if_none_waits (g : kernel.State) (out) :
    ∃ g', kernel.inbox.State.wake_if_none_waits g = ok g' ∧
      View.state past g' out = (View.state past g out).wakeIfNoneWaits ∧
      ∀ n, Small g out n → Small g' out n := by
  unfold kernel.inbox.State.wake_if_none_waits State.wakeIfNoneWaits
  rw [waits_for_input (past := past) g out]
  by_cases h1 : g.roused.val = [] ∧ ¬ (View.state past g out).waitsForInput = true
  · refine ⟨{ g with resting := false, roused := alloc.vec.Vec.new U64 }, ?_, ?_, ?_⟩
    · simp [h1.1, h1.2, kernel.inbox.State.wake]
    · rw [ite_eq_left (by simpa [History.View.ids] using h1)]
      simp [View.state, State.wake]
    · intro n f
      exact ⟨by have := f.lists; simp; omega, f.opened, f.starting⟩
  · refine ⟨g, ?_, ?_, fun n f => f⟩
    · by_cases h2 : g.roused.val = []
      · simp [h2, show (View.state past g out).waitsForInput = true from
          Classical.byContradiction fun h => h1 ⟨h2, h⟩]
      · simp [h2]
    · rw [ite_eq_right (by simpa [History.View.ids] using h1)]

theorem drop_op (op : U64) (f : Small g out 1) :
    Gives past (kernel.ops.State.drop_op g op out) ((View.state past g out).dropOp op.val) := by
  obtain ⟨b, g1, h1, h2, h3⟩ := drop_waiting (past := past) (g := g) (out := out) op
  have f1 := h3 1 f
  unfold kernel.ops.State.drop_op State.dropOp
  rw [h2]
  simp only [h1, bind_ok]
  have ended := end_op (past := past) op (.Err .Dropped) f1
  cases b with
  | true =>
    obtain ⟨w, h4, -, h5⟩ := tell (past := past) (out := out) op (.Err .Dropped)
      (by have := f1.lists; omega)
    obtain ⟨g3, h6, h7, -⟩ := wake_if_none_waits (past := past) g1 w
    exact ⟨g3, w, by simp [h4, h6], by simp only [ite_true]; rw [h7, h5]; rfl⟩
  | false =>
    by_cases hr : op ∈ g1.roused.val
    · obtain ⟨v, h4, h5⟩ := History.Refine.without g1.roused.deref op
      obtain ⟨g3, h6, h7, -⟩ := wake_if_none_waits (past := past) { g1 with roused := v } out
      refine ⟨g3, out, by simp [History.Refine.has, hr, h4, h6], ?_⟩
      rw [h7]
      simp [History.Refine.mem_ids.mpr hr, View.state, h5, ← History.Refine.ids_without]
    have hr' : ¬ op.val ∈ (View.state past g1 out).roused := fun h =>
      hr (History.Refine.mem_ids.mp h)
    have hh : ids.has g1.roused.deref op = ok false := by simp [History.Refine.has, hr]
    simp only [Bool.false_eq_true, ite_false, hr', hh, bind_ok]
    have eq : ∀ running : U64, running.val = op.val ↔ running = op :=
      fun running => ⟨UScalar.eq_of_val_eq, congrArg UScalar.val⟩
    cases ho : g1.op with
    | None =>
      by_cases hl : g1.landed = some op
      · exact ⟨_, out, by simp [hh, ho, hl, abandon (past := past) (out := out)]; rfl,
          by simp [hh, ho, hl, State.abandon, View.state]⟩
      · have : ¬ g1.landed.map (·.val) = some op.val := by
          cases hv : g1.landed with
          | none => simp
          | some l => simpa [hv, eq] using hl
        refine ⟨g1, out, ?_, by simp [hh, ho, this]⟩
        cases hv : g1.landed with
        | none =>
          have : { g1 with op := .None, landed := none } = g1 := by cases g1; simp_all
          simp [hh, ho, hv, this]
        | some l =>
          have h4 : { g1 with op := .None, landed := some l } = g1 := by cases g1; simp_all
          have : ¬ l = op := by simpa [hv] using hl
          simp [hh, ho, hv, h4, this]
    | Context running cut =>
      by_cases hr : running = op
      · simpa [hh, ho, hr] using ended
      · exact ⟨g1, out, by simp [hh, ho, hr], by simp [hh, ho, eq, hr]⟩
    | Call running cut =>
      by_cases hr : running = op
      · simpa [hh, ho, hr] using ended
      · exact ⟨g1, out, by simp [hh, ho, hr], by simp [hh, ho, eq, hr]⟩
    | Dispatch running max =>
      by_cases hr : running = op
      · cases hd : g1.dropped with
        | true => exact ⟨g1, out, by simp [hh, ho, hr, hd], by simp [hh, ho, hr, hd]⟩
        | false =>
          obtain ⟨w, h4, h5, h6⟩ := tell (past := past) (out := out) op (.Err .Dropped)
            (by have := f1.lists; omega)
          have := abort_calls (past := past) (g := { g1 with dropped := true }) (out := w)
            .Cancelled (by have := f1.lists; simp [h5]; omega)
          rw [h6] at this
          simp [hh, ho, hr, hd, h4] at this ⊢
          exact this
      · exact ⟨g1, out, by simp [hh, ho, hr], by simp [hh, ho, eq, hr]⟩
    | Writing running =>
      by_cases hr : running = op
      · cases hd : g1.dropped with
        | true => exact ⟨g1, out, by simp [hh, ho, hr, hd], by simp [hh, ho, hr, hd]⟩
        | false =>
          obtain ⟨w, h4, h5, h6⟩ := tell (past := past) (out := out) op (.Err .Dropped)
            (by have := f1.lists; omega)
          exact ⟨{ g1 with dropped := true }, w, by simp [hh, ho, hr, hd, h4],
            by rw [h6]; simp [hh, ho, hr, hd, View.state]⟩
      · exact ⟨g1, out, by simp [hh, ho, hr], by simp [hh, ho, eq, hr]⟩
    | Reporting x => exact ⟨g1, out, by simp [hh, ho], by simp [ho]⟩

end Machine.Refine
