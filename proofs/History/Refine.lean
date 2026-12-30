import History.Exact
import History.Loops
import History.View

/-!
# The translated code computes the model

One lemma for each function of `ids.rs` and `rules.rs`, named after it. Each says that the function
returns, which rules out panics, overflow and divergence, and what it returns.
-/

open Aeneas Aeneas.Std Result ControlFlow
open harness_kernel

namespace History.Refine

open History.Loops

-- It turns `a ≠ b` on machine integers into `a.val ≠ b.val`, which hides ids from `List` lemmas.
attribute [-simp] UScalar.neq_to_neq_val

/-! ### Ids -/

theorem mem_ids {x : U64} {l : List U64} : x.val ∈ View.ids l ↔ x ∈ l := by
  simp only [View.ids, List.mem_map]
  constructor
  · rintro ⟨y, hy, h⟩
    exact UScalar.eq_of_val_eq h ▸ hy
  · exact fun h => ⟨x, h, rfl⟩

@[simp] theorem ids_nil : View.ids [] = [] := rfl

@[simp] theorem ids_cons (x : U64) (l : List U64) : View.ids (x :: l) = x.val :: View.ids l := rfl

@[simp] theorem ids_append (a b : List U64) : View.ids (a ++ b) = View.ids a ++ View.ids b := by
  simp [View.ids]

@[simp] theorem ids_eq_nil {l : List U64} : View.ids l = [] ↔ l = [] := by simp [View.ids]

@[simp] theorem ids_length (l : List U64) : (View.ids l).length = l.length := by simp [View.ids]

theorem ids_without (l : List U64) (id : U64) :
    View.ids (l.filter (· ≠ id)) = St.without (View.ids l) id.val := by
  induction l with
  | nil => rfl
  | cons x xs ih =>
    have hx : x = id ↔ x.val = id.val := ⟨fun h => h ▸ rfl, UScalar.eq_of_val_eq⟩
    by_cases h : x = id
    · subst h; simpa [St.without] using ih
    · have h' := mt hx.mpr h
      simpa [St.without, h, h'] using ih

theorem ids_injective {a b : List U64} (h : View.ids a = View.ids b) : a = b :=
  List.map_injective_iff.mpr (fun _ _ => UScalar.eq_of_val_eq) h

theorem has (list : Slice U64) (id : U64) :
    ids.has list id = ok (decide (id ∈ list.val)) := by
  obtain ⟨b, hb, hp⟩ := loop_iter (S := Unit) (fun it _ => it)
    (body := fun it => ids.has_loop.body id it)
    (inv := fun l _ => id ∈ list.val ↔ id ∈ l) (post := fun b => b = decide (id ∈ list.val))
    (nil := by
      intro it _ hr hi
      exact ⟨false, by simp [ids.has_loop.body, next_nil hr], by simpa using hi⟩)
    (cons := by
      intro it _ x xs hr hi
      obtain ⟨it', hn, hr'⟩ := next_cons hr
      by_cases hx : x = id
      · exact .inr ⟨true, by simp [ids.has_loop.body, hn, hx], by simp [hi, hx]⟩
      · exact .inl ⟨it', (), by simp [ids.has_loop.body, hn, hx], hr',
          by simpa [Ne.symm hx] using hi⟩)
    (it := ⟨list, 0⟩) (st := ()) (by simp [rest_iter])
  subst hp
  simpa [ids.has, ids.has_loop, core.slice.Slice.iter] using hb

theorem without (list : Slice U64) (id : U64) :
    ∃ v, ids.without list id = ok v ∧ v.val = list.val.filter (· ≠ id) := by
  obtain ⟨v, hv, hp⟩ := loop_iter (fun it kept => (it, kept))
    (body := fun (it, kept) => ids.without_loop.body id it kept)
    (inv := fun l kept => kept.val.length + l.length ≤ Usize.max ∧
      list.val.filter (· ≠ id) = kept.val ++ l.filter (· ≠ id))
    (post := fun v => v.val = list.val.filter (· ≠ id))
    (nil := by
      intro it kept hr hi
      exact ⟨kept, by simp [ids.without_loop.body, next_nil hr], by rw [hi.2]; simp⟩)
    (cons := by
      intro it kept x xs hr ⟨hl, hi⟩
      obtain ⟨it', hn, hr'⟩ := next_cons hr
      simp only [List.length_cons] at hl
      left
      by_cases hx : x = id
      · exact ⟨it', kept, by simp [ids.without_loop.body, hn, hx], hr', by omega,
          by simpa [hx] using hi⟩
      · obtain ⟨w, hw, hwv⟩ := push kept x (by omega)
        refine ⟨it', w, by simp [ids.without_loop.body, hn, hx, hw], hr', ?_, ?_⟩
        · simp only [hwv, List.length_append, List.length_cons, List.length_nil]; omega
        · rw [hi, hwv]; simp [hx])
    (it := ⟨list, 0⟩) (st := alloc.vec.Vec.new U64)
    (by simp [rest_iter])
  exact ⟨v, by simpa [ids.without, ids.without_loop, core.slice.Slice.iter] using hv, hp⟩

theorem distinct (calls : Slice U64) :
    rules.distinct calls = ok (decide (View.ids calls.val).Nodup) := by
  obtain ⟨b, hb, hp⟩ := loop_iter (fun it seen => (it, seen))
    (body := fun (it, seen) => rules.distinct_loop.body it seen)
    (inv := fun l seen => seen.val ++ l = calls.val ∧ (View.ids seen.val).Nodup)
    (post := fun b => b = decide (View.ids calls.val).Nodup)
    (nil := by
      intro it seen hr ⟨h1, h2⟩
      refine ⟨true, by simp [rules.distinct_loop.body, next_nil hr], ?_⟩
      rw [List.append_nil] at h1
      simp [← h1, h2])
    (cons := by
      intro it seen x xs hr ⟨h1, h2⟩
      obtain ⟨it', hn, hr'⟩ := next_cons hr
      by_cases hx : x ∈ seen.val
      · refine .inr ⟨false, by simp [rules.distinct_loop.body, hn, has, hx], ?_⟩
        rw [← h1, eq_comm, decide_eq_false_iff_not, ids_append, List.nodup_append]
        exact fun h => h.2.2 _ (mem_ids.mpr hx) x.val (by simp) rfl
      · have hlen : seen.val.length < Usize.max := by
          have := calls.property
          rw [← h1] at this
          simp only [List.length_append, List.length_cons] at this
          omega
        obtain ⟨w, hw, hwv⟩ := push seen x hlen
        refine .inl ⟨it', w, by simp [rules.distinct_loop.body, hn, has, hx, hw], hr', ?_, ?_⟩
        · rw [hwv, ← h1]; simp
        · rw [hwv, ids_append, List.nodup_append]
          refine ⟨h2, by simp, ?_⟩
          intro a ha b hb hab
          simp only [ids_cons, ids_nil, List.mem_singleton] at hb
          exact hx (mem_ids.mp (hb ▸ hab ▸ ha)))
    (it := ⟨calls, 0⟩) (st := alloc.vec.Vec.new U64) (by simp [rest_iter])
  subst hp
  simpa [rules.distinct, rules.distinct_loop, core.slice.Slice.iter] using hb

/-! ### Roles and small functions -/

@[simp] theorem role_eq (a b : rules.Role) :
    rules.Role.Insts.CoreCmpPartialEqRole.eq a b = ok (decide (View.role a = View.role b)) := by
  cases a <;> cases b <;>
    simp [rules.Role.Insts.CoreCmpPartialEqRole.eq, rules.Role.read_discriminant, View.role]

@[simp] theorem role_ne (a b : rules.Role) :
    core.cmp.PartialEq.ne.trait_default rules.Role.Insts.CoreCmpPartialEqRole a b
      = ok (decide (View.role a ≠ View.role b)) := by
  simp [core.cmp.PartialEq.ne.trait_default, core.cmp.PartialEq.ne.default]

@[simp] theorem is_empty {T : Type} (v : alloc.vec.Vec T) :
    alloc.vec.Vec.is_empty v = ok (decide (v.val = [])) := by
  simp [alloc.vec.Vec.is_empty]

@[simp] theorem clone (h : rules.History) :
    rules.History.Insts.CoreCloneClone.clone h = ok h := by
  simp [rules.History.Insts.CoreCloneClone.clone, lift]

theorem ends_in_assistant (messages : Slice rules.Message) :
    rules.ends_in_assistant messages =
      ok (decide (St.endsInAssistant (messages.val.map View.message))) := by
  unfold rules.ends_in_assistant
  by_cases h : messages.val = []
  · simp [h, St.endsInAssistant]
  · have hpos : 0 < messages.val.length := List.length_pos_iff.mpr h
    obtain ⟨i, hi, hiv⟩ := ok_of_spec
      (Usize.sub_spec (x := Slice.len messages) (y := 1#usize) (by scalar_tac))
    have hlt : i.val < messages.val.length := by scalar_tac
    obtain ⟨m, hm, hmv⟩ := ok_of_spec (Slice.index_usize_spec messages i (by scalar_tac))
    have hlast : messages.val.getLast? = some m := by
      rw [List.getLast?_eq_getElem?, hmv]
      have : messages.val.length - 1 = i.val := by scalar_tac
      rw [this, List.getElem?_eq_getElem hlt]
    by_cases hr : View.role m.role = .assistant <;>
      simp [h, hi, hm, St.endsInAssistant, List.getLast?_map, hlast, View.message, hr,
        show View.role .Assistant = .assistant from rfl]

/-! ### The history's functions -/

theorem answer (h : rules.History) (results : Slice U64) :
    ∃ r, rules.History.answer h results = ok r ∧
      View.result r = (View.history h).answer (View.ids results.val) := by
  by_cases he : results.val = []
  · exact ⟨.Err .EmptyToolMessage, by simp [rules.History.answer, he],
      by simp [St.answer, he, View.result, View.rule]⟩
  obtain ⟨r, hr, hp⟩ := loop_iter (fun it (st : alloc.vec.Vec U64 × alloc.vec.Vec U64) => (it, st))
    (body := fun (it, opened, parked) =>
      rules.History.answer_loop.body h.turns it opened parked)
    (inv := fun l st =>
      St.close (View.ids results.val) (View.ids h.open.val) (View.ids h.parked.val) =
        St.close (View.ids l) (View.ids st.1.val) (View.ids st.2.val))
    (post := fun r => View.result r = (View.history h).answer (View.ids results.val))
    (nil := by
      intro it st hn hi
      refine ⟨.Ok ⟨st.1, st.2, h.turns, false, false, false⟩,
        by simp [rules.History.answer_loop.body, next_nil hn], ?_⟩
      simp [St.answer, he, View.history, hi, St.close, View.result])
    (cons := by
      intro it st x xs hn hi
      obtain ⟨it', hn, hr'⟩ := next_cons hn
      by_cases hx : x ∈ st.1.val
      · obtain ⟨o, ho, hov⟩ := without st.1.deref x
        obtain ⟨p, hp, hpv⟩ := without st.2.deref x
        rw [deref_val] at hov hpv
        refine .inl ⟨it', (o, p), by simp [rules.History.answer_loop.body, hn, has, hx, ho, hp],
          hr', ?_⟩
        rw [hi, hov, hpv, ids_without, ids_without]
        simp [St.close, mem_ids, hx]
      · refine .inr ⟨.Err .OrphanResult, by simp [rules.History.answer_loop.body, hn, has, hx], ?_⟩
        simp [St.answer, he, View.history, hi, St.close, mem_ids, hx, View.result, View.rule])
    (it := ⟨results, 0⟩) (st := (h.open, h.parked)) (by rw [rest_iter])
  exact ⟨r, by
    simpa [rules.History.answer, he, rules.History.answer_loop, core.slice.Slice.iter] using hr, hp⟩

theorem append (h : rules.History) (m : rules.Message) (reply : Bool) :
    ∃ r, rules.History.append h m reply = ok r ∧
      View.result r = (View.history h).append (View.message m) reply := by
  obtain ⟨ra, hra, hva⟩ := answer h m.results.deref
  rw [deref_val] at hva
  have huses := distinct m.uses.deref
  rw [deref_val] at huses
  have hmax : h.turns = core.num.U32.MAX ↔ h.turns.val = maxTurns := by
    constructor
    · intro e; rw [e]; rfl
    · intro e; exact UScalar.eq_of_val_eq e
  have hval : U32.rMax = maxTurns := rfl
  have hadd : h.turns ≠ core.num.U32.MAX →
      ∃ t, h.turns + 1#u32 = ok t ∧ t.val = h.turns.val + 1 := by
    intro hn
    have : h.turns.val ≠ maxTurns := mt hmax.mpr hn
    obtain ⟨t, ht, hv⟩ := ok_of_spec (U32.add_spec (x := h.turns) (y := 1#u32) (by
      unfold maxTurns at this; scalar_tac))
    exact ⟨t, ht, by simpa using hv⟩
  have hrole : (View.message m).role = View.role m.role := rfl
  have hmu : (View.message m).uses = View.ids m.uses.val := rfl
  have hmr : (View.message m).results = View.ids m.results.val := rfl
  have hro : View.role .Assistant = .assistant := rfl
  have hrt : View.role .Tool = .tool := rfl
  unfold rules.History.append St.append
  simp only [role_ne, role_eq, is_empty, bind_ok, hra, huses, clone_ids, hrole, hmu, hmr, hro, hrt,
    ← hva]
  generalize View.role m.role = role
  by_cases h1 : role = .assistant
  · subst h1
    by_cases h2 : h.open.val = [] <;> by_cases h3 : m.results.val = [] <;>
      by_cases h4 : (View.ids m.uses.val).Nodup <;> by_cases h5 : h.turns = core.num.U32.MAX
    all_goals first
      | (obtain ⟨t, ht, htv⟩ := hadd h5
         simp [h2, h3, h4, h5, ht, htv, mt hmax.mpr h5, View.history, View.result, View.rule])
      | simp [h2, h3, h4, h5, hval, View.history, View.result, View.rule]
  · by_cases h2 : reply = true
    · simp [h1, h2, View.result, View.rule]
    by_cases h3 : m.uses.val = []
    · by_cases h4 : role = .tool
      · simp [h2, h3, h4]
      by_cases h5 : h.open.val = [] <;> by_cases h6 : m.results.val = [] <;>
        simp [h1, h2, h3, h4, h5, h6, View.history, View.result, View.rule]
    · simp [h1, h2, h3, View.result, View.rule]

theorem new : ∃ h, rules.History.new = ok h ∧ View.history h = .new :=
  ⟨_, rfl, rfl⟩

theorem restore (c : rules.Checkpoint) :
    ∃ r, rules.History.restore c = ok r ∧ View.result r = St.restore (View.checkpoint c) := by
  obtain ⟨h0, hnew, hview⟩ := new
  have key : St.restore (View.checkpoint c) =
      match St.appendAll (c.messages.val.map View.message) .new with
      | .ok s => St.finish (View.checkpoint c) s
      | .error r => .error r := rfl
  obtain ⟨r, hr, hp⟩ := loop_iter (fun it (h : rules.History) => (it, h))
    (body := fun (it, h) =>
      rules.History.restore_loop.body c.messages c.turns c.reply c.interrupted it h)
    (inv := fun l h => St.appendAll (c.messages.val.map View.message) .new =
      St.appendAll (l.map View.message) (View.history h))
    (post := fun r => View.result r = St.restore (View.checkpoint c))
    (nil := by
      intro it h hn hi
      simp only [rules.History.restore_loop.body, next_nil hn, bind_ok, is_empty, key, hi,
        List.map_nil, St.appendAll, St.finish, ends_in_assistant, deref_val]
      have hlt : h.turns > c.turns ↔ (View.history h).turns > (View.checkpoint c).turns := by
        simp [View.history, View.checkpoint]
      have hm : (View.checkpoint c).messages = c.messages.val.map View.message := rfl
      have hrep : (View.checkpoint c).reply = c.reply := rfl
      simp only [← hlt, hm, hrep]
      have hz : c.turns = 0#u32 ↔ c.turns.val = 0 :=
        ⟨fun e => by rw [e]; rfl, fun e => UScalar.eq_of_val_eq e⟩
      by_cases h4 : St.endsInAssistant (c.messages.val.map View.message) <;> simp only [h4] <;>
        by_cases h1 : h.open.val = [] <;> by_cases h2 : h.turns > c.turns <;>
        by_cases h3 : c.reply = true <;> by_cases h5 : c.messages.val = [] <;>
        by_cases h6 : c.turns.val = 0 <;>
        simp [h1, h2, h3, h5, h6, hz, View.history, View.checkpoint, View.result, View.rule])
    (cons := by
      intro it h m ms hn hi
      obtain ⟨it', hn, hr'⟩ := next_cons hn
      obtain ⟨r, ha, hv⟩ := append h m false
      cases r with
      | Ok h' =>
        refine .inl ⟨it', h', ?_, hr', ?_⟩
        · simp [rules.History.restore_loop.body, hn, ha, core.result.Result.Insts.CoreOpsTry.branch]
        · rw [hi, List.map_cons, St.appendAll, ← hv]
          rfl
      | Err e =>
        refine .inr ⟨.Err e, ?_, ?_⟩
        · simp [rules.History.restore_loop.body, hn, ha, core.result.Result.Insts.CoreOpsTry.branch,
            core.result.Result.Insts.CoreOpsTry_traitFromResidualResult.from_residual]
        · rw [key, hi, List.map_cons, St.appendAll, ← hv]
          rfl)
    (it := ⟨c.messages.deref, 0⟩) (st := h0) (by rw [rest_iter, hview, deref_val])
  exact ⟨r, by
    simpa [rules.History.restore, rules.History.restore_loop, core.slice.Slice.iter, hnew] using hr,
    hp⟩

theorem replace (h : rules.History) (c : rules.Checkpoint) :
    ∃ r, rules.History.replace h c = ok r ∧
      View.result r = (View.history h).replace (View.checkpoint c) := by
  obtain ⟨r, hr, hv⟩ := restore c
  have ht : c.turns = h.turns ↔ (View.checkpoint c).turns = (View.history h).turns :=
    ⟨fun e => by simp [View.checkpoint, View.history, e], UScalar.eq_of_val_eq⟩
  have h1 : (View.history h).opened = View.ids h.open.val := rfl
  have h2 : (View.history h).empty = h.empty := rfl
  have h3 : (View.history h).reply = h.reply := rfl
  have h4 : (View.history h).interrupted = h.interrupted := rfl
  have h5 : (View.checkpoint c).messages = c.messages.val.map View.message := rfl
  have h6 : (View.checkpoint c).reply = c.reply := rfl
  have h7 : (View.checkpoint c).interrupted = c.interrupted := rfl
  unfold rules.History.replace St.replace
  simp only [is_empty, bind_ok, hr, ← hv, ne_eq, ← ht, h1, h2, h3, h4, h5, h6, h7]
  by_cases c1 : h.open.val = [] <;> by_cases c2 : c.messages.val = [] <;>
    by_cases c3 : c.turns = h.turns <;> by_cases c4 : c.reply = h.reply <;>
    by_cases c5 : c.interrupted = h.interrupted <;> cases c6 : h.empty <;>
    simp [c1, c2, c3, c4, c5, View.result, View.rule]

/-- Parking a call adds its id to a `Vec`, which needs room for one more. `room_of_means` shows that
a history built by entries always has it. -/
def Room (h : rules.History) : rules.Entry → Prop
  | .Parked call => call ∈ h.open.val → call ∉ h.parked.val → h.parked.val.length < Usize.max
  | _ => True

theorem after (h : rules.History) (e : rules.Entry) (room : Room h e) :
    ∃ r, rules.History.after h e = ok r ∧
      View.result r = (View.history h).next (View.entry e) := by
  cases e with
  | Spawned b => exact ⟨.Ok h, by simp [rules.History.after], rfl⟩
  | Record => exact ⟨.Ok h, by simp [rules.History.after], rfl⟩
  | Finished c => exact ⟨.Ok h, by simp [rules.History.after], rfl⟩
  | Message m reply => exact append h m reply
  | Checkpoint c => exact replace h c
  | Interrupted note =>
    by_cases ho : h.open.val = []
    · exact ⟨.Ok { h with interrupted := true }, by simp [rules.History.after, ho],
        by simp [View.result, View.history, View.entry, St.next, ho]⟩
    · exact ⟨.Err .Unanswered, by simp [rules.History.after, ho],
        by simp [View.result, View.rule, View.history, View.entry, St.next, ho]⟩
  | Parked call =>
    by_cases h1 : call ∈ h.open.val
    · by_cases h2 : call ∈ h.parked.val
      · exact ⟨.Err .CannotPark, by simp [rules.History.after, has, h1, h2],
          by simp [View.result, View.rule, View.history, View.entry, St.next, mem_ids, h2]⟩
      · obtain ⟨p, hp, hv⟩ := push h.parked call (room h1 h2)
        exact ⟨.Ok { h with parked := p }, by simp [rules.History.after, has, h1, h2, hp],
          by simp [View.result, View.history, View.entry, St.next, mem_ids, h1, h2, hv]⟩
    · exact ⟨.Err .CannotPark, by simp [rules.History.after, has, h1],
        by simp [View.result, View.rule, View.history, View.entry, St.next, mem_ids, h1]⟩
  | Unparked call =>
    by_cases h1 : call ∈ h.parked.val
    · obtain ⟨p, hp, hv⟩ := without h.parked.deref call
      rw [deref_val] at hv
      exact ⟨.Ok { h with parked := p }, by simp [rules.History.after, has, h1, hp],
        by simp only [View.result, View.history, View.entry, St.next, mem_ids, h1, hv, ids_without,
            not_true_eq_false, ite_false]⟩
    · exact ⟨.Err .CannotUnpark, by simp [rules.History.after, has, h1],
        by simp [View.result, View.rule, View.history, View.entry, St.next, mem_ids, h1]⟩

theorem check_eq (h : rules.History) (e : rules.Entry) {r}
    (hr : rules.History.after h e = ok r) :
    rules.History.check h e = ok (match r with | .Ok _ => .Ok () | .Err rule => .Err rule) := by
  cases r <;> simp [rules.History.check, hr]

theorem apply_eq (h : rules.History) (e : rules.Entry) {r}
    (hr : rules.History.after h e = ok r) :
    rules.History.apply h e =
      ok (match r with | .Ok h' => (.Ok (), h') | .Err rule => (.Err rule, h)) := by
  cases r <;> simp [rules.History.apply, hr, core.result.Result.Insts.CoreOpsTry.branch,
    core.result.Result.Insts.CoreOpsTry_traitFromResidualResult.from_residual]

/-! ### Histories built by entries -/

theorem counted (e : rules.Entry) : (View.entry e).Counted := by
  cases e with
  | Checkpoint c =>
    have : c.turns.val ≤ maxTurns := by unfold maxTurns; scalar_tac
    exact this
  | _ => trivial

/-- No more calls are parked than are open, so there is room to park one that is not. -/
theorem room_of_means {start : Ckpt} {es : List Entry} {h : rules.History}
    (m : Means start es (View.history h)) (e : rules.Entry) : Room h e := by
  cases e with
  | Parked call =>
    intro h1 h2
    have hsub : (View.ids (call :: h.parked.val)).Nodup := by
      rw [ids_cons, List.nodup_cons, mem_ids]
      exact ⟨h2, m.parkedDistinct⟩
    have hle := hsub.length_le_of_subset (l₂ := View.ids h.open.val) (by
      intro x hx
      rw [ids_cons, List.mem_cons] at hx
      rcases hx with rfl | hx
      · exact mem_ids.mpr h1
      · exact m.parkedOpen x hx)
    have := h.open.property
    simp only [ids_length, List.length_cons] at hle
    omega
  | _ => trivial

/-- `append` on a history built by entries, as `Message` entries and the kernel use it. -/
theorem append_step {start : Ckpt} {es : List Entry} {h : rules.History}
    (m : Means start es (View.history h)) (msg : rules.Message) (reply : Bool) :
    (∃ h', rules.History.append h msg reply = ok (.Ok h') ∧
        Allowed start es (.message (View.message msg) reply) ∧
        Means start (es ++ [.message (View.message msg) reply]) (View.history h')) ∨
      ∃ rule, rules.History.append h msg reply = ok (.Err rule) ∧
        ¬ Allowed start es (.message (View.message msg) reply) := by
  obtain ⟨r, hr, hv⟩ := append h msg reply
  have ha := append_agrees m (View.message msg) reply
  rw [← hv] at ha
  cases r with
  | Ok h' => exact .inl ⟨h', hr, ha⟩
  | Err rule => exact .inr ⟨rule, hr, ha⟩

/-- `replace` on a history built by entries. -/
theorem replace_step {start : Ckpt} {es : List Entry} {h : rules.History}
    (m : Means start es (View.history h)) (c : rules.Checkpoint) :
    (∃ h', rules.History.replace h c = ok (.Ok h') ∧
        Allowed start es (.checkpoint (View.checkpoint c)) ∧
        Means start (es ++ [.checkpoint (View.checkpoint c)]) (View.history h')) ∨
      ∃ rule, rules.History.replace h c = ok (.Err rule) ∧
        ¬ Allowed start es (.checkpoint (View.checkpoint c)) := by
  obtain ⟨r, hr, hv⟩ := replace h c
  have ha := replace_agrees m (View.checkpoint c) (counted (.Checkpoint c))
  rw [← hv] at ha
  cases r with
  | Ok h' => exact .inl ⟨h', hr, ha⟩
  | Err rule => exact .inr ⟨rule, hr, ha⟩

/-- `apply` on a history built by entries: it takes an entry that may come next, and otherwise
returns the history as it was. -/
theorem apply {start : Ckpt} {es : List Entry} {h : rules.History}
    (m : Means start es (View.history h)) (e : rules.Entry) :
    (∃ h', rules.History.apply h e = ok (.Ok (), h') ∧
        (View.history h).next (View.entry e) = .ok (View.history h') ∧
        Allowed start es (View.entry e) ∧ Means start (es ++ [View.entry e]) (View.history h')) ∨
      ∃ rule, rules.History.apply h e = ok (.Err rule, h) ∧
        (View.history h).next (View.entry e) = .error (View.rule rule) ∧
        ¬ Allowed start es (View.entry e) := by
  obtain ⟨r, hr, hv⟩ := after h e (room_of_means m e)
  have ha := next_agrees m (View.entry e) (counted e)
  rw [← hv] at ha
  cases r with
  | Ok h' => exact .inl ⟨h', apply_eq h e hr, hv.symm, ha.1, ha.2⟩
  | Err rule => exact .inr ⟨rule, apply_eq h e hr, hv.symm, ha⟩

end History.Refine
