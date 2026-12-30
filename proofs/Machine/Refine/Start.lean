import Machine.Refine.Messages
import Machine.Refine.Stop

/-!
# `start.rs`
-/

open Aeneas Aeneas.Std Result ControlFlow
open harness_kernel

namespace Machine.Refine

open History (Msg St)
open History.Loops

attribute [-simp] UScalar.neq_to_neq_val

variable {past : List Event} {g : kernel.State} {out : alloc.vec.Vec io.Effect}
  {h : Option Held} {n : Nat}

theorem spawn (op : U64) (seed : alloc.vec.Vec rules.Message) (f : Small g out 1)
    (hs : seed.val.length < Usize.max) :
    Gives past (kernel.start.State.spawn g op seed out)
      ((View.state past g out).spawn op.val (View.messages seed)) := by
  have hl := f.lists
  unfold kernel.start.State.spawn State.spawn
  by_cases hp : View.phase g.phase = .new
  · cases h1 : g.stop with
    | some cause => simpa [hp, h1] using told (past := past) op (.Err (.Stopped cause)) f
    | none =>
      rcases check_all_cases g.history seed with ⟨h2, s, h3⟩ | ⟨e, h2, h3⟩
      · obtain ⟨v, h4, h5⟩ := one (⟨.Spawned false, .Agent⟩ : io.Item)
        obtain ⟨w, h6, h7, h8⟩ := give v op seed (by simp [h5]; omega)
        obtain ⟨g', h9, h10⟩ := enqueue (past := past) (out := out)
          (g := { g with phase := .Starting }) w (.Spawned op) (by dsimp only; omega)
        rw [h1] at h9
        refine ⟨g', out, by simp [hp, h1, h2, kernel.agent, h4, h6, h9], ?_⟩
        simp only [state_phase, hp, ne_eq, not_true, ite_false, state_stop, h1, Option.map_none,
          state_history, h3]
        rw [h10, h8]
        simp [View.state, View.items, h5, View.item, History.View.entry, agent, h1]
      · simpa [hp, h1, h2, h3] using told (past := past) op (.Err (.Invalid e)) f
  · simpa [hp] using told (past := past) op (.Err .Closed) f

theorem run (op : U64) (f : Small g out 1) :
    Gives past (kernel.start.State.run g op out) ((View.state past g out).run op.val) := by
  have hl := f.lists
  obtain ⟨w, h1, -, h2⟩ := tell (past := past) (out := out) op (.Ok .Completed) (by omega)
  exact ⟨{ g with phase := .Running }, w, by simp [kernel.start.State.run, h1], by
    rw [h2]; simp [State.run, View.state]⟩

theorem recovered (call : U64) : GivesState past out (kernel.start.State.recovered g call)
    ((View.state past g out).recovered call.val) := by
  unfold kernel.start.State.recovered State.recovered
  cases h1 : g.resume with
  | none => exact ⟨g, by simp, by simp [h1]⟩
  | some r =>
    obtain ⟨v, h2, h3⟩ := History.Refine.without r.recovering.deref call
    rw [deref_val] at h3
    exact ⟨{ g with resume := some { r with recovering := v } }, by simp [h2], by
      simp [h1, View.state, View.resume, h3, ← History.Refine.ids_without]⟩

/-! ### Resuming -/

theorem unanswered (hist : rules.History) :
    ∃ v, kernel.start.State.plan_resume_loop ⟨hist.open.deref, 0⟩ g hist (alloc.vec.Vec.new U64) =
        ok v ∧
      History.View.ids v.val = (History.View.history hist).opened.filter fun c =>
        !(g.keep_parked && decide (c ∈ (History.View.history hist).parked)) := by
  unfold kernel.start.State.plan_resume_loop
  obtain ⟨v, h1, h2, h3⟩ := over_slice (fun it w => (it, w)) id
    (body := fun (it, w) => kernel.start.State.plan_resume_loop.body g hist it w)
    (P := fun w l => w.val.length + l.length ≤ hist.open.val.length ∧
      History.View.ids w.val ++ (History.View.ids l).filter (fun c =>
        !(g.keep_parked && decide (c ∈ (History.View.history hist).parked))) =
      (History.View.history hist).opened.filter fun c =>
        !(g.keep_parked && decide (c ∈ (History.View.history hist).parked)))
    (by intro it w hn _; simp [kernel.start.State.plan_resume_loop.body, hn])
    (by
      intro it it' w x xs hn ⟨h1, h2⟩
      simp only [List.length_cons] at h1
      have := hist.open.property
      obtain ⟨w', h3, h4⟩ := push w x (by omega)
      have hx : x.val ∈ (History.View.history hist).parked ↔ x ∈ hist.parked.val :=
        History.Refine.mem_ids
      by_cases hk : g.keep_parked = true ∧ x ∈ hist.parked.val
      · refine ⟨w, by simp [kernel.start.State.plan_resume_loop.body, hn, hk.1, hk.2,
          rules.History.impl.parked, History.Refine.has], by omega, ?_⟩
        rw [← h2]
        simp [hk.1, hx.mpr hk.2]
      · refine ⟨w', ?_, by simp [h4]; omega, ?_⟩
        · cases hp : g.keep_parked <;>
            simp only [hp, true_and, reduceCtorEq, false_and, not_false_eq_true] at hk <;>
            simp [kernel.start.State.plan_resume_loop.body, hn, hk, hp, rules.History.impl.parked,
              History.Refine.has, h3]
        · have : (g.keep_parked && decide (x.val ∈ (History.View.history hist).parked)) =
              false := by
            simpa [hx] using hk
          rw [h4, ← h2, History.Refine.ids_cons, List.filter_cons, this]
          simp)
    (s := hist.open.deref) (st := alloc.vec.Vec.new U64)
    ⟨by simp, by rw [deref_val]; simp; rfl⟩
  exact ⟨v, h1, by simpa using h3⟩

theorem planResume_recovering {s : State} {op : Nat} {journal : List History.Entry}
    {seed : List Msg} {x : St × Resume} (h : s.planResume op journal seed = .ok x) :
    x.2.recovering.length ≤ x.1.opened.length := by
  unfold State.planResume at h
  split at h
  · simp at h
  · dsimp only at h
    split at h
    · simp at h
    · split at h
      · simp at h
      · simp only [Except.ok.injEq] at h
        subst h
        exact List.length_filter_le _ _

/-- What `plan_resume` returned. -/
def planned : core.result.Result (rules.History × kernel.Resume) rules.Invalid →
    Except (Nat × History.Rule) (St × Resume)
  | .Ok (h, r) => .ok (History.View.history h, View.resume r)
  | .Err e => .error (e.at.val, History.View.rule e.rule)

theorem plan_resume (op : U64) (journal : Slice rules.Entry)
    (seed : alloc.vec.Vec rules.Message) :
    ∃ r, kernel.start.State.plan_resume g op journal seed = ok r ∧
      planned r = (View.state past g out).planResume op.val (journal.val.map History.View.entry)
        (View.messages seed) := by
  unfold kernel.start.State.plan_resume State.planResume
  obtain ⟨r, h1, h2⟩ := replay journal
  cases r with
  | Err e =>
    have h2 : Machine.replay _ = .error (e.at.val, History.View.rule e.rule) := h2.symm
    exact ⟨.Err e, by simp [h1, core.result.Result.Insts.CoreOpsTry.branch,
      core.result.Result.Insts.CoreOpsTry_traitFromResidualResult.from_residual], by
      rw [h2]; rfl⟩
  | Ok hist =>
    have h2 : Machine.replay _ = .ok (History.View.history hist) := h2.symm
    have hm := (replay_agrees (fun e he => by
      obtain ⟨e', -, rfl⟩ := List.mem_map.mp he
      exact History.Refine.counted e') h2).2
    obtain ⟨v, h3, h4⟩ := unanswered (g := g) hist
    rw [h2]
    simp only [state_keepParked, ← h4]
    by_cases hv : v.val = []
    · rcases check_all_cases hist seed with ⟨h5, s, h6⟩ | ⟨e, h5, h6⟩
      · exact ⟨.Ok (hist, ⟨op, seed, v, v⟩), by
          simp [h1, h3, hv, h5, rules.History.impl.open,
              core.result.Result.Insts.CoreOpsTry.branch], by
          simp [hv, h6, planned, View.resume]⟩
      · exact ⟨.Err e, by
          simp [h1, h3, hv, h5, rules.History.impl.open, core.result.Result.Insts.CoreOpsTry.branch,
            core.result.Result.Insts.CoreOpsTry_traitFromResidualResult.from_residual], by
          simp [hv, h6, planned]⟩
    · have he : History.View.entry (.Message ⟨.Tool, alloc.vec.Vec.new U64, v⟩ false) =
        results (History.View.ids v.val) := rfl
      rcases History.Refine.apply hm (.Message ⟨.Tool, alloc.vec.Vec.new U64, v⟩ false) with
        ⟨hist', h5, h6, -, -⟩ | ⟨rule, h5, h6, -⟩
      · rw [he] at h6
        rcases check_all_cases hist' seed with ⟨h7, s, h8⟩ | ⟨e, h7, h8⟩
        · exact ⟨.Ok (hist, ⟨op, seed, v, v⟩), by
            simp [h1, h3, hv, h5, h7, rules.History.impl.open, kernel.results,
              core.result.Result.Insts.CoreOpsTry.branch], by
            simp [hv, h6, h8, planned, View.resume]⟩
        · exact ⟨.Err e, by
            simp [h1, h3, hv, h5, h7, rules.History.impl.open, kernel.results,
              core.result.Result.Insts.CoreOpsTry.branch,
              core.result.Result.Insts.CoreOpsTry_traitFromResidualResult.from_residual], by
            simp [hv, h6, h8, planned]⟩
      · rw [he] at h6
        exact ⟨.Err ⟨0#usize, rule⟩, by
          simp [h1, h3, hv, h5, rules.History.impl.open, kernel.results,
            core.result.Result.Insts.CoreOpsTry.branch], by
          simp [hv, h6, planned]⟩

theorem start_resume (op : U64) (journal : Slice rules.Entry)
    (seed : alloc.vec.Vec rules.Message) (f : Small g out 1)
    (hr : out.val.length + (State.resuming (View.state past g out)
      (journal.val.map History.View.entry)) ≤ Usize.max) :
    Gives past (kernel.start.State.start_resume g op journal seed out)
      ((View.state past g out).startResume op.val (journal.val.map History.View.entry)
        (View.messages seed)) := by
  unfold kernel.start.State.start_resume State.startResume
  by_cases hp : View.phase g.phase = .new
  · cases h1 : g.stop with
    | some cause => simpa [hp, h1] using told (past := past) op (.Err (.Stopped cause)) f
    | none =>
      obtain ⟨r, h2, h3⟩ := plan_resume (past := past) (g := g) (out := out) op journal seed
      cases r with
      | Err e =>
        have h3 : State.planResume _ _ _ _ = .error (e.at.val, History.View.rule e.rule) := h3.symm
        simpa [hp, h1, h2, h3] using told (past := past) op (.Err (.Invalid e)) f
      | Ok x =>
        obtain ⟨hist, r⟩ := x
        have h3 : State.planResume _ _ _ _ = .ok (History.View.history hist, View.resume r) :=
          h3.symm
        have hle : r.recovering.val.length ≤ hist.open.val.length := by
          have := planResume_recovering h3
          simpa [View.resume, History.View.history] using this
        have hr : out.val.length + hist.open.val.length ≤ Usize.max := by
          have := State.planResume_replay h3
          unfold State.resuming at hr
          rw [this] at hr
          simpa [hp, History.View.history] using hr
        obtain ⟨w, h4, h5⟩ := push_slice (fun c : U64 => io.Effect.Recover c)
          (body := fun (it, w) => kernel.start.State.start_resume_loop.body it w)
          (by intro it w hn; simp [kernel.start.State.start_resume_loop.body, hn])
          (by intro it it' w w' x hn hp; simp [kernel.start.State.start_resume_loop.body, hn, hp])
          r.recovering.deref out (by rw [deref_val]; omega)
        have h4 : kernel.start.State.start_resume_loop ⟨r.recovering.deref, 0⟩ out = ok w := h4
        refine ⟨{ g with phase := .Starting, history := hist, resume := some r }, w,
          by simp [hp, h1, h2, h4], ?_⟩
        simp only [state_phase, hp, ne_eq, not_true, ite_false, state_stop, h1, Option.map_none, h3]
        simp [View.state, State.sayAll, View.effects, h5, View.resume, History.View.ids, h1,
          Function.comp_def]
  · simpa [hp] using told (past := past) op (.Err .Closed) f

theorem finish_resume (f : Small g out 1)
    (hr : ∀ r, g.resume = some r → r.seed.val.length + 2 ≤ Usize.max) :
    GivesState past out (kernel.start.State.finish_resume g)
      (View.state past g out).finishResume := by
  have hl := f.lists
  unfold kernel.start.State.finish_resume State.finishResume
  cases h1 : g.resume with
  | none => exact ⟨{ g with resume := none }, by simp [h1], by simp [View.state, h1]⟩
  | some r =>
    by_cases h2 : r.recovering.val = []
    · obtain ⟨v, h3, h4⟩ := one (⟨.Spawned true, .Agent⟩ : io.Item)
      obtain ⟨w, h5, h6, h7⟩ : ∃ w : alloc.vec.Vec io.Item, (if r.answer.val = [] then ok v else
          v.push ⟨.Message ⟨.Tool, alloc.vec.Vec.new U64, r.answer⟩ false, .Recovered⟩) = ok w ∧
          w.val.length ≤ 2 ∧ View.items w = agent (.spawned true) ::
            (if r.answer.val = [] then [] else [⟨results (History.View.ids r.answer.val),
                .recovered⟩]) := by
        by_cases h : r.answer.val = []
        · exact ⟨v, by simp [h], by simp [h4], by simp [h, View.items, h4]; rfl⟩
        · obtain ⟨w, h5, h6⟩ := push v
            ⟨.Message ⟨.Tool, alloc.vec.Vec.new U64, r.answer⟩ false, .Recovered⟩
            (by simp [h4]; scalar_tac)
          exact ⟨w, by simp [h, h5], by simp [h6, h4], by
            simp [h, View.items, h6, h4]; exact ⟨rfl, rfl⟩⟩
      obtain ⟨w', h8, h9, h10⟩ := give w r.op r.seed (by have := hr r h1; omega)
      obtain ⟨g', h11, h12⟩ := enqueue (past := past) (out := out) (g := { g with resume := none })
        w' (.Resumed r.op) (by dsimp only; omega)
      refine ⟨g', ?_, ?_⟩
      · by_cases h : r.answer.val = [] <;> simp only [h, ite_true, ite_false] at h5 <;>
          simp [h1, h2, kernel.agent, h3, h, kernel.drain, core.mem.replace, kernel.results, h5, h8,
            h11]
      · rw [h12, h10, h7]
        simp only [state_resume, h1, Option.map_some]
        simp [View.state, State.resumeItems, View.resume, h2]
    · exact ⟨g, by simp [h1, h2]; rw [← h1], by simp [h1, View.resume, h2]⟩

end Machine.Refine
