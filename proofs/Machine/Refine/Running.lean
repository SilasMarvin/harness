import Machine.Refine.Base

/-!
# The calls that run

What `calls.rs` does to one call of the dispatch in progress.
-/

open Aeneas Aeneas.Std Result ControlFlow
open harness_kernel

namespace Machine.Refine

open History (Msg St)
open History.Loops

attribute [-simp] UScalar.neq_to_neq_val

variable {past : List Event} {g : kernel.State} {out : alloc.vec.Vec io.Effect}
  {h : Option Held} {n : Nat}

/-! ### Getting at a call by its index -/

theorem index_split {T : Type} {v : alloc.vec.Vec T} {i : Usize} {a b : List T} {x : T}
    (hv : v.val = a ++ x :: b) (hi : i.val = a.length) : v.index_usize i = ok x := by
  have : Inhabited T := ⟨x⟩
  obtain ⟨y, h1, h2⟩ := ok_of_spec (alloc.vec.Vec.index_usize_spec v i (by
    simp [alloc.vec.Vec.length, hv, hi]))
  rw [h1, h2]
  simp [hv, hi]

theorem index_mut_split {T : Type} {v : alloc.vec.Vec T} {i : Usize} {a b : List T} {x : T}
    (hv : v.val = a ++ x :: b) (hi : i.val = a.length) :
    v.index_mut_usize i = ok (x, v.set i) := by
  obtain ⟨⟨y, f⟩, h1, h2⟩ := ok_of_spec (alloc.vec.Vec.index_mut_usize_spec v i (by
    simp [alloc.vec.Vec.length, hv, hi]))
  have h2 : y = _ ∧ f = _ := h2
  rw [h1, h2.1, h2.2]
  simp [hv, hi]

theorem set_split {T : Type} {v : alloc.vec.Vec T} {i : Usize} {a b : List T} {x : T} (y : T)
    (hv : v.val = a ++ x :: b) (hi : i.val = a.length) : (v.set i y).val = a ++ y :: b := by
  simp [hv, hi]

/-- Where a call is in the list, and what the model's search gives. -/
def At (g : kernel.State) (i : Usize) (before : List kernel.Call) (c : kernel.Call)
    (after : List kernel.Call) : Prop := g.calls.val = before ++ c :: after ∧ i.val = before.length

theorem running_loop (v : alloc.vec.Vec kernel.Call) (id : U64) :
    ∃ o, kernel.calls.State.running_call_loop v id 0#usize = ok o ∧
      match o with
      | none => State.splitCall (fun c => c.id = id.val ∧ ¬ c.ended) (v.val.map View.call) = none
      | some i => ∃ before c after, v.val = before ++ c :: after ∧ i.val = before.length ∧
          c.id = id ∧
          State.splitCall (fun c => c.id = id.val ∧ ¬ c.ended) (v.val.map View.call) =
            some (before.map View.call, View.call c, after.map View.call) := by
  have key : ∀ (rest before : List kernel.Call) (i : Usize), v.val = before ++ rest →
      i.val = before.length →
      ∃ o, loop (fun i => kernel.calls.State.running_call_loop.body v id i) i = ok o ∧
        match o with
        | none => State.splitCall (fun c => c.id = id.val ∧ ¬ c.ended) (rest.map View.call) = none
        | some i => ∃ b c after, v.val = before ++ b ++ c :: after ∧ i.val = (before ++ b).length ∧
            c.id = id ∧
            State.splitCall (fun c => c.id = id.val ∧ ¬ c.ended) (rest.map View.call) =
              some (b.map View.call, View.call c, after.map View.call) := by
    intro rest
    induction rest with
    | nil =>
      intro before i hv hi
      refine ⟨none, loop_done ?_, rfl⟩
      have : ¬ i < v.len := by
        have : v.val.length = before.length := by simp [hv]
        scalar_tac
      simp [kernel.calls.State.running_call_loop.body, this]
    | cons c cs ih =>
      intro before i hv hi
      have hlt : i < v.len := by
        have : v.val.length = before.length + cs.length + 1 := by simp [hv]; omega
        scalar_tac
      have hc : (View.call c).id = id.val ↔ c.id = id :=
        ⟨UScalar.eq_of_val_eq, fun h => h ▸ rfl⟩
      by_cases hp : c.id = id ∧ c.ended = false
      · refine ⟨some i, loop_done ?_, [], c, cs, by simpa using hv, by simpa using hi, hp.1, ?_⟩
        · simp [kernel.calls.State.running_call_loop.body, hlt, index_split hv hi, hp.1, hp.2]
        · have : (View.call c).ended = false := hp.2
          simp [State.splitCall, hc.mpr hp.1, this]
      · obtain ⟨j, hj, hj'⟩ := ok_of_spec (Usize.add_spec (x := i) (y := 1#usize)
          (by scalar_tac))
        have hstep : kernel.calls.State.running_call_loop.body v id i = ok (cont j) := by
          by_cases h1 : c.id = id
          · have h2 : c.ended = true := by simpa [h1] using hp
            simp [kernel.calls.State.running_call_loop.body, hlt, index_split hv hi, h1, h2, hj]
          · simp [kernel.calls.State.running_call_loop.body, hlt, index_split hv hi, h1, hj]
        obtain ⟨o, h3, h4⟩ := ih (before ++ [c]) j (by simp [hv]) (by simp [hj', hi])
        have hp' : decide ((View.call c).id = id.val ∧ ¬ (View.call c).ended = true) = false := by
          simp only [hc, decide_eq_false_iff_not]
          exact fun h => hp ⟨h.1, by simpa [View.call] using h.2⟩
        refine ⟨o, (loop_cont hstep).trans h3, ?_⟩
        cases o with
        | none => simp only [List.map_cons, State.splitCall, hp']; simpa using h4
        | some k =>
          obtain ⟨b, d, after, h5, h6, h7, h8⟩ := h4
          refine ⟨c :: b, d, after, by simpa using h5, by simpa using h6, h7, ?_⟩
          simp only [List.map_cons, State.splitCall, hp', h8]
          simp
  obtain ⟨o, h1, h2⟩ := key v.val [] 0#usize rfl rfl
  exact ⟨o, h1, by cases o <;> simpa using h2⟩

theorem running_call (dispatch id : U64) : ∃ o,
    kernel.calls.State.running_call g dispatch id = ok o ∧
      match o with
      | none => (View.state past g out).runningCall dispatch.val id.val = none
      | some i => ∃ before c after, At g i before c after ∧ c.id = id ∧
          (View.state past g out).runningCall dispatch.val id.val =
            some (before.map View.call, View.call c, after.map View.call) := by
  obtain ⟨o, h1, h2⟩ := running_loop g.calls id
  unfold kernel.calls.State.running_call State.runningCall
  cases ho : g.op with
  | Dispatch op max =>
    by_cases hd : op = dispatch
    · refine ⟨o, by simp [hd, h1], ?_⟩
      cases o with
      | none => simpa [ho, View.op, hd] using h2
      | some i =>
        obtain ⟨b, c, a, h3, h4, h5, h6⟩ := h2
        exact ⟨b, c, a, ⟨h3, h4⟩, h5, by simpa [ho, View.op, hd] using h6⟩
    · have : op.val ≠ dispatch.val := fun h => hd (UScalar.eq_of_val_eq h)
      exact ⟨none, by simp [hd], by simp [ho, View.op, this]⟩
  | _ => exact ⟨none, by simp, by simp [ho, View.op]⟩

/-! ### Ending and forgetting calls -/

theorem forget_calls (f : g.calls.val.length ≤ Usize.max) :
    GivesState past out (kernel.calls.State.forget_calls g)
      (View.state past g out).forgetCalls := by
  obtain ⟨w, h2, h3, h4⟩ := over_slice (fun it w => (it, w)) id
    (body := fun (it, w) => kernel.calls.State.forget_calls_loop.body it w)
    (P := fun w l => w.val.length + l.length ≤ g.calls.val.length ∧
      w.val.map View.call ++ (l.map View.call).filter (fun c => !c.ended || decide (c.writes > 0)) =
        (g.calls.val.map View.call).filter fun c => !c.ended || decide (c.writes > 0))
    (by intro it w hn _; simp [kernel.calls.State.forget_calls_loop.body, hn])
    (by
      intro it it' w x xs hn ⟨h1, h2⟩
      simp only [List.length_cons] at h1
      obtain ⟨w', h3, h4⟩ := push w x (by omega)
      have hw : x.writes > 0#usize ↔ x.writes.val > 0 := by constructor <;> intro <;> scalar_tac
      by_cases hk : x.ended = true ∧ ¬ x.writes.val > 0
      · refine ⟨w, by simp [kernel.calls.State.forget_calls_loop.body, hn, hk.1, hw, hk.2],
          by omega, ?_⟩
        have : (!(View.call x).ended || decide ((View.call x).writes > 0)) = false := by
          simp only [View.call, hk.1, hk.2]; rfl
        rw [← h2, List.map_cons, List.filter_cons, this]
        simp
      · refine ⟨w', ?_, by simp [h4]; omega, ?_⟩
        · cases he : x.ended with
          | false => simp [kernel.calls.State.forget_calls_loop.body, hn, he, h3]
          | true =>
            have : x.writes.val > 0 := by simp [he] at hk; omega
            simp [kernel.calls.State.forget_calls_loop.body, hn, he, this, h3]
        · rw [← h2]
          have : (!(View.call x).ended || decide ((View.call x).writes > 0)) = true := by
            simp only [View.call]
            cases he : x.ended <;> simp [he] at hk ⊢
            omega
          rw [List.map_cons, List.filter_cons, this]
          simp [h4])
    (s := g.calls.deref) (st := alloc.vec.Vec.new kernel.Call) ⟨by simp, by simp⟩
  have h2 : kernel.calls.State.forget_calls_loop ⟨g.calls.deref, 0⟩ (alloc.vec.Vec.new kernel.Call)
      =
    ok w := h2
  refine ⟨{ g with calls := w }, by simp [kernel.calls.State.forget_calls, h2], ?_⟩
  simp only [List.map_nil, List.filter_nil, List.append_nil] at h4
  simp [View.state, State.forgetCalls, h4]

theorem wrote_for_call (id : U64) (f : Small g out n) :
    GivesState past out (kernel.calls.State.wrote_for_call g id)
      ((View.state past g out).wroteForCall id.val) := by
  have h1 := f.lists
  obtain ⟨w, h2, h3, h4, h5⟩ := over_slice (fun it w => (it, w)) _root_.id
    (body := fun (it, w) => kernel.calls.State.wrote_for_call_loop.body id it w)
    (P := fun w l => w.val.length + l.length = g.calls.val.length ∧
      (w.val.map (·.writes.val)).sum + (l.map (·.writes.val)).sum ≤
        (g.calls.val.map (·.writes.val)).sum ∧
      w.val.map View.call ++ (l.map View.call).map
          (fun c => if c.id = id.val then { c with writes := c.writes - 1 } else c) =
        (g.calls.val.map View.call).map
          fun c => if c.id = id.val then { c with writes := c.writes - 1 } else c)
    (by intro it w hn _; simp [kernel.calls.State.wrote_for_call_loop.body, hn])
    (by
      intro it it' w x xs hn ⟨h1, h2, h3⟩
      simp only [List.length_cons, List.map_cons, List.sum_cons] at h1 h2
      have hc : (View.call x).id = id.val ↔ x.id = id := ⟨UScalar.eq_of_val_eq, fun h => h ▸ rfl⟩
      obtain ⟨m, h4, h5⟩ : ∃ m : Usize, (if x.id = id then
          (if x.writes > 0#usize then x.writes - 1#usize else ok x.writes) else ok x.writes) =
          ok m ∧ m.val = if x.id = id then x.writes.val - 1 else x.writes.val := by
        by_cases hi : x.id = id
        · by_cases hw : x.writes > 0#usize
          · obtain ⟨m, h4, h5⟩ := ok_of_spec (Usize.sub_spec (x := x.writes) (y := 1#usize)
              (by scalar_tac))
            exact ⟨m, by simp [hi, hw, h4], by simp only [hi, ite_true]; scalar_tac⟩
          · exact ⟨x.writes, by simp [hi, hw], by simp only [hi, ite_true]; scalar_tac⟩
        · exact ⟨x.writes, by simp [hi], by simp [hi]⟩
      obtain ⟨w', h6, h7⟩ := push w { x with writes := m } (by omega)
      refine ⟨w', ?_, by simp [h7]; omega, ?_, ?_⟩
      · by_cases hi : x.id = id
        · subst hi
          simp at h4
          simp [kernel.calls.State.wrote_for_call_loop.body, hn, h4, h6]
        · simp only [hi, ite_false, ok.injEq] at h4
          simp [kernel.calls.State.wrote_for_call_loop.body, hn, hi, h4, h6]
      · have : m.val ≤ x.writes.val := by rw [h5]; split <;> omega
        simp [h7]; omega
      · rw [← h3]
        by_cases hi : x.id = id
        · simp [h7, hc.mpr hi]
          simp [View.call, h5, hi]
        · have : ¬ (View.call x).id = id.val := fun h => hi (hc.mp h)
          simp [h7, this]
          simp [View.call, h5, hi])
    (s := g.calls.deref) (st := alloc.vec.Vec.new kernel.Call) ⟨by simp, by simp, by simp⟩
  have h2 : kernel.calls.State.wrote_for_call_loop ⟨g.calls.deref, 0⟩ id
    (alloc.vec.Vec.new kernel.Call) = ok w := h2
  simp only [List.length_nil, List.map_nil, List.sum_nil, List.append_nil, Nat.add_zero] at h3 h4 h5
  obtain ⟨g', h6, h7⟩ := forget_calls (past := past) (g := { g with calls := w }) (out := out)
    (by simp only [h3]; omega)
  refine ⟨g', by simp [kernel.calls.State.wrote_for_call, h2, h6], ?_⟩
  rw [h7]
  simp [View.state, State.wroteForCall, h5]

theorem write_for_call {i : Usize} {before after : List kernel.Call} {c : kernel.Call}
    (hat : At g i before c after) (item : io.Item) (tell : Option U64) (f : Small g out 1) :
    GivesState past out (kernel.calls.State.write_for_call g i item tell)
      (({ View.state past g out with
          calls := before.map View.call ++
            { View.call c with writes := c.writes.val + 1 } :: after.map View.call } :
                State).enqueue
        [View.item item] (.call c.id.val (tell.map (·.val)))) := by
  have h1 := f.lists
  have hw : c.writes.val + 1 ≤ Usize.max := by simp [hat.1] at h1; omega
  obtain ⟨m, h2, h3⟩ := ok_of_spec (Usize.add_spec (x := c.writes) (y := 1#usize)
    (by scalar_tac))
  obtain ⟨v, h4, h5⟩ := one item
  have hs := set_split { c with writes := m } hat.1 hat.2
  obtain ⟨g', h6, h7⟩ := enqueue (past := past) (out := out)
    (g := { g with calls := g.calls.set i { c with writes := m } }) v (.Call c.id tell)
    (by simp; omega)
  refine ⟨g', ?_, ?_⟩
  · simp [kernel.calls.State.write_for_call, index_mut_split hat.1 hat.2, h2,
      alloc.vec.Vec.index_slice_index, index_split hs hat.2, h4, h6]
  · rw [h7]
    simp only [View.state, State.enqueue, hs, View.items, h5, View.next]
    simp [View.call, h3]

/-! ### What a driver says of a call -/

theorem Small.recall {calls : alloc.vec.Vec kernel.Call} (f : Small g out n)
    (h1 : calls.val.map (·.id) = g.calls.val.map (·.id))
    (h2 : calls.val.map (·.writes) = g.calls.val.map (·.writes)) :
    Small { g with calls } out n := by
  have h3 : calls.val.length = g.calls.val.length := by simpa using congrArg List.length h1
  have h4 : (calls.val.map (·.writes.val)).sum = (g.calls.val.map (·.writes.val)).sum := by
    have := congrArg (fun l => (l.map UScalar.val).sum) h2
    simp only [List.map_map] at this
    exact this
  have h5 : (calls.val.map View.call).map (·.id) = (g.calls.val.map View.call).map (·.id) := by
    have := congrArg (·.map UScalar.val) h1
    simp only [List.map_map] at this ⊢
    exact this
  exact ⟨by simp only [h3, h4]; exact f.lists, f.opened,
    by simp only [h3, unstarted_same _ h5]; exact f.starting⟩

theorem call_ended (dispatch id : U64) (how : io.CallEnd) (f : Small g out 1) :
    GivesState past out (kernel.calls.State.call_ended g dispatch id how)
      ((View.state past g out).callEnded dispatch.val id.val (View.callEnd how)) := by
  obtain ⟨o, h1, h2⟩ := running_call (past := past) (g := g) (out := out) dispatch id
  unfold kernel.calls.State.call_ended State.callEnded
  cases o with
  | none => exact ⟨g, by simp [h1], by rw [h2]⟩
  | some i =>
    obtain ⟨before, c, after, hat, rfl, h3⟩ := h2
    have hl := f.lists
    have hs := set_split { c with ended := true } hat.1 hat.2
    have hlen : ∀ g' : kernel.State, (View.state past g' out).calls.length = g.calls.val.length →
        g'.calls.val.length ≤ Usize.max := fun g' h => by
      simp only [state_calls, List.length_map] at h; omega
    have quiet : GivesState past out
        (kernel.calls.State.forget_calls
          { g with calls := g.calls.set i { c with ended := true } })
        (({ View.state past g out with calls := before.map View.call ++
          { View.call c with ended := true } :: after.map View.call } : State).forgetCalls) := by
      obtain ⟨g', h4, h5⟩ := forget_calls (past := past) (out := out)
        (g := { g with calls := g.calls.set i { c with ended := true } }) (by simp)
      refine ⟨g', h4, ?_⟩
      rw [h5]
      simp only [View.state, hs]
      simp [View.call]
    have written : ∀ source, GivesState past out (do
        let v1 ← kernel.one c.id
        let e ← kernel.results v1
        let self1 ← kernel.calls.State.write_for_call
          { g with calls := g.calls.set i { c with ended := true } } i { entry := e, source } none
        kernel.calls.State.forget_calls self1)
        ((({ View.state past g out with calls := before.map View.call ++ ({ View.call c with
          ended := true, writes := (View.call c).writes + 1 } :: after.map View.call) } :
              State).enqueue [⟨results [c.id.val], View.source source⟩]
              (.call c.id.val none)).forgetCalls) := by
      intro source
      obtain ⟨v, e, h4, h5, h6⟩ := results_item c.id source
      obtain ⟨g1, h7, h8⟩ := write_for_call (past := past) (out := out)
        (g := { g with calls := g.calls.set i { c with ended := true } }) ⟨hs, hat.2⟩
        ⟨e, source⟩ none (f.recall (by rw [hs, hat.1]; simp) (by rw [hs, hat.1]; simp))
      obtain ⟨g2, h9, h10⟩ := forget_calls (past := past) (out := out) (g := g1) (hlen g1 (by
        rw [h8, hat.1]; simp [State.enqueue]))
      refine ⟨g2, by simp [h4, h5, h7, h9], ?_⟩
      rw [h10, h8, h6]
      simp only [View.state, View.call, Option.map_none]
    have hc : (View.call c).cut = c.cut ∧ (View.call c).parked = c.parked ∧
      (View.call c).id = c.id.val := ⟨rfl, rfl, rfl⟩
    simp only [h1, bind_ok, h3, alloc.vec.Vec.index_slice_index,
      alloc.vec.Vec.index_mut_slice_index, index_split hat.1 hat.2,
      index_mut_split hat.1 hat.2, State.callSource, hc]
    cases h4 : c.cut <;> cases h5 : c.parked <;> cases how <;> cases h6 : g.failed <;>
      rcases h7 : g.stop with _ | _ | _ | _ <;>
      simp only [h4, h5, h6, h7, state_failed, state_stop] <;>
      first
        | simpa [hc, h4, h5, h6, h7] using quiet
        | simpa [hc, h4, h5, h6, h7] using written .Cancelled
        | simpa [hc, h4, h5, h6, h7] using written (.Returned dispatch c.id)

theorem park (op dispatch id : U64) (f : Small g out 1) :
    Gives past (kernel.calls.State.park g op dispatch id out)
      ((View.state past g out).park op.val dispatch.val id.val) := by
  have hl := f.lists
  have told : ∀ r, Gives past (do let out1 ← kernel.tell out op r; ok (g, out1))
      ((View.state past g out).tell op.val (View.reply r)) := fun r => by
    obtain ⟨w, h1, -, h2⟩ := tell (past := past) (out := out) op r (by omega)
    exact ⟨g, w, by simp [h1], h2 g⟩
  unfold kernel.calls.State.park State.park
  cases hk : g.keep_parked with
  | false => simpa [hk] using told (.Err .NotKept)
  | true =>
    obtain ⟨o, h1, h2⟩ := running_call (past := past) (g := g) (out := out) dispatch id
    cases o with
    | none => simpa [h1, h2, hk] using told (.Err .CallOver)
    | some i =>
      obtain ⟨before, c, after, hat, rfl, h3⟩ := h2
      have hc : (View.call c).cut = c.cut ∧ (View.call c).waiting = c.waiting ∧
        (View.call c).parked = c.parked := ⟨rfl, rfl, rfl⟩
      simp only [h1, bind_ok, h3, state_keepParked, hk, not_true, ite_false, ite_true, hc,
        alloc.vec.Vec.index_slice_index, index_split hat.1 hat.2]
      cases h4 : c.cut with
      | true => simpa using told (.Err .CallOver)
      | false =>
        cases h5 : c.waiting with
        | true => simpa using told (.Err .AlreadyParked)
        | false =>
          have hs := set_split { c with waiting := true } hat.1 hat.2
          cases h6 : c.parked with
          | true =>
            obtain ⟨w, h7, -, h8⟩ := tell (past := past) (out := out) op (.Ok .Completed) (by omega)
            refine ⟨{ g with calls := g.calls.set i { c with waiting := true } }, w,
              by simp [index_mut_split hat.1 hat.2, h6, h7, h4, hk], ?_⟩
            rw [h8]
            simp only [View.state, hs]
            simp [View.call, h6, h4, hk]
          | false =>
            have hs' := set_split { c with waiting := true, parked := true } hs hat.2
            obtain ⟨g1, h7, h8⟩ := write_for_call (past := past) (out := out)
              (g := { g with
                calls := (g.calls.set i { c with waiting := true }).set i
                  { c with waiting := true, parked := true } }) ⟨hs', hat.2⟩
              ⟨.Parked c.id, .Agent⟩ (some op) (f.recall (by rw [hs', hat.1]; simp)
                (by rw [hs', hat.1]; simp))
            refine ⟨g1, out, ?_, ?_⟩
            · have h9 := index_mut_split hs hat.2
              simp only [h6, hk] at h7 h9
              simp [index_mut_split hat.1 hat.2, h9, kernel.agent, h7, h6]
            · rw [h8]
              simp only [View.state]
              simp [View.call, h4, hk, View.item, agent, History.View.entry]

theorem unpark (op dispatch id : U64) (f : Small g out 1) :
    Gives past (kernel.calls.State.unpark g op dispatch id out)
      ((View.state past g out).unpark op.val dispatch.val id.val) := by
  have hl := f.lists
  have told : ∀ r, Gives past (do let out1 ← kernel.tell out op r; ok (g, out1))
      ((View.state past g out).tell op.val (View.reply r)) := fun r => by
    obtain ⟨w, h1, -, h2⟩ := tell (past := past) (out := out) op r (by omega)
    exact ⟨g, w, by simp [h1], h2 g⟩
  unfold kernel.calls.State.unpark State.unpark
  obtain ⟨o, h1, h2⟩ := running_call (past := past) (g := g) (out := out) dispatch id
  cases o with
  | none => simpa [h1, h2] using told (.Err .CallOver)
  | some i =>
    obtain ⟨before, c, after, hat, rfl, h3⟩ := h2
    have hc : (View.call c).cut = c.cut ∧ (View.call c).waiting = c.waiting := ⟨rfl, rfl⟩
    simp only [h1, bind_ok, h3, hc, alloc.vec.Vec.index_slice_index, index_split hat.1 hat.2]
    cases h4 : c.cut with
    | true => simpa using told (.Err .CallOver)
    | false =>
      cases h5 : c.waiting with
      | false => simpa using told (.Err .CallOver)
      | true =>
        have hs := set_split { c with waiting := false } hat.1 hat.2
        have hs' := set_split { c with waiting := false, parked := false } hs hat.2
        obtain ⟨g1, h7, h8⟩ := write_for_call (past := past) (out := out)
          (g := { g with
            calls := (g.calls.set i { c with waiting := false }).set i
              { c with waiting := false, parked := false } }) ⟨hs', hat.2⟩
          ⟨.Unparked c.id, .Agent⟩ (some op) (f.recall (by rw [hs', hat.1]; simp)
            (by rw [hs', hat.1]; simp))
        refine ⟨g1, out, ?_, ?_⟩
        · simp [index_mut_split hat.1 hat.2, index_mut_split hs hat.2, kernel.agent, h7]
        · rw [h8]
          simp only [View.state]
          simp [View.call, h4, View.item, agent, History.View.entry]

end Machine.Refine
