import History.Consequences
import History.Instruct
import History.Replay

/-!
# The kernel keeps the history rules

The theorems about the translated Rust, `harness_kernel.rules`, in terms of `History.Rules`. The
other files of this directory hold the proofs; to know what is proved, read `Rules`, `View` and
this file, and for new instructions the start of `Instruct`. A Rust function `f` returns `x` if
`f = ok x`; a panic, an overflow and a loop that does not end are other values of Lean's `Result`.
-/

open Aeneas Aeneas.Std Result
open harness_kernel

namespace History

/-! ## Which histories there are -/

/-- `h` is the history that `apply` gives for the entries `past`, from a new history or from a
checkpoint that `restore` took. The fields of `History` are private, so a caller has no other. -/
inductive Reached : Ckpt → List Entry → rules.History → Prop
  | new {h : rules.History} : rules.History.new = ok h → Reached .empty [] h
  | restored {c : rules.Checkpoint} {h : rules.History} :
    rules.History.restore c = ok (.Ok h) → Reached (View.checkpoint c) [] h
  | applied {start : Ckpt} {past : List Entry} {h h' : rules.History} {e : rules.Entry} :
    Reached start past h → rules.History.apply h e = ok (.Ok (), h') →
      Reached start (past ++ [View.entry e]) h'

/-- Apply every entry in order, as a live agent does, until one is refused. -/
def applyAll (h : rules.History) :
    List rules.Entry → Result (core.result.Result rules.History rules.Rule)
  | [] => ok (.Ok h)
  | e :: es => do
    let (r, h') ← rules.History.apply h e
    match r with
    | .Ok _ => applyAll h' es
    | .Err rule => ok (.Err rule)

theorem reached_facts {start : Ckpt} {past : List Entry} {h : rules.History}
    (r : Reached start past h) :
    Means start past (View.history h) ∧ LegalFrom start past ∧
      (start = .empty ∨ Standalone start) := by
  induction r with
  | new hn =>
    obtain ⟨h', hn', hv⟩ := Refine.new
    rw [hn, ok.injEq] at hn'
    subst hn'
    exact ⟨hv ▸ means_new, legal_nil, .inl rfl⟩
  | @restored c h hr =>
    obtain ⟨r, hr', hv⟩ := Refine.restore c
    rw [hr, ok.injEq] at hr'
    subst hr'
    have := restore_agrees (View.checkpoint c) (Refine.counted (.Checkpoint c))
    rw [← hv] at this
    exact ⟨this.2, legal_nil, .inr this.1⟩
  | @applied start past h h' e _ ha ih =>
    obtain ⟨m, l, s⟩ := ih
    rcases Refine.apply m e with ⟨h'', ha', -, al, m'⟩ | ⟨rule, ha', -⟩
    · rw [ha] at ha'
      simp only [ok.injEq, Prod.mk.injEq, true_and] at ha'
      subst ha'
      exact ⟨m', legal_snoc.mpr ⟨l, al⟩, s⟩
    · rw [ha] at ha'
      simp at ha'

/-- Only legal entries reach a history. -/
theorem reached_legal {start : Ckpt} {past : List Entry} {h : rules.History}
    (r : Reached start past h) : LegalFrom start past := (reached_facts r).2.1

/-- A history starts empty or from a checkpoint that can stand alone. -/
theorem reached_start {start : Ckpt} {past : List Entry} {h : rules.History}
    (r : Reached start past h) : start = .empty ∨ Standalone start := (reached_facts r).2.2

/-- The messages of a history are valid. -/
theorem reached_valid {start : Ckpt} {past : List Entry} {h : rules.History}
    (r : Reached start past h) : Valid (messages start past) := by
  refine (reached_legal r).valid ?_
  rcases reached_start r with rfl | s
  · exact valid_nil
  · exact s.valid

/-! ## 1. Every function returns -/

theorem check_total {start : Ckpt} {past : List Entry} {h : rules.History}
    (r : Reached start past h) (e : rules.Entry) : ∃ x, rules.History.check h e = ok x := by
  obtain ⟨x, hx, -⟩ := Refine.after h e (Refine.room_of_means (reached_facts r).1 e)
  exact ⟨_, Refine.check_eq h e hx⟩

theorem apply_total {start : Ckpt} {past : List Entry} {h : rules.History}
    (r : Reached start past h) (e : rules.Entry) : ∃ x, rules.History.apply h e = ok x := by
  obtain ⟨x, hx, -⟩ := Refine.after h e (Refine.room_of_means (reached_facts r).1 e)
  exact ⟨_, Refine.apply_eq h e hx⟩

theorem restore_total (c : rules.Checkpoint) : ∃ x, rules.History.restore c = ok x := by
  obtain ⟨x, hx, -⟩ := Refine.restore c
  exact ⟨x, hx⟩

/-- An entry list is empty of checkpoints, or splits at its newest one. -/
theorem newest_split (es : List rules.Entry) :
    (∀ e ∈ es, Refine.isCheckpoint e = false) ∨
      ∃ before c after, es = before ++ .Checkpoint c :: after ∧
        ∀ e ∈ after, Refine.isCheckpoint e = false := by
  induction es using snoc_induction with
  | nil => exact .inl (by simp)
  | snoc es e ih =>
    cases hc : Refine.isCheckpoint e with
    | true =>
      cases e with
      | Checkpoint c => exact .inr ⟨es, c, [], rfl, by simp⟩
      | _ => simp [Refine.isCheckpoint] at hc
    | false =>
      have hmem : ∀ l : List rules.Entry, (∀ x ∈ l, Refine.isCheckpoint x = false) →
          ∀ x ∈ l ++ [e], Refine.isCheckpoint x = false := by
        intro l hl x hx
        rcases List.mem_append.mp hx with hx | hx
        · exact hl x hx
        · rw [List.mem_singleton.mp hx]; exact hc
      rcases ih with h | ⟨b, c, a, rfl, h⟩
      · exact .inl (hmem es h)
      · exact .inr ⟨b, c, a ++ [e], by simp, hmem a h⟩

theorem replay_total (entries : Slice rules.Entry) : ∃ x, rules.replay entries = ok x := by
  rcases newest_split entries.val with h | ⟨b, c, a, hs, hn⟩
  · obtain ⟨x, hx, -⟩ := Refine.replay_none entries h
    exact ⟨x, hx⟩
  · obtain ⟨x, hx, -⟩ := Refine.replay_some entries hs hn
    exact ⟨x, hx⟩

/-! ## 2. The rules are exact -/

/-- `check` accepts exactly the entries the rules allow next. -/
theorem check_exact {start : Ckpt} {past : List Entry} {h : rules.History}
    (r : Reached start past h) (e : rules.Entry) :
    rules.History.check h e = ok (.Ok ()) ↔ Allowed start past (View.entry e) := by
  have m := (reached_facts r).1
  obtain ⟨x, hx, hv⟩ := Refine.after h e (Refine.room_of_means m e)
  have ha := next_agrees m (View.entry e) (Refine.counted e)
  rw [← hv] at ha
  rw [Refine.check_eq h e hx]
  cases x with
  | Ok h' => exact ⟨fun _ => ha.1, fun _ => rfl⟩
  | Err rule => exact ⟨fun hc => by simp at hc, fun hc => absurd hc ha⟩

/-- `apply` accepts exactly the entries the rules allow next. -/
theorem apply_exact {start : Ckpt} {past : List Entry} {h : rules.History}
    (r : Reached start past h) (e : rules.Entry) :
    (∃ h', rules.History.apply h e = ok (.Ok (), h')) ↔ Allowed start past (View.entry e) := by
  rcases Refine.apply (reached_facts r).1 e with ⟨h', ha, -, al, -⟩ | ⟨rule, ha, -, al⟩
  · exact ⟨fun _ => al, fun _ => ⟨h', ha⟩⟩
  · exact ⟨fun ⟨h', hc⟩ => by rw [ha] at hc; simp at hc, fun hc => absurd hc al⟩

/-- An entry the rules do not allow is refused by `check` and `apply` with the same rule, and
changes nothing. -/
theorem refused {start : Ckpt} {past : List Entry} {h : rules.History}
    (r : Reached start past h) (e : rules.Entry) (n : ¬ Allowed start past (View.entry e)) :
    ∃ rule, rules.History.check h e = ok (.Err rule) ∧
      rules.History.apply h e = ok (.Err rule, h) := by
  have m := (reached_facts r).1
  obtain ⟨x, hx, hv⟩ := Refine.after h e (Refine.room_of_means m e)
  have ha := next_agrees m (View.entry e) (Refine.counted e)
  rw [← hv] at ha
  cases x with
  | Ok h' => exact absurd ha.1 n
  | Err rule => exact ⟨rule, Refine.check_eq h e hx, Refine.apply_eq h e hx⟩

/-- `restore` accepts exactly the checkpoints that can stand alone. -/
theorem restore_exact (c : rules.Checkpoint) :
    (∃ h, rules.History.restore c = ok (.Ok h)) ↔ Standalone (View.checkpoint c) := by
  obtain ⟨x, hx, hv⟩ := Refine.restore c
  have ha := restore_agrees (View.checkpoint c) (Refine.counted (.Checkpoint c))
  rw [← hv] at ha
  cases x with
  | Ok h => exact ⟨fun _ => ha.1, fun _ => ⟨h, hx⟩⟩
  | Err rule => exact ⟨fun ⟨h, hc⟩ => by rw [hx] at hc; simp at hc, fun hc => absurd hc ha⟩

theorem applyAll_agrees {start : Ckpt} (es : List rules.Entry) (pos : Nat) {past : List Entry}
    {h : rules.History} (m : Means start past (View.history h)) :
    (∃ h', applyAll h es = ok (.Ok h') ∧
        St.run pos (es.map View.entry) (View.history h) = .ok (View.history h')) ∨
      ∃ rule p, applyAll h es = ok (.Err rule) ∧
        St.run pos (es.map View.entry) (View.history h) = .error p := by
  induction es generalizing past h pos with
  | nil => exact .inl ⟨h, rfl, rfl⟩
  | cons e es ih =>
    rw [List.map_cons, St.run, applyAll]
    rcases Refine.apply m e with ⟨h', ha, hs, -, m'⟩ | ⟨rule, ha, hs, -⟩
    · simp only [ha, hs, bind_ok]
      exact ih (pos + 1) m'
    · simp only [ha, hs, bind_ok]
      exact .inr ⟨rule, _, rfl, rfl⟩

/-- A new history takes a journal exactly when it is legal. -/
theorem applyAll_exact {h₀ : rules.History} (new : rules.History.new = ok h₀)
    (es : List rules.Entry) :
    (∃ h, applyAll h₀ es = ok (.Ok h)) ↔ Legal (es.map View.entry) := by
  have m := (reached_facts (.new new)).1
  have hr := run_agrees (es.map View.entry) [] 0 m legal_nil (by
    intro e he
    obtain ⟨x, -, rfl⟩ := List.mem_map.mp he
    exact Refine.counted x)
  rcases applyAll_agrees es 0 m with ⟨h', ha, hs⟩ | ⟨rule, p, ha, hs⟩
  · rw [hs] at hr
    exact ⟨fun _ => hr.1, fun _ => ⟨h', ha⟩⟩
  · rw [hs] at hr
    obtain ⟨b, e, a, heq, -, -, hn⟩ := hr
    refine ⟨fun ⟨h', hc⟩ => by rw [ha] at hc; simp at hc, fun hl => ?_⟩
    exact absurd (hl b e a heq) hn

/-! ## 3. What a history's fields say -/

/-- `open` is the tool uses no result answers, in order, each once. -/
theorem open_means {start : Ckpt} {past : List Entry} {h : rules.History}
    (r : Reached start past h) : ∃ s, rules.History.impl.open h = ok s ∧
      View.ids s.val = openCalls start past ∧ (openCalls start past).Nodup := by
  have m := (reached_facts r).1
  exact ⟨h.open.deref, rfl, by rw [Loops.deref_val]; exact m.opened, m.opened ▸ m.openedDistinct⟩

/-- `parked` is the calls that were parked and neither unparked nor answered since, each once. All
of them are open. -/
theorem parked_means {start : Ckpt} {past : List Entry} {h : rules.History}
    (r : Reached start past h) : ∃ s, rules.History.impl.parked h = ok s ∧
      (∀ call, call ∈ View.ids s.val ↔ IsParked past call) ∧ (View.ids s.val).Nodup ∧
      ∀ call ∈ View.ids s.val, call ∈ openCalls start past := by
  have m := (reached_facts r).1
  refine ⟨h.parked.deref, rfl, ?_⟩
  rw [Loops.deref_val]
  exact ⟨m.parked, m.parkedDistinct, m.opened ▸ m.parkedOpen⟩

/-- `turns` is the assistant messages appended over the agent's life. -/
theorem turns_means {start : Ckpt} {past : List Entry} {h : rules.History}
    (r : Reached start past h) :
    ∃ t, rules.History.impl.turns h = ok t ∧ t.val = turns start past :=
  ⟨h.turns, rfl, (reached_facts r).1.turns⟩

theorem is_empty_means {start : Ckpt} {past : List Entry} {h : rules.History}
    (r : Reached start past h) :
    ∃ b, rules.History.is_empty h = ok b ∧ (b = true ↔ messages start past = []) :=
  ⟨h.empty, rfl, (reached_facts r).1.empty⟩

/-- `ends_in_reply`: the last message appended was a model reply. Then the history's last message
is an assistant message, also after a checkpoint. -/
theorem ends_in_reply_means {start : Ckpt} {past : List Entry} {h : rules.History}
    (r : Reached start past h) :
    ∃ b, rules.History.ends_in_reply h = ok b ∧ (b = true ↔ EndsInReply start past) ∧
      (b = true → ∃ m, (messages start past).getLast? = some m ∧ m.role = .assistant) := by
  have m := (reached_facts r).1
  refine ⟨h.reply, rfl, m.reply, fun hb => EndsInReply.last ?_ (reached_legal r) (m.reply.mp hb)⟩
  rcases reached_start r with rfl | s
  · simp [Ckpt.empty]
  · exact s.replyKept

theorem is_interrupted_means {start : Ckpt} {past : List Entry} {h : rules.History}
    (r : Reached start past h) :
    ∃ b, rules.History.is_interrupted h = ok b ∧ (b = true ↔ IsInterrupted start past) :=
  ⟨h.interrupted, rfl, (reached_facts r).1.interrupted⟩

/-! ## 4. Replay and checkpoints -/

theorem ids_injective {a b : alloc.vec.Vec U64} (h : View.ids a.val = View.ids b.val) : a = b :=
  alloc.vec.Vec.ext a b (Refine.ids_injective h)

/-- Two kernel histories with the same view are the same. -/
theorem history_ext {a b : rules.History} (h : View.history a = View.history b) : a = b := by
  obtain ⟨a1, a2, a3, a4, a5, a6⟩ := a
  obtain ⟨b1, b2, b3, b4, b5, b6⟩ := b
  simp only [View.history, St.mk.injEq] at h
  obtain ⟨h1, h2, h3, h4, h5, h6⟩ := h
  rw [ids_injective h1, ids_injective h2, UScalar.eq_of_val_eq h3, h4, h5, h6]

/-- What `replay` returns depends only on the newest checkpoint and what follows it, but for the
position an error names. -/
theorem replay_suffix {all : Slice rules.Entry} {before after : List rules.Entry}
    {c : rules.Checkpoint} (split : all.val = before ++ .Checkpoint c :: after)
    (newest : ∀ e ∈ after, Refine.isCheckpoint e = false) :
    (∃ h, rules.replay all = ok (.Ok h) ∧ ∃ h₁, rules.History.restore c = ok (.Ok h₁) ∧
        applyAll h₁ after = ok (.Ok h)) ∨
      ((∃ e, rules.replay all = ok (.Err e)) ∧ ((∃ rule, rules.History.restore c = ok (.Err rule)) ∨
        ∃ h₁ rule, rules.History.restore c = ok (.Ok h₁) ∧ applyAll h₁ after = ok (.Err rule))) := by
  obtain ⟨x, hx, hv⟩ := Refine.replay_some all split newest
  obtain ⟨y, hy, hyv⟩ := Refine.restore c
  rw [← hyv] at hv
  cases y with
  | Err rule =>
    refine .inr ⟨?_, .inl ⟨rule, hy⟩⟩
    cases x with
    | Ok h => simp [Refine.replayed, View.result] at hv
    | Err e => exact ⟨e, hx⟩
  | Ok h₁ =>
    have m := (reached_facts (.restored hy)).1
    simp only [View.result] at hv
    rcases applyAll_agrees after (before.length + 1) m with ⟨h', ha, hs⟩ | ⟨rule, p, ha, hs⟩
    · rw [hs] at hv
      cases x with
      | Ok h =>
        simp only [Refine.replayed, Except.ok.injEq] at hv
        exact .inl ⟨h, hx, h₁, hy, history_ext hv ▸ ha⟩
      | Err e => simp [Refine.replayed] at hv
    · rw [hs] at hv
      cases x with
      | Ok h => simp [Refine.replayed] at hv
      | Err e => exact .inr ⟨⟨e, hx⟩, .inr ⟨h₁, rule, hy, ha⟩⟩

/-- Replacing whatever comes before the newest checkpoint does not change what a resume sees. -/
theorem replay_ignores_before {all other : Slice rules.Entry}
    {before before' after : List rules.Entry} {c : rules.Checkpoint}
    (split : all.val = before ++ .Checkpoint c :: after)
    (split' : other.val = before' ++ .Checkpoint c :: after)
    (newest : ∀ e ∈ after, Refine.isCheckpoint e = false) (h : rules.History) :
    rules.replay all = ok (.Ok h) ↔ rules.replay other = ok (.Ok h) := by
  have key : ∀ {x y : Slice rules.Entry} {b b' : List rules.Entry},
      x.val = b ++ .Checkpoint c :: after → y.val = b' ++ .Checkpoint c :: after →
      rules.replay x = ok (.Ok h) → rules.replay y = ok (.Ok h) := by
    intro x y b b' hx hy hr
    rcases replay_suffix hx newest with ⟨h', h1, h2⟩ | ⟨⟨e, h1⟩, -⟩ <;> rw [hr] at h1 <;>
      simp only [ok.injEq, core.result.Result.Ok.injEq, reduceCtorEq] at h1
    subst h1
    obtain ⟨h₁, h2, h3⟩ := h2
    rcases replay_suffix hy newest with ⟨h', g1, h₁', g2, g3⟩ | ⟨-, ⟨rule, g2⟩ | ⟨h₁', rule, g2, g3⟩⟩ <;>
      rw [h2] at g2 <;> simp only [ok.injEq, core.result.Result.Ok.injEq, reduceCtorEq] at g2 <;>
      subst g2 <;> rw [h3] at g3 <;>
      simp only [ok.injEq, core.result.Result.Ok.injEq, reduceCtorEq] at g3
    exact g3 ▸ g1
  exact ⟨key split split', key split' split⟩

/-- Replaying a legal journal gives what applying each of its entries gave. -/
theorem replay_legal {all : Slice rules.Entry} {h₀ h : rules.History}
    (new : rules.History.new = ok h₀) (applied : applyAll h₀ all.val = ok (.Ok h)) :
    rules.replay all = ok (.Ok h) := by
  have m := (reached_facts (.new new)).1
  have hn : View.history h₀ = .new := by
    obtain ⟨h', hn', hv⟩ := Refine.new
    rw [new, ok.injEq] at hn'
    exact hn' ▸ hv
  have hrun : ∃ x, St.run 0 (all.val.map View.entry) .new = .ok x ∧ x = View.history h := by
    rcases applyAll_agrees all.val 0 m with ⟨h', ha, hs⟩ | ⟨rule, p, ha, -⟩ <;>
      rw [applied] at ha <;>
      simp only [ok.injEq, core.result.Result.Ok.injEq, reduceCtorEq] at ha
    exact ⟨_, hn ▸ hs, by rw [ha]⟩
  obtain ⟨x, hrun, rfl⟩ := hrun
  have finish : ∀ x, rules.replay all = ok x → Refine.replayed x = .ok (View.history h) →
      rules.replay all = ok (.Ok h) := by
    intro x hx hv
    cases x with
    | Ok h' =>
      simp only [Refine.replayed, Except.ok.injEq] at hv
      rw [hx, history_ext hv]
    | Err e => simp [Refine.replayed] at hv
  rcases newest_split all.val with hc | ⟨before, c, after, split, newest⟩
  · obtain ⟨x, hx, hv⟩ := Refine.replay_none all hc
    exact finish x hx (hv.trans hrun)
  · obtain ⟨x, hx, hv⟩ := Refine.replay_some all split newest
    refine finish x hx (hv.trans ?_)
    rw [split, List.map_append, List.map_cons] at hrun
    obtain ⟨s, h1, h2⟩ := St.run_append hrun
    simp only [View.entry, St.run, St.next] at h2
    cases hr : s.replace (View.checkpoint c) with
    | error r => rw [hr] at h2; simp at h2
    | ok s' =>
      rw [hr] at h2
      rw [St.restore_of_replace hr]
      simpa using h2

/-- So does replaying only what follows from the newest checkpoint on. -/
theorem replay_legal_suffix {all suffix : Slice rules.Entry} {before after : List rules.Entry}
    {c : rules.Checkpoint} {h₀ h : rules.History} (new : rules.History.new = ok h₀)
    (applied : applyAll h₀ all.val = ok (.Ok h)) (split : all.val = before ++ suffix.val)
    (starts : suffix.val = .Checkpoint c :: after)
    (newest : ∀ e ∈ after, Refine.isCheckpoint e = false) :
    rules.replay suffix = ok (.Ok h) :=
  (replay_ignores_before (before' := []) (split.trans (by rw [starts])) starts newest h).mp
    (replay_legal new applied)

/-- `replay` accepts a journal without a checkpoint exactly when it is legal. -/
theorem replay_exact_without {all : Slice rules.Entry}
    (none : ∀ e ∈ all.val, Refine.isCheckpoint e = false) :
    (∃ h, rules.replay all = ok (.Ok h)) ↔ Legal (all.val.map View.entry) := by
  obtain ⟨x, hx, hv⟩ := Refine.replay_none all none
  have hr := run_agrees (all.val.map View.entry) [] 0 means_new legal_nil (by
    intro e he
    obtain ⟨x, -, rfl⟩ := List.mem_map.mp he
    exact Refine.counted x)
  rw [← hv] at hr
  cases x with
  | Ok h => exact ⟨fun _ => hr.1, fun _ => ⟨h, hx⟩⟩
  | Err e =>
    obtain ⟨b, x, a, heq, -, -, hn⟩ := hr
    exact ⟨fun ⟨h, hc⟩ => by rw [hx] at hc; simp at hc, fun hl => absurd (hl b x a heq) hn⟩

/-- `replay` accepts a journal with a checkpoint exactly when the newest one can stand alone and
what follows is legal after it. It checks nothing about `before`, nor that the checkpoint carries
on what `before` implies. -/
theorem replay_exact {all : Slice rules.Entry} {before after : List rules.Entry}
    {c : rules.Checkpoint} (split : all.val = before ++ .Checkpoint c :: after)
    (newest : ∀ e ∈ after, Refine.isCheckpoint e = false) :
    (∃ h, rules.replay all = ok (.Ok h)) ↔
      Standalone (View.checkpoint c) ∧ LegalFrom (View.checkpoint c) (after.map View.entry) := by
  obtain ⟨x, hx, hv⟩ := Refine.replay_some all split newest
  have hc := restore_agrees (View.checkpoint c) (Refine.counted (.Checkpoint c))
  have no : ∀ e, x = .Err e → ¬ ∃ h, rules.replay all = ok (.Ok h) := by
    rintro e rfl ⟨h, hc⟩
    rw [hx] at hc
    simp at hc
  cases hs : St.restore (View.checkpoint c) with
  | error r =>
    rw [hs] at hc hv
    cases x with
    | Ok h => simp [Refine.replayed] at hv
    | Err e => exact ⟨fun h => absurd h (no e rfl), fun h => absurd h.1 hc⟩
  | ok s =>
    rw [hs] at hc hv
    have hr := run_agrees (after.map View.entry) [] (before.length + 1) hc.2 legal_nil (by
      intro e he
      obtain ⟨x, -, rfl⟩ := List.mem_map.mp he
      exact Refine.counted x)
    simp only at hv
    rw [← hv] at hr
    cases x with
    | Ok h => exact ⟨fun _ => ⟨hc.1, hr.1⟩, fun _ => ⟨h, hx⟩⟩
    | Err e =>
      obtain ⟨b, x, a, heq, -, -, hn⟩ := hr
      exact ⟨fun h => absurd h (no e rfl), fun h => absurd (h.2 b x a heq) hn⟩

/-- So a journal `replay` accepts reads, from its newest checkpoint on, as the end of some legal
journal. -/
theorem replay_accepts_an_end {all : Slice rules.Entry} {before after : List rules.Entry}
    {c : rules.Checkpoint} (split : all.val = before ++ .Checkpoint c :: after)
    (newest : ∀ e ∈ after, Refine.isCheckpoint e = false) :
    (∃ h, rules.replay all = ok (.Ok h)) ↔
      ∃ past, Legal (past ++ .checkpoint (View.checkpoint c) :: after.map View.entry) := by
  rw [replay_exact split newest]
  constructor
  · rintro ⟨hs, hl⟩
    obtain ⟨past, hp⟩ := hs.has_past
    exact ⟨past, (legal_after_checkpoint hp).mpr hl⟩
  · rintro ⟨past, hl⟩
    have hp : Legal (past ++ [.checkpoint (View.checkpoint c)]) :=
      LegalFrom.prefix (b := after.map View.entry) (by simpa [Legal] using hl)
    exact ⟨(legal_snoc.mp hp).2.2.1, (legal_after_checkpoint hp).mp hl⟩

/-- When `replay` refuses a journal without a checkpoint, `at` is the first entry that may not come
after those before it. -/
theorem replay_refuses_at {all : Slice rules.Entry} {e : rules.Invalid}
    (none : ∀ e ∈ all.val, Refine.isCheckpoint e = false) (refused : rules.replay all = ok (.Err e)) :
    ∃ before x after, all.val.map View.entry = before ++ x :: after ∧ e.at.val = before.length ∧
      Legal before ∧ ¬ Allowed .empty before x := by
  obtain ⟨x, hx, hv⟩ := Refine.replay_none all none
  rw [refused, ok.injEq] at hx
  subst hx
  have hr := run_agrees (all.val.map View.entry) [] 0 means_new legal_nil (by
    intro e he
    obtain ⟨x, -, rfl⟩ := List.mem_map.mp he
    exact Refine.counted x)
  rw [← hv] at hr
  obtain ⟨b, x, a, heq, hp, hl, hn⟩ := hr
  exact ⟨b, x, a, heq, by simpa using hp, hl, hn⟩

/-- When it refuses one with a checkpoint, `at` is the newest checkpoint, if that cannot stand
alone, or the first entry that may not follow it and the entries between. -/
theorem replay_refuses_from {all : Slice rules.Entry} {before after : List rules.Entry}
    {c : rules.Checkpoint} {e : rules.Invalid} (split : all.val = before ++ .Checkpoint c :: after)
    (newest : ∀ e ∈ after, Refine.isCheckpoint e = false)
    (refused : rules.replay all = ok (.Err e)) :
    (e.at.val = before.length ∧ ¬ Standalone (View.checkpoint c)) ∨
      ∃ between x rest, after.map View.entry = between ++ x :: rest ∧
        e.at.val = before.length + 1 + between.length ∧
        LegalFrom (View.checkpoint c) between ∧ ¬ Allowed (View.checkpoint c) between x := by
  obtain ⟨x, hx, hv⟩ := Refine.replay_some all split newest
  rw [refused, ok.injEq] at hx
  subst hx
  have hc := restore_agrees (View.checkpoint c) (Refine.counted (.Checkpoint c))
  cases hs : St.restore (View.checkpoint c) with
  | error r =>
    rw [hs] at hc hv
    simp only [Refine.replayed, Except.error.injEq, Prod.mk.injEq] at hv
    exact .inl ⟨hv.1, hc⟩
  | ok s =>
    rw [hs] at hc hv
    have hr := run_agrees (after.map View.entry) [] (before.length + 1) hc.2 legal_nil (by
      intro e he
      obtain ⟨x, -, rfl⟩ := List.mem_map.mp he
      exact Refine.counted x)
    simp only at hv
    rw [← hv] at hr
    obtain ⟨b, x, a, heq, hp, hl, hn⟩ := hr
    exact .inr ⟨b, x, a, heq, hp, hl, hn⟩

/-! ## 5. New instructions -/

/-- `c` is the history `h` under new instructions: `ms`, the messages of `h`, with `system` at their
head or in place of the system message there, and all else as `h` has it. `h` has messages and no
open call. -/
structure Instructed (h : rules.History) (ms : List Msg) (system : Msg) (c : rules.Checkpoint) :
    Prop where
  instructs : system.Instructs
  messages : (View.checkpoint c).messages = instruct system ms
  nonempty : rules.History.is_empty h = ok false
  closed : ∃ s, rules.History.impl.open h = ok s ∧ s.val = []
  turns : rules.History.impl.turns h = ok c.turns
  reply : rules.History.ends_in_reply h = ok c.reply
  interrupted : rules.History.is_interrupted h = ok c.interrupted

/-- A history takes such a checkpoint and stays as it was. -/
theorem instructed_accepted {start : Ckpt} {past : List Entry} {h : rules.History} {system : Msg}
    {c : rules.Checkpoint} (r : Reached start past h)
    (i : Instructed h (messages start past) system c) :
    rules.History.check h (.Checkpoint c) = ok (.Ok ()) ∧
      rules.History.apply h (.Checkpoint c) = ok (.Ok (), h) := by
  obtain ⟨m, l, s⟩ := reached_facts r
  obtain ⟨_, ho, hs⟩ := i.closed
  have ho : h.open.val = [] := by
    simp only [rules.History.impl.open, ok.injEq] at ho
    subst ho
    simpa using hs
  have hne : h.empty = false := by simpa [rules.History.is_empty] using i.nonempty
  have ht : h.turns = c.turns := by simpa [rules.History.impl.turns] using i.turns
  have hr : h.reply = c.reply := by simpa [rules.History.ends_in_reply] using i.reply
  have hi : h.interrupted = c.interrupted := by
    simpa [rules.History.is_interrupted] using i.interrupted
  have ho' : (View.history h).opened = [] := by simp [View.history, ho]
  have a : Allowed start past (View.entry (.Checkpoint c)) :=
    allowed_instruct i.instructs l s (m.opened ▸ ho')
      (fun he => absurd (m.empty.mpr he) (by simp [View.history, hne]))
      (m.turns ▸ m.turnsBound) i.messages
      (by rw [← m.turns]; simp [View.history, View.checkpoint, ht])
      (by rw [← m.reply]; simp [View.history, View.checkpoint, hr])
      (by rw [← m.interrupted]; simp [View.history, View.checkpoint, hi])
  refine ⟨(check_exact r _).mpr a, ?_⟩
  rcases Refine.apply m (.Checkpoint c) with ⟨h', ha, -, -, m'⟩ | ⟨rule, -, -, hn⟩
  · have closed : ∀ {es x}, Means start es x → x.opened = [] → x.parked = [] := fun k hx =>
      List.eq_nil_iff_forall_not_mem.mpr fun call hc => by simpa [hx] using k.parkedOpen call hc
    have ho2 : (View.history h').opened = [] := m'.opened.trans (by
      simp only [openCalls, messages_snoc]; exact a.2.1.answered)
    have same : View.history h' = View.history h := by
      have e1 := (closed m' ho2).trans (closed m ho').symm
      have e2 := m'.turns.trans ((turns_snoc ..).trans m.turns.symm)
      have e3 : (View.history h').empty = false := by
        refine Bool.eq_false_iff.mpr fun he => ?_
        have := m'.empty.mp he
        rw [messages_snoc] at this
        exact instruct_ne_nil (i.messages.symm.trans this)
      have e4 := m'.reply.trans ((endsInReply_snoc ..).trans (by
        simp [View.entry, Entry.isMessage])) |>.trans m.reply.symm
      have e5 := m'.interrupted.trans ((isInterrupted_snoc ..).trans (by
        simp [View.entry, Entry.isMessage])) |>.trans m.interrupted.symm
      exact St.ext (ho2.trans ho'.symm) e1 e2 (e3.trans hne.symm) (Bool.eq_iff_iff.mpr e4)
        (Bool.eq_iff_iff.mpr e5)
    rw [ha, history_ext same]
  · exact absurd a hn

theorem same_ok {α ε : Type} {a b : α} :
    (ok (.Ok a) : Result (core.result.Result α ε)) = ok (.Ok b) ↔ a = b := by simp

theorem applyAll_append {start : Ckpt} {past : List Entry} {h h' : rules.History}
    (r : Reached start past h) (a b : List rules.Entry) (ha : applyAll h a = ok (.Ok h')) :
    applyAll h (a ++ b) = applyAll h' b := by
  induction a generalizing past h with
  | nil => rw [same_ok.mp ha]; rfl
  | cons e a ih =>
    obtain ⟨⟨x, h''⟩, hx⟩ := apply_total r e
    rw [List.cons_append]
    simp only [applyAll, hx, bind_ok] at ha ⊢
    cases x with
    | Ok _ => exact ih (r.applied hx) ha
    | Err _ => simp at ha

theorem reached_all {start : Ckpt} {past : List Entry} {h h' : rules.History}
    (r : Reached start past h) (es : List rules.Entry) (ha : applyAll h es = ok (.Ok h')) :
    Reached start (past ++ es.map View.entry) h' := by
  induction es generalizing past h with
  | nil => rw [← same_ok.mp ha]; simpa using r
  | cons e es ih =>
    obtain ⟨⟨x, h''⟩, hx⟩ := apply_total r e
    simp only [applyAll, hx, bind_ok] at ha
    cases x with
    | Ok _ => simpa using ih (r.applied hx) ha
    | Err _ => simp at ha

theorem messages_newest (start : Ckpt) (before after : List Entry) (c : Ckpt) :
    messages start (before ++ .checkpoint c :: after) = messages c after := by
  simp [messages]

/-- Without a checkpoint `replay` applies every entry to a new history. -/
theorem replay_iff_none {all : Slice rules.Entry} {h₀ : rules.History}
    (new : rules.History.new = ok h₀) (none : ∀ e ∈ all.val, Refine.isCheckpoint e = false)
    (h : rules.History) :
    rules.replay all = ok (.Ok h) ↔ applyAll h₀ all.val = ok (.Ok h) := by
  refine ⟨fun r => ?_, replay_legal new⟩
  obtain ⟨h', ha⟩ := (applyAll_exact new _).mpr ((replay_exact_without none).mp ⟨h, r⟩)
  exact same_ok.mp ((replay_legal new ha).symm.trans r) ▸ ha

/-- With one it applies what follows the newest to that. -/
theorem replay_iff_some {all : Slice rules.Entry} {before after : List rules.Entry}
    {c : rules.Checkpoint} (split : all.val = before ++ .Checkpoint c :: after)
    (newest : ∀ e ∈ after, Refine.isCheckpoint e = false) (h : rules.History) :
    rules.replay all = ok (.Ok h) ↔
      ∃ h₁, rules.History.restore c = ok (.Ok h₁) ∧ applyAll h₁ after = ok (.Ok h) := by
  rcases replay_suffix split newest with ⟨h', h1, h₁, h2, h3⟩ | ⟨⟨e, h1⟩, h2⟩
  · rw [h1]
    constructor
    · intro e; exact ⟨h₁, h2, same_ok.mp e ▸ h3⟩
    · rintro ⟨x, g1, g2⟩
      rw [h2, same_ok] at g1
      rw [← g1, h3, same_ok] at g2
      rw [g2]
  · rw [h1]
    constructor
    · intro e; simp at e
    · rintro ⟨x, g1, g2⟩
      rcases h2 with ⟨rule, h2⟩ | ⟨h₁, rule, h2, h3⟩
      · simp [h2] at g1
      · rw [h2, same_ok] at g1
        simp [← g1, h3] at g2

/-- What `replay` gives for a journal is a history that was reached, and what follows it is applied
to that. -/
theorem replay_continues {before : Slice rules.Entry} {p : rules.History}
    (r : rules.replay before = ok (.Ok p)) :
    (∃ start past, Reached start past p ∧
        messages start past = messages .empty (before.val.map View.entry)) ∧
      ∀ (all : Slice rules.Entry) (after : List rules.Entry), all.val = before.val ++ after →
        (∀ e ∈ after, Refine.isCheckpoint e = false) → ∀ h,
        (rules.replay all = ok (.Ok h) ↔ applyAll p after = ok (.Ok h)) := by
  rcases newest_split before.val with none | ⟨b, c, a, split, newest⟩
  · obtain ⟨h₀, new, -⟩ := Refine.new
    have ha := (replay_iff_none new none p).mp r
    refine ⟨⟨_, _, reached_all (.new new) _ ha, rfl⟩, fun all after e none' h => ?_⟩
    rw [replay_iff_none new (by simpa [e, or_imp, forall_and] using ⟨none, none'⟩), e,
      applyAll_append (.new new) _ _ ha]
  · obtain ⟨h₁, hr, ha⟩ := (replay_iff_some split newest p).mp r
    refine ⟨⟨_, _, reached_all (.restored hr) _ ha, ?_⟩, fun all after e newest' h => ?_⟩
    · rw [split, List.map_append, List.map_cons]
      exact (messages_newest ..).symm
    · rw [replay_iff_some (before := b) (c := c) (after := a ++ after) (by simp [e, split])
        (by simpa [or_imp, forall_and] using ⟨newest, newest'⟩)]
      constructor
      · rintro ⟨x, g1, g2⟩
        rw [hr, same_ok] at g1
        rwa [← g1, applyAll_append (.restored hr) _ _ ha] at g2
      · intro g
        exact ⟨h₁, hr, by rwa [applyAll_append (.restored hr) _ _ ha]⟩

/-- Such a checkpoint changes nothing about a journal, whatever follows. `before` is the journal up
to it, and `p` what `replay` gives for that. With the checkpoint `replay` gives what it gives
without, and one is legal if the other is. -/
theorem instructed_replays {before all all' : Slice rules.Entry} {after : List rules.Entry}
    {p : rules.History} {system : Msg} {c : rules.Checkpoint}
    (without : all.val = before.val ++ after)
    (inserted : all'.val = before.val ++ .Checkpoint c :: after)
    (r : rules.replay before = ok (.Ok p))
    (i : Instructed p (messages .empty (before.val.map View.entry)) system c) :
    (∀ h, rules.replay all = ok (.Ok h) ↔ rules.replay all' = ok (.Ok h)) ∧
      (Legal (all.val.map View.entry) ↔ Legal (all'.val.map View.entry)) := by
  obtain ⟨⟨start, past, reached, hm⟩, continues⟩ := replay_continues r
  obtain ⟨-, taken⟩ := instructed_accepted reached (hm.symm ▸ i)
  have restored : rules.History.restore c = ok (.Ok p) := by
    rcases Refine.apply (reached_facts reached).1 (.Checkpoint c) with ⟨p', ha, hn, -⟩ | ⟨_, ha, -⟩
    · simp only [taken, ok.injEq, Prod.mk.injEq, true_and] at ha
      subst ha
      obtain ⟨x, hx, hv⟩ := Refine.restore c
      rw [St.restore_of_replace hn] at hv
      cases x with
      | Ok p' => rw [hx, history_ext (Except.ok.inj hv)]
      | Err e => cases hv
    · simp [taken] at ha
  constructor
  · intro h
    rcases newest_split after with none | ⟨b, c', a, rfl, newest⟩
    · rw [continues all after without none, replay_iff_some inserted none]
      exact ⟨fun g => ⟨p, restored, g⟩, fun ⟨x, g1, g2⟩ => by
        rw [restored, same_ok] at g1; rwa [g1]⟩
    · exact replay_ignores_before (c := c') (before := before.val ++ b)
        (before' := before.val ++ .Checkpoint c :: b) (by simp [without]) (by simp [inserted])
        newest h
  · obtain ⟨h₀, new, -⟩ := Refine.new
    have key : Legal (before.val.map View.entry) → applyAll h₀ before.val = ok (.Ok p) := by
      intro l
      obtain ⟨p', ha⟩ := (applyAll_exact new _).mpr l
      exact same_ok.mp ((replay_legal new ha).symm.trans r) ▸ ha
    have same : Legal (before.val.map View.entry) →
        applyAll h₀ all'.val = applyAll h₀ all.val := by
      intro l
      rw [without, inserted, applyAll_append (.new new) _ _ (key l),
        applyAll_append (.new new) _ _ (key l)]
      simp only [applyAll, taken, bind_ok]
      rfl
    constructor
    · intro l
      have l' : Legal (before.val.map View.entry) := by
        rw [without, List.map_append] at l
        exact l.prefix
      rw [← applyAll_exact new, same l', applyAll_exact new]
      exact l
    · intro l
      have l' : Legal (before.val.map View.entry) := by
        rw [inserted, List.map_append] at l
        exact l.prefix
      rw [← applyAll_exact new, ← same l', applyAll_exact new]
      exact l

end History
