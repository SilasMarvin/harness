import History.Replay
import Machine.Journal
import Machine.Refine.Base

/-!
# Messages and entries, checked before they are written
-/

open Aeneas Aeneas.Std Result ControlFlow
open harness_kernel

namespace Machine.Refine

open History (Msg St Entry Rule Ckpt Means)
open History.Loops

attribute [-simp] UScalar.neq_to_neq_val

/-- What a check of messages returned. -/
def broken : core.result.Result Unit rules.Invalid → Option (Nat × Rule)
  | .Ok _ => none
  | .Err e => some (e.at.val, History.View.rule e.rule)

/-- The same of the model's. -/
def failure {α : Type} : Except (Nat × Rule) α → Option (Nat × Rule)
  | .ok _ => none
  | .error e => some e

theorem check_all (hist : rules.History) (ms : alloc.vec.Vec rules.Message) :
    ∃ r, kernel.check_all hist ms.deref = ok r ∧
      broken r = failure (checkAll (History.View.history hist) (View.messages ms)) := by
  have key : ∀ (n : Nat) (h : rules.History) (i : Usize), ms.val.length - i.val = n →
      i.val ≤ ms.val.length → ∃ r, kernel.check_all_loop ms.deref h i = ok r ∧
        broken r = failure (St.run i.val (((ms.val.drop i.val).map History.View.message).map
          (.message · false)) (History.View.history h)) := by
    intro n
    induction n with
    | zero =>
      intro h i hn hi
      have hlt : ¬ i < ms.deref.len := by
        have := deref_val ms
        have : ms.deref.val.length = ms.val.length := by rw [this]
        scalar_tac
      refine ⟨.Ok (), loop_done (by simp [kernel.check_all_loop.body, hlt]), ?_⟩
      rw [List.drop_eq_nil_of_le (by omega)]
      rfl
    | succ n ih =>
      intro h i hn hi
      have hval := deref_val ms
      have hlen : ms.deref.val.length = ms.val.length := by rw [hval]
      have hlt : i < ms.deref.len := by scalar_tac
      obtain ⟨m, h1, h2, -⟩ := index ms.deref i (by omega)
      rw [hval] at h2
      obtain ⟨r, h3, h4⟩ := History.Refine.append h m false
      obtain ⟨j, h5, h6⟩ := ok_of_spec (Usize.add_spec (x := i) (y := 1#usize)
        (by have := ms.property; scalar_tac))
      have h6 : j.val = i.val + 1 := by simpa using h6
      rw [h2, List.map_cons, List.map_cons, St.run, St.next, ← h4]
      cases r with
      | Ok h' =>
        obtain ⟨r, h7, h8⟩ := ih h' j (by omega) (by omega)
        refine ⟨r, (loop_cont ?_).trans h7, by rw [h8, h6]; rfl⟩
        simp only [kernel.check_all_loop.body, hlt, ite_true, h1, h3, h5, bind_ok]
      | Err rule =>
        refine ⟨.Err ⟨i, rule⟩, loop_done ?_, rfl⟩
        simp only [kernel.check_all_loop.body, hlt, ite_true, h1, h3, bind_ok]
  obtain ⟨r, h1, h2⟩ := key _ hist 0#usize rfl (by simp)
  exact ⟨r, by simp [kernel.check_all, h1], by simpa [checkAll, View.messages] using h2⟩

/-- `check_all` where only its verdict matters. -/
theorem check_all_cases (hist : rules.History) (ms : alloc.vec.Vec rules.Message) :
    (kernel.check_all hist ms.deref = ok (.Ok ()) ∧
        ∃ s, checkAll (History.View.history hist) (View.messages ms) = .ok s) ∨
      ∃ e, kernel.check_all hist ms.deref = ok (.Err e) ∧
        checkAll (History.View.history hist) (View.messages ms) =
          .error (e.at.val, History.View.rule e.rule) := by
  obtain ⟨r, h1, h2⟩ := check_all hist ms
  cases h : checkAll (History.View.history hist) (View.messages ms) <;> cases r <;>
    simp [h, broken, failure] at h2
  · exact .inr ⟨_, h1, by rw [← h2]⟩
  · exact .inl ⟨h1, _, rfl⟩

theorem give (items : alloc.vec.Vec io.Item) (op : U64) (ms : alloc.vec.Vec rules.Message)
    (hl : items.val.length + ms.val.length ≤ Usize.max) :
    ∃ w, kernel.give items op ms = ok w ∧ w.val.length = items.val.length + ms.val.length ∧
      View.items w = View.items items ++ Machine.give op.val (View.messages ms) := by
  obtain ⟨w, h1, h2⟩ := push_vec (fun m : rules.Message => (⟨.Message m false, .Given op⟩ :
      io.Item))
    (body := fun (it, w) => kernel.give_loop.body op it w)
    (by intro it w hn; simp [kernel.give_loop.body, hn])
    (by intro it it' w w' x hn hp; simp [kernel.give_loop.body, hn, hp]) ms items hl
  have h1 : kernel.give_loop ms items op = ok w := h1
  refine ⟨w, by simp [kernel.give, h1], by simp [h2], ?_⟩
  simp [View.items, h2, Machine.give, View.messages, View.item, History.View.entry]

/-! ### Replay -/

theorem newest_none {es : List Entry} (h : newest es = none) :
    ∀ e ∈ es, e.isCheckpoint = false := by
  induction es with
  | nil => simp
  | cons e es ih =>
    simp only [newest] at h
    split at h
    · simp at h
    · rename_i hn
      intro x hx
      rcases List.mem_cons.mp hx with rfl | hx
      · cases x <;> simp at h ⊢ <;> rfl
      · exact ih hn x hx

theorem newest_after {es before after : List Entry} {c : Ckpt}
    (h : newest es = some (before, c, after)) : newest after = none := by
  induction es generalizing before with
  | nil => simp [newest] at h
  | cons e es ih =>
    simp only [newest] at h
    split at h
    · rename_i hn
      simp only [Option.some.injEq, Prod.mk.injEq] at h
      obtain ⟨rfl, rfl, rfl⟩ := h
      exact ih hn
    · split at h <;> simp at h
      obtain ⟨rfl, rfl, rfl⟩ := h
      assumption

theorem replay (entries : Slice rules.Entry) : ∃ r, rules.replay entries = ok r ∧
    History.Refine.replayed r = Machine.replay (entries.val.map History.View.entry) := by
  unfold Machine.replay
  cases hn : newest (entries.val.map History.View.entry) with
  | none =>
    exact History.Refine.replay_none entries fun e he => by
      rw [← History.Refine.isCheckpoint_view]
      exact newest_none hn _ (List.mem_map_of_mem he)
  | some x =>
    obtain ⟨before, c, after⟩ := x
    have hs := newest_split hn
    obtain ⟨before', rest, h1, rfl, h2⟩ := List.map_eq_append_iff.mp hs
    obtain ⟨e, after', rfl, h3, rfl⟩ := List.map_eq_cons_iff.mp h2
    have ha := newest_none (newest_after hn)
    cases e <;> simp [History.View.entry] at h3
    rename_i ckpt
    obtain ⟨r, h4, h5⟩ := History.Refine.replay_some entries h1 fun e he => by
      rw [← History.Refine.isCheckpoint_view]
      exact ha _ (List.mem_map_of_mem he)
    exact ⟨r, h4, by simp only [h5, h3, List.length_map]; cases St.restore c <;> rfl⟩

/-! ### The history after a write -/

theorem after_all (hist : rules.History) (items : Slice io.Item) {start : Ckpt} {past : List Entry}
    (m : Means start past (History.View.history hist)) :
    ∃ r, kernel.after_all hist items = ok r ∧ History.View.result r =
      afterAll (History.View.history hist) (items.val.map View.item) := by
  obtain ⟨r, h1, h2⟩ := loop_iter (fun it (h : rules.History) => (it, h))
    (body := fun (it, h) => kernel.after_all_loop.body it h)
    (inv := fun l h => ∃ past, Means start past (History.View.history h) ∧
      afterAll (History.View.history h) (l.map View.item) =
        afterAll (History.View.history hist) (items.val.map View.item))
    (post := fun r => History.View.result r =
      afterAll (History.View.history hist) (items.val.map View.item))
    (by
      rintro it h hr ⟨past, m, hi⟩
      exact ⟨.Ok h, by simp [kernel.after_all_loop.body, next_nil hr], by rw [← hi]; rfl⟩)
    (by
      rintro it h x xs hr ⟨past, m, hi⟩
      obtain ⟨it', hn, hr'⟩ := next_cons hr
      have hx : (View.item x).entry = History.View.entry x.entry := rfl
      rcases History.Refine.apply m x.entry with ⟨h', h1, h2, -, m'⟩ | ⟨rule, h1, h2, -⟩
      · left
        refine ⟨it', h', ?_, hr', _, m', ?_⟩
        · simp [kernel.after_all_loop.body, hn, h1, core.result.Result.Insts.CoreOpsTry.branch]
        · rw [← hi]; simp only [afterAll, List.map_cons, St.all, hx, h2]
      · right
        refine ⟨.Err rule, ?_, ?_⟩
        · simp [kernel.after_all_loop.body, hn, h1, core.result.Result.Insts.CoreOpsTry.branch,
            core.result.Result.Insts.CoreOpsTry_traitFromResidualResult.from_residual]
        · rw [← hi]
          simp only [afterAll, List.map_cons, St.all, hx, h2, History.View.result])
    (it := ⟨items, 0⟩) (st := hist) ⟨past, m, by rw [rest_iter]⟩
  have h1 : kernel.after_all_loop ⟨items, 0⟩ hist = ok r := h1
  exact ⟨r, by simp [kernel.after_all, h1], h2⟩

end Machine.Refine
