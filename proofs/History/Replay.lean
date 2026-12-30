import History.Refine

/-!
# `replay` computes the model
-/

open Aeneas Aeneas.Std Result ControlFlow
open harness_kernel

namespace History.Refine

open History.Loops

/-- What `replay` returned. -/
def replayed : core.result.Result rules.History rules.Invalid → Except (Nat × Rule) St
  | .Ok h => .ok (View.history h)
  | .Err e => .error (e.at.val, View.rule e.rule)

/-- `replay`'s loop from `i`. Aeneas repeats the loop for each kind of entry; the copies are equal
by definition. -/
theorem replay_loop (entries : Slice rules.Entry) (i : Usize) (h : rules.History) {start : Ckpt}
    {past : List Entry} (m : Means start past (View.history h)) :
    ∃ r, rules.replay_loop0 entries h i = ok r ∧
      replayed r = St.run i.val ((entries.val.drop i.val).map View.entry) (View.history h) := by
  generalize hn : entries.val.length - i.val = n
  induction n generalizing i h past with
  | zero =>
    have hlt : ¬ i < Slice.len entries := by scalar_tac
    refine ⟨.Ok h, ?_, ?_⟩
    · exact loop_done (by simp only [rules.replay_loop0.body, hlt, ite_false])
    · rw [List.drop_eq_nil_of_le (by omega)]
      rfl
  | succ n ih =>
    have hi : i.val < entries.val.length := by omega
    have hlt : i < Slice.len entries := by scalar_tac
    have hmax := entries.property
    obtain ⟨j, hj, hjv⟩ := ok_of_spec (Usize.add_spec (x := i) (y := 1#usize) (by scalar_tac))
    have hjv : j.val = i.val + 1 := by simpa using hjv
    obtain ⟨e, he, hdrop, -⟩ := index entries i hi
    rw [hdrop, List.map_cons, St.run]
    rcases apply m e with ⟨h', ha, hs, -, m'⟩ | ⟨rule, ha, hs, -⟩
    · obtain ⟨r, hr, hv⟩ := ih j h' m' (by omega)
      have hbody : rules.replay_loop0.body entries h i = ok (cont (h', j)) := by
        simp [rules.replay_loop0.body, -Slice.len_val, hlt, he, ha, hj]
      exact ⟨r, (loop_cont hbody).trans hr, by simp only [hs, hv, hjv]⟩
    · have hbody : rules.replay_loop0.body entries h i = ok (done (.Err ⟨i, rule⟩)) := by
        simp [rules.replay_loop0.body, -Slice.len_val, hlt, he, ha]
      exact ⟨.Err ⟨i, rule⟩, loop_done hbody, by simp only [hs]; rfl⟩

def isCheckpoint : rules.Entry → Bool
  | .Checkpoint _ => true
  | _ => false

theorem isCheckpoint_view (e : rules.Entry) : (View.entry e).isCheckpoint = isCheckpoint e := by
  cases e <;> rfl

/-- One turn of the search for the newest checkpoint. -/
theorem newest_body (entries : Slice rules.Entry) (i : Usize) (h0 : 0 < i.val)
    (hi : i.val ≤ entries.val.length) :
    ∃ j e, j.val + 1 = i.val ∧ entries.val[j.val]? = some e ∧
      rules.newest_checkpoint_loop.body entries i =
        ok (if isCheckpoint e then done j else cont j) := by
  have h0 : i > 0#usize := by scalar_tac
  obtain ⟨j, hj, hjv⟩ := ok_of_spec (Usize.sub_spec (x := i) (y := 1#usize) (by scalar_tac))
  have hjv : j.val + 1 = i.val := by scalar_tac
  obtain ⟨e, he, -, hget⟩ := index entries j (by omega)
  refine ⟨j, e, hjv, hget, ?_⟩
  simp only [rules.newest_checkpoint_loop.body, h0, ite_true, hj, bind_ok, he]
  cases e <;> simp [isCheckpoint]

theorem newest_none (entries : Slice rules.Entry)
    (none : ∀ e ∈ entries.val, isCheckpoint e = false) :
    ∃ i, rules.newest_checkpoint entries = ok i ∧ i.val = 0 := by
  suffices H : ∀ (n : Nat) (i : Usize), i.val = n → n ≤ entries.val.length →
      ∃ r, rules.newest_checkpoint_loop entries i = ok r ∧ r.val = 0 from
    H _ (Slice.len entries) rfl (by scalar_tac)
  intro n
  induction n with
  | zero =>
    intro i hn _
    have h0 : ¬ i > 0#usize := by scalar_tac
    exact ⟨0#usize, loop_done (by simp only [rules.newest_checkpoint_loop.body, h0, ite_false]),
      by simp⟩
  | succ n ih =>
    intro i hn hle
    obtain ⟨j, e, hj, hget, hbody⟩ := newest_body entries i (by omega) (by omega)
    obtain ⟨r, hr, hv⟩ := ih j (by omega) (by omega)
    rw [none e (List.mem_of_getElem? hget)] at hbody
    exact ⟨r, (loop_cont hbody).trans hr, hv⟩

theorem newest_some (entries : Slice rules.Entry) {before after : List rules.Entry}
    {c : rules.Checkpoint} (split : entries.val = before ++ .Checkpoint c :: after)
    (newest : ∀ e ∈ after, isCheckpoint e = false) :
    ∃ i, rules.newest_checkpoint entries = ok i ∧ i.val = before.length := by
  have hlen : entries.val.length = before.length + after.length + 1 := by
    rw [split]; simp; omega
  suffices H : ∀ (n : Nat) (i : Usize), i.val = before.length + 1 + n → n ≤ after.length →
      ∃ r, rules.newest_checkpoint_loop entries i = ok r ∧ r.val = before.length from
    H after.length (Slice.len entries) (by scalar_tac) (Nat.le_refl _)
  intro n
  induction n with
  | zero =>
    intro i hn _
    obtain ⟨j, e, hj, hget, hbody⟩ := newest_body entries i (by omega) (by omega)
    have hj : j.val = before.length := by omega
    have he : e = .Checkpoint c := by
      rw [split, hj] at hget
      simpa [eq_comm] using hget
    rw [he] at hbody
    exact ⟨j, loop_done hbody, hj⟩
  | succ n ih =>
    intro i hn hle
    obtain ⟨j, e, hj, hget, hbody⟩ := newest_body entries i (by omega) (by omega)
    obtain ⟨r, hr, hv⟩ := ih j (by omega) (by omega)
    have he : e ∈ after := by
      rw [split, List.getElem?_append_right (by omega),
        show j.val - before.length = n + 1 by omega, List.getElem?_cons_succ] at hget
      exact List.mem_of_getElem? hget
    rw [newest e he] at hbody
    exact ⟨r, (loop_cont hbody).trans hr, hv⟩

theorem replay_none (entries : Slice rules.Entry)
    (none : ∀ e ∈ entries.val, isCheckpoint e = false) :
    ∃ r, rules.replay entries = ok r ∧
      replayed r = St.run 0 (entries.val.map View.entry) .new := by
  obtain ⟨h, hnew, hview⟩ := new
  obtain ⟨i, hi, hiv⟩ := newest_none entries none
  obtain ⟨r, hr, hv⟩ := replay_loop entries i h (hview ▸ means_new)
  refine ⟨r, ?_, by rw [hv, hiv, hview]; rfl⟩
  simp only [rules.replay, hnew, hi, bind_ok]
  split
  · rename_i hlt
    obtain ⟨e, he, -, hget⟩ := index entries i (by scalar_tac)
    have := none e (List.mem_of_getElem? hget)
    rw [he, bind_ok]
    cases e with
    | Checkpoint c => simp [isCheckpoint] at this
    | _ => exact hr
  · exact hr

theorem replay_some (entries : Slice rules.Entry) {before after : List rules.Entry}
    {c : rules.Checkpoint} (split : entries.val = before ++ .Checkpoint c :: after)
    (newest : ∀ e ∈ after, isCheckpoint e = false) :
    ∃ r, rules.replay entries = ok r ∧
      replayed r = match St.restore (View.checkpoint c) with
        | .ok s => St.run (before.length + 1) (after.map View.entry) s
        | .error rule => .error (before.length, rule) := by
  obtain ⟨h, hnew, hview⟩ := new
  obtain ⟨i, hi, hiv⟩ := newest_some entries split newest
  have hmax := entries.property
  have hlen : entries.val.length = before.length + after.length + 1 := by
    rw [split]; simp; omega
  have hlt : i < Slice.len entries := by scalar_tac
  obtain ⟨e, he, -, hget⟩ := index entries i (by omega)
  have hec : e = .Checkpoint c := by
    rw [split, hiv] at hget
    simpa [eq_comm] using hget
  obtain ⟨j, hj, hjv⟩ := ok_of_spec (Usize.add_spec (x := i) (y := 1#usize) (by scalar_tac))
  have hjv : j.val = before.length + 1 := by simpa [hiv] using hjv
  obtain ⟨rc, hrc, hcv⟩ := restore c
  have hcount := restore_agrees (View.checkpoint c) (counted (.Checkpoint c))
  rw [← hcv] at hcount ⊢
  cases rc with
  | Err rule =>
    refine ⟨.Err ⟨i, rule⟩, ?_, by simp only [replayed, View.result, hiv]⟩
    simp only [rules.replay, hnew, hi, bind_ok, hlt, ite_true, he, hec, hrc]
  | Ok h' =>
    obtain ⟨r, hr, hv⟩ := replay_loop entries j h' hcount.2
    refine ⟨r, ?_, ?_⟩
    · simp only [rules.replay, hnew, hi, bind_ok, hlt, ite_true, he, hec, hrc, hj]
      exact hr
    · rw [hv, hjv, split]
      simp [View.result, List.drop_append]

end History.Refine
