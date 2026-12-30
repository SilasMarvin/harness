import Machine.Refine.Calls
import Machine.Refine.Messages
import Machine.Refine.Stop

/-!
# `ops.rs`, but for what drops an operation
-/

open Aeneas Aeneas.Std Result ControlFlow
open harness_kernel

namespace Machine.Refine

open History (Msg St)
open History.Loops

attribute [-simp] UScalar.neq_to_neq_val

variable {past : List Event} {g : kernel.State} {out : alloc.vec.Vec io.Effect}
  {h : Option Held} {n : Nat}

/-- `check` of an entry that parks nothing. -/
theorem check_cases (hist : rules.History) (e : rules.Entry) (he : ∀ c, e ≠ .Parked c) :
    (rules.History.check hist e = ok (.Ok ()) ∧
        ∃ s, (History.View.history hist).next (History.View.entry e) = .ok s) ∨
      ∃ rule, rules.History.check hist e = ok (.Err rule) ∧
        (History.View.history hist).next (History.View.entry e) =
          .error (History.View.rule rule) := by
  obtain ⟨r, h1, h2⟩ := History.Refine.after hist e (by
    cases e <;> first | exact absurd rfl (he _) | trivial)
  have h3 := History.Refine.check_eq hist e h1
  cases r with
  | Ok s => exact .inl ⟨h3, _, h2.symm⟩
  | Err rule => exact .inr ⟨rule, h3, h2.symm⟩

theorem checkpoint (op : U64) (ms : alloc.vec.Vec rules.Message) (f : Small g out 1) :
    Gives past (kernel.ops.State.checkpoint g op ms out)
      ((View.state past g out).checkpoint op.val (View.messages ms)) := by
  unfold kernel.ops.State.checkpoint State.checkpoint
  have he : (View.state past g out).carryOn (View.messages ms) = History.View.entry
    (.Checkpoint ⟨ms, g.history.turns, g.history.reply, g.history.interrupted⟩) := rfl
  rw [he]
  rcases check_cases g.history
    (.Checkpoint ⟨ms, g.history.turns, g.history.reply, g.history.interrupted⟩) (by simp)
    with ⟨h1, s, h2⟩ | ⟨rule, h1, h2⟩
  · obtain ⟨v, h3, h4⟩ := one (⟨.Checkpoint ⟨ms, g.history.turns, g.history.reply,
      g.history.interrupted⟩, .Given op⟩ : io.Item)
    obtain ⟨g', h5, h6⟩ := write_last (past := past) op v (.Ok .Completed) false f
    refine ⟨g', out, by simp [rules.History.impl.turns, rules.History.ends_in_reply,
      rules.History.is_interrupted, h1, h3, h5], ?_⟩
    rw [h6, state_history, h2]
    simp [View.items, h4, View.item]
  · have := end_op (past := past) op (.Err (.Invalid ⟨0#usize, rule⟩)) f
    simpa [rules.History.impl.turns, rules.History.ends_in_reply, rules.History.is_interrupted,
      h1, h2, kernel.invalid, invalid] using this

theorem push_op (op : U64) (ms : alloc.vec.Vec rules.Message) (f : Small g out 1) :
    Gives past (kernel.ops.State.push g op ms out)
      ((View.state past g out).push op.val (View.messages ms)) := by
  unfold kernel.ops.State.push State.push
  rcases check_all_cases g.history ms with ⟨h1, s, h2⟩ | ⟨e, h1, h2⟩
  · rw [state_history, h2]
    by_cases h3 : ms.val = []
    · have := told (past := past) op (.Ok .Completed) f
      simpa [h1, h3, View.messages] using this
    · obtain ⟨w, h4, -, h5⟩ := give (alloc.vec.Vec.new io.Item) op ms (by simp)
      obtain ⟨g', h6, h7⟩ := write_last (past := past) op w (.Ok .Completed) false f
      refine ⟨g', out, by simp [h1, h3, h4, h6], ?_⟩
      rw [h7, h5]
      simp [View.items, View.messages, h3]
  · simpa [h1, h2] using told (past := past) op (.Err (.Invalid e)) f

/-! ### Chains -/

theorem start_context (op : U64) (f : Small g out 1) :
    Gives past (kernel.ops.State.start_chain g op .Context out)
      ((View.state past g out).startContext op.val) := by
  have hl := f.lists
  unfold kernel.ops.State.start_chain State.startContext
  by_cases h1 : g.history.open.val = []
  · obtain ⟨w, h2, -, h3⟩ := push_effect (past := past) (out := out) (.Run op) (by omega)
    refine ⟨{ g with op := .Context op false }, w, by simp [rules.History.impl.open, h1, h2], ?_⟩
    rw [h3]
    simp [History.View.history, h1, View.state]
  · have := told (past := past) op (.Err (.Invalid ⟨0#usize, .Unanswered⟩)) f
    simpa [rules.History.impl.open, h1, History.View.history, kernel.invalid, invalid,
      History.View.rule] using this

theorem start_call (op : U64) (f : Small g out 1) :
    Gives past (kernel.ops.State.start_chain g op .Call out)
      ((View.state past g out).startCall op.val) := by
  have hl := f.lists
  have ht : g.history.turns = core.num.U32.MAX ↔ g.history.turns.val = History.maxTurns :=
    ⟨fun e => by rw [e]; rfl, fun e => UScalar.eq_of_val_eq e⟩
  unfold kernel.ops.State.start_chain State.startCall
  by_cases h1 : g.history.open.val = []
  · by_cases h2 : g.history.turns.val = History.maxTurns
    · have := told (past := past) op (.Err (.Invalid ⟨0#usize, .TurnOverflow⟩)) f
      simpa [rules.History.impl.open, h1, History.View.history, kernel.invalid, invalid,
        rules.History.impl.turns, ht, h2, History.View.rule] using this
    · obtain ⟨w, h3, -, h4⟩ := push_effect (past := past) (out := out) (.Run op) (by omega)
      refine ⟨{ g with op := .Call op false }, w,
        by simp [rules.History.impl.open, h1, h3, rules.History.impl.turns, ht, h2], ?_⟩
      rw [h4]
      simp [History.View.history, h1, h2, View.state]
  · have := told (past := past) op (.Err (.Invalid ⟨0#usize, .Unanswered⟩)) f
    simpa [rules.History.impl.open, h1, History.View.history, kernel.invalid, invalid,
      History.View.rule] using this

theorem start_sample (op : U64) (f : Small g out 1) :
    Gives past (kernel.ops.State.start_chain g op .Sample out)
      ((View.state past g out).startSample op.val) := by
  have hl := f.lists
  obtain ⟨v, h1, h2⟩ := push g.samples ⟨op, false, false⟩ (by omega)
  obtain ⟨w, h3, -, h4⟩ := push_effect (past := past) (out := out) (.Run op) (by omega)
  refine ⟨{ g with samples := v }, w, by simp [kernel.ops.State.start_chain, h1, h3], ?_⟩
  rw [h4]
  simp [View.state, State.startSample, h2, View.sample]

/-- How `begin` starts a chain. -/
theorem start_chain {x : Result (kernel.State × alloc.vec.Vec io.Effect)} {start : State → State}
    (op : U64) (f : Small g out 4) (hx : Gives past x (start (View.state past g out))) :
    Gives past (match g.stop with
        | none => if core.option.Option.is_some g.interrupt then do
            let self1 ← kernel.ops.State.report g op false
            ok (self1, out)
          else x
        | some cause => do
          let out1 ← kernel.tell out op (.Err (.Stopped cause))
          ok (g, out1)) ((View.state past g out).startChain op.val start) := by
  unfold State.startChain
  cases h1 : g.stop with
  | some cause => simpa [h1] using told (past := past) op (.Err (.Stopped cause)) (f.le (by omega))
  | none =>
    cases h2 : g.interrupt with
    | none => simpa [h1, h2] using hx
    | some i => simpa [h1, h2] using (report (past := past) op false f).gives

theorem begin_eq {s : State} (hl : s.landed = none) (op : Nat) (request : Request) :
    s.begin op request = if s.failed = true then s.tell op (.error .journal)
      else match request with
        | .push messages => s.push op messages
        | .checkpoint messages => s.checkpoint op messages
        | .dispatch max =>
          if s.history.opened = [] then s.tell op (.ok .completed)
          else ({ s with op := .dispatch op max } : State).dispatch
        | .context => s.startChain op (·.startContext op)
        | .call => s.startChain op (·.startCall op)
        | .sample => s.startChain op (·.startSample op) := by
  have : ({ s with landed := none } : State) = s := by rw [← hl]
  have h2 : ∀ o, ({ s with op := o, landed := none } : State) = { s with op := o } := fun o => by
    rw [← hl]
  unfold State.begin
  simp only [this, h2]
  cases request <;> rfl

theorem begin_landed (op : U64) (request : io.Request) {messages : List Msg}
    (f : Fits past g out (some ⟨op.val, messages, some (View.request request)⟩) 4)
    (hl : g.landed = none)
    (hp : g.phase = .Running) (free : (View.state past g out).Free (View.request request)) :
    Gives past (kernel.ops.State.begin g op request out)
      ((View.state past g out).begin op.val (View.request request)) := by
  have small := f.small
  have small1 := small.le (by omega : 1 ≤ 4)
  have hg : { g with landed := none } = g := by rw [← hl]
  rw [begin_eq (by simp [hl])]
  unfold kernel.ops.State.begin
  simp only [hg]
  by_cases h1 : g.failed = true
  · rw [ite_eq_left h1, ite_eq_left (c := (View.state past g out).failed = true) h1]
    exact told (past := past) op (.Err .Journal) small1
  · rw [ite_eq_right h1, ite_eq_right (c := (View.state past g out).failed = true) h1]
    cases request with
    | Push ms => exact push_op (past := past) op ms small1
    | Checkpoint ms => exact checkpoint (past := past) op ms small1
    | Context =>
      exact start_chain (start := (·.startContext op.val)) op small (start_context op small1)
    | Call => exact start_chain (start := (·.startCall op.val)) op small (start_call op small1)
    | Sample =>
      exact start_chain (start := (·.startSample op.val)) op small (start_sample op small1)
    | Dispatch max =>
      by_cases h2 : g.history.open.val = []
      · have := told (past := past) op (.Ok .Completed) small1
        simpa [rules.History.impl.open, h2, History.View.history] using this
      · obtain ⟨ps, hl, f⟩ := f
        have a := Act.startDispatch (i := .deliver) 
          (h := ⟨op.val, messages, some (.dispatch max.val)⟩) max.val rfl
          (s := { View.state past g out with pending := ps })
          (by simp [View.state, hp]) (by simpa using h1) free (by simp [View.state, ‹g.landed =
              none›])
          (by simpa [History.View.history] using h2)
        have := dispatch (past := past) (g := { g with op := .Dispatch op max })
          (out := out) ⟨ps, hl, f.free a.one⟩
        have hg : ({ g with op := .Dispatch op max, landed := none } : kernel.State) =
          { g with op := .Dispatch op max } := by rw [← ‹g.landed = none›]
        have h3 : ¬ (View.state past g out).history.opened = [] := by
          simpa [History.View.history] using h2
        simp only [View.request, h3, ite_false]
        obtain ⟨g', o', h4, h5⟩ := this
        exact ⟨g', o', by simpa [rules.History.impl.open, h2, hg] using h4, h5⟩

theorem begin (op : U64) (request : io.Request) {messages : List Msg}
    (f : Fits past { g with landed := none } out
      (some ⟨op.val, messages, some (View.request request)⟩) 4)
    (hp : g.phase = .Running) (free : (View.state past g out).Free (View.request request)) :
    Gives past (kernel.ops.State.begin g op request out)
      ((View.state past g out).begin op.val (View.request request)) :=
  begin_landed (g := { g with landed := none }) op request f rfl hp free

/-- How the end of a chain is taken, once the kernel knows that `op` is that chain. -/
theorem end_chain {x : Result (kernel.State × alloc.vec.Vec io.Effect)} {next : State} (op : U64)
    (text : Bool) (f : Small g out 4) (hx : Gives past x next) :
    Gives past (if g.failed then kernel.ops.State.end g op (.Err .Journal) out
      else match g.stop with
        | none => if core.option.Option.is_some g.interrupt then do
            let self1 ← kernel.ops.State.report g op text
            ok (self1, out)
          else x
        | some cause => kernel.ops.State.end g op (.Err (.Stopped cause)) out)
      ((View.state past g out).endChain op.val text next) := by
  have f1 := f.le (by omega : 1 ≤ 4)
  unfold State.endChain
  cases h0 : g.failed with
  | true => simpa [h0] using end_op (past := past) op (.Err .Journal) f1
  | false =>
    cases h1 : g.stop with
    | some cause => simpa [h0, h1] using end_op (past := past) op (.Err (.Stopped cause)) f1
    | none =>
      cases h2 : g.interrupt with
      | none => simpa [h0, h1, h2] using hx
      | some i => simpa [h0, h1, h2] using (report (past := past) op text f).gives

theorem context_ended (op : U64) (how : io.ContextEnd) (f : Small g out 4) :
    Gives past (kernel.ops.State.context_ended g op how out)
      ((View.state past g out).contextEnded op.val (View.contextEnd how)) := by
  have f1 := f.le (by omega : 1 ≤ 4)
  unfold kernel.ops.State.context_ended State.contextEnded
  cases ho : g.op with
  | Context running cut =>
    have hg : { g with op := .Context running cut } = g := by rw [← ho]
    by_cases hr : running = op
    · subst hr
      have hx : Gives past (match how with
          | .Same => kernel.ops.State.end g running (.Ok .Completed) out
          | .Replace messages => kernel.ops.State.checkpoint g running messages out
          | .Failed => kernel.ops.State.end g running (.Err .Failed) out)
                (match View.contextEnd how with
            | .same => (View.state past g out).endOp running.val (.ok .completed)
            | .replace messages => (View.state past g out).checkpoint running.val messages
            | .failed => (View.state past g out).endOp running.val (.error .failed)) := by
        cases how with
        | Same => exact end_op (past := past) running (.Ok .Completed) f1
        | Replace ms => exact checkpoint (past := past) running ms f1
        | Failed => exact end_op (past := past) running (.Err .Failed) f1
      have := end_chain running false f hx
      cases how <;> simp [ho, hg] at this ⊢ <;> exact this
    · have : ¬ running.val = op.val := fun h => hr (UScalar.eq_of_val_eq h)
      exact ⟨g, out, by simp [hr, hg], by simp [ho, this]⟩
  | _ => exact ⟨g, out, by simp [← ho], by simp [ho]⟩

/-! ### Samples -/

theorem remove_sample (op : U64) : ∃ o v, kernel.ops.State.remove_sample g op =
      ok (o, { g with samples := v }) ∧ v.val.length ≤ g.samples.val.length ∧
      (View.state past g out).removeSample op.val =
        (o, View.state past { g with samples := v } out) := by
  obtain ⟨⟨o, v⟩, h1, h2, h3, h4⟩ := over_slice
    (fun it (st : Option Bool × alloc.vec.Vec kernel.Sample) => (it, st.1, st.2)) id
    (body := fun (it, o, v) => kernel.ops.State.remove_sample_loop.body op it o v)
    (P := fun st l => st.2.val.length + l.length ≤ g.samples.val.length ∧
      (l.map View.sample).foldl (fun found x => if x.op = op.val then some x.cut else found) st.1 =
        (g.samples.val.map View.sample).foldl
          (fun found x => if x.op = op.val then some x.cut else found) none ∧
      st.2.val.map View.sample ++ (l.map View.sample).filter (·.op ≠ op.val) =
        (g.samples.val.map View.sample).filter (·.op ≠ op.val))
    (by intro it st hn _; simp [kernel.ops.State.remove_sample_loop.body, hn])
    (by
      rintro it it' ⟨o, v⟩ x xs hn ⟨h1, h2, h3⟩
      simp only [List.length_cons] at h1
      have := g.samples.property
      obtain ⟨v', h4, h5⟩ := push v x (by omega)
      by_cases hx : x.op = op
      · have hx' : (View.sample x).op = op.val := by rw [← hx]; rfl
        refine ⟨(some x.cut, v), by simp [kernel.ops.State.remove_sample_loop.body, hn, hx],
          by dsimp only; omega, ?_, ?_⟩
        · rw [← h2]; simp only [List.map_cons, List.foldl_cons, hx', ite_true]; rfl
        · rw [← h3]; simp [hx']
      · have hx' : ¬ (View.sample x).op = op.val := fun h => hx (UScalar.eq_of_val_eq h)
        refine ⟨(o, v'), by simp [kernel.ops.State.remove_sample_loop.body, hn, hx, h4],
          by simp [h5]; omega, ?_, ?_⟩
        · rw [← h2]; simp only [List.map_cons, List.foldl_cons, hx', ite_false]
        · rw [← h3]; simp [hx', h5])
    (s := g.samples.deref) (st := (none, alloc.vec.Vec.new kernel.Sample))
    ⟨by simp, by simp, by simp⟩
  have h1 : kernel.ops.State.remove_sample_loop ⟨g.samples.deref, 0⟩ op none
    (alloc.vec.Vec.new kernel.Sample) = ok (o, v) := h1
  refine ⟨o, v, by simp [kernel.ops.State.remove_sample, h1], by simpa using h2, ?_⟩
  simp only [List.map_nil, List.foldl_nil] at h3
  simp only [List.map_nil, List.filter_nil, List.append_nil] at h4
  simp [State.removeSample, ← h3, View.state, h4]

theorem is_sampling (g : kernel.State) (out) (op : U64) : kernel.ops.State.is_sampling g op =
    ok ((View.state past g out).isSampling op.val) := by
  obtain ⟨b, h1, h2⟩ := loop_iter (S := Unit) (fun it _ => it)
    (body := fun it => kernel.ops.State.is_sampling_loop.body op it)
    (inv := fun l _ => (match (l.map View.sample).find? (·.op = op.val) with
      | some x => !x.ended
      | none => false) = (View.state past g out).isSampling op.val)
    (post := fun b => b = (View.state past g out).isSampling op.val)
    (fun it _ h hi => ⟨false, by simp [kernel.ops.State.is_sampling_loop.body, next_nil h],
      by simpa using hi⟩)
    (fun it _ x xs h hi => by
      obtain ⟨it', h1, h2⟩ := next_cons h
      by_cases hx : x.op = op
      · have hx' : (View.sample x).op = op.val := by rw [← hx]; rfl
        refine .inr ⟨!x.ended, by simp [kernel.ops.State.is_sampling_loop.body, h1, hx], ?_⟩
        have h3 : (View.sample x).ended = x.ended := rfl
        rw [← hi]; simp only [List.map_cons, List.find?_cons, hx', decide_true, h3]
      · have hx' : ¬ (View.sample x).op = op.val := fun h => hx (UScalar.eq_of_val_eq h)
        refine .inl ⟨it', (), by simp [kernel.ops.State.is_sampling_loop.body, h1, hx], h2, ?_⟩
        rw [← hi]; simp [hx'])
    (it := ⟨g.samples.deref, 0⟩) (st := ()) (by rw [rest_iter, deref_val]; rfl)
  have h1 : kernel.ops.State.is_sampling_loop ⟨g.samples.deref, 0⟩ op = ok b := h1
  simp [kernel.ops.State.is_sampling, h1, h2]

theorem Small.samples {v : alloc.vec.Vec kernel.Sample} (f : Small g out n)
    (hv : v.val.length ≤ g.samples.val.length) : Small { g with samples := v } out n :=
  ⟨by have := f.lists; dsimp only; omega, f.opened, f.starting⟩

theorem sample_ended (op : U64) (reply : Option rules.Message) (f : Small g out 6) :
    Gives past (kernel.ops.State.sample_ended g op reply out)
      ((View.state past g out).sampleEnded op.val (reply.map History.View.message)) := by
  unfold kernel.ops.State.sample_ended State.sampleEnded
  cases hs : (View.state past g out).isSampling op.val with
  | false => exact ⟨g, out, by simp [is_sampling (past := past) g out, hs], by simp⟩
  | true =>
    obtain ⟨o, v, h1, hv, h2⟩ := remove_sample (past := past) (g := g) (out := out) op
    have f1 := f.samples hv
    obtain ⟨g1, hg⟩ : ∃ g1, { g with samples := v } = g1 := ⟨_, rfl⟩
    rw [hg] at h1 h2 f1
    simp only [is_sampling (past := past) g out, hs, bind_ok, h1, h2, not_true, ite_false, ite_true]
    have told : ∀ e, Gives past (do let w ← kernel.tell out op (.Err e); ok (g1, w))
        ((View.state past g1 out).tell op.val (.error (View.error e))) := by
      intro e
      obtain ⟨w, h3, -, h4⟩ := tell (past := past) (out := out) op (.Err e)
        (by have := f1.lists; omega)
      exact ⟨g1, w, by simp [h3], h4 g1⟩
    have hc : (∃ cut, o = some cut ∧ o.getD false = cut) ∨ o = none ∧ o.getD false = false := by
      cases o <;> simp
    generalize o.getD false = cut at *
    have h0 : ∀ {α} (k : kernel.State × Bool → Result α), (do
        let x ← match o with
          | none => ok (g1, false)
          | some b => ok (g1, b)
        k x) = k (g1, cut) := by
      intro α k
      rcases hc with ⟨c, h, rfl⟩ | ⟨h, rfl⟩ <;> subst h <;> simp
    refine Eq.subst (motive := fun x => Gives past x _) (h0 _).symm ?_
    have reported := (report (past := past) op false (f1.le (by omega : 4 ≤ 6))).gives
    have h6 := push g1.telling op (by have := f1.lists; omega)
    have h7 := push g1.samples ⟨op, false, true⟩ (by have := f1.lists; omega)
    have h8 : g1.queue.val.length < Usize.max := by have := f1.lists; omega
    clear h1 h2 hg f1 f hs hv
    cases g1 with
    | mk _ _ _ stop failed _ _ _ _ running _ _ _ _ _ _ _ _ _ _ _ interrupt =>
    cases failed with
    | true => simpa using told .Journal
    | false =>
      cases stop with
      | some cause => simpa using told (.Stopped cause)
      | none =>
        by_cases h5 : running = .Reporting
        · subst h5
          obtain ⟨w, h6, h7⟩ := h6
          exact ⟨_, out, by simp [h6]; rfl, by simp [View.state, h7, History.View.ids]⟩
        · have ho : ¬ View.op running = .reporting := by cases running <;> simp at h5 ⊢
          cases interrupt with
          | some i => cases running <;> simp at h5 <;> simpa using reported
          | none =>
            cases cut with
            | true => cases running <;> simp at h5 <;> simpa using told .Interrupted
            | false =>
              cases reply with
              | none => cases running <;> simp at h5 <;> simpa using told .Failed
              | some message =>
                obtain ⟨h0, h9, h10⟩ := History.Refine.new
                rcases check_cases h0 (.Message message true) (by simp)
                  with ⟨h11, s, h12⟩ | ⟨rule, h11, h12⟩ <;>
                  rw [h10] at h12 <;> simp only [History.View.entry] at h12
                · obtain ⟨items, h13, h14⟩ := one (⟨.Record, .Given op⟩ : io.Item)
                  obtain ⟨w, h15, h16⟩ := h7
                  obtain ⟨q, h17, h18⟩ := push _ (⟨items, .Sampled op⟩ : kernel.Write) h8
                  cases running <;> simp at h5 <;> refine ⟨_, out, by
                    simp [h9, h11, h13, h15, kernel.write.State.enqueue, h17]; rfl, ?_⟩ <;>
                  simp [ho, h12, View.state, State.enqueue, h16, h18, View.items, h14, View.item,
                    View.sample, View.write, History.View.entry]
                · cases running <;> simp at h5 <;>
                    simpa [h9, h11, h12, kernel.invalid, invalid] using told (.Invalid ⟨0#usize,
                        rule⟩)

theorem replied (op : U64) (reply : Option rules.Message) (f : Small g out 1) :
    Gives past (match reply with
        | none => kernel.ops.State.end g op (.Err .Failed) out
        | some message => do
          let r ← rules.History.check g.history (.Message message true)
          match r with
          | .Ok _ =>
            let items ← kernel.one (⟨.Message message true, .Given op⟩ : io.Item)
            let self1 ← kernel.ops.State.write_last g op items (.Ok .Completed) true
            ok (self1, out)
          | .Err rule =>
            let r1 ← kernel.invalid rule
            kernel.ops.State.end g op r1 out)
      ((View.state past g out).replied op.val (reply.map History.View.message)) := by
  cases reply with
  | none => exact end_op (past := past) op (.Err .Failed) f
  | some message =>
    rcases check_cases g.history (.Message message true) (by simp)
      with ⟨h1, s, h2⟩ | ⟨rule, h1, h2⟩
    · obtain ⟨items, h3, h4⟩ := one (⟨.Message message true, .Given op⟩ : io.Item)
      obtain ⟨g', h5, h6⟩ := write_last (past := past) op items (.Ok .Completed) true f
      refine ⟨g', out, by simp [h1, h3, h5], ?_⟩
      rw [h6]
      simp only [History.View.entry] at h2
      simp [State.replied, h2, View.items, h4, View.item, History.View.entry]
    · have := end_op (past := past) op (.Err (.Invalid ⟨0#usize, rule⟩)) f
      simp only [History.View.entry] at h2
      simpa [h1, h2, State.replied, kernel.invalid, invalid] using this

theorem with_op {o : kernel.Op} (h : g.op = o) : { g with op := o } = g := by subst h; rfl

theorem model_ended (op : U64) (reply : Option rules.Message) (text : Bool) (f : Small g out 6) :
    Gives past (kernel.ops.State.model_ended g op reply text out)
      ((View.state past g out).modelEnded op.val (reply.map History.View.message) text) := by
  unfold kernel.ops.State.model_ended State.modelEnded
  have sampled := sample_ended (past := past) op reply f
  cases ho : g.op with
  | Call running cut =>
    have hg : { g with op := .Call running cut } = g := by rw [← ho]
    by_cases hr : running = op
    · subst hr
      have := end_chain running text (f.le (by omega : 4 ≤ 6))
        (replied (past := past) running reply (f.le (by omega : 1 ≤ 6)))
      simp [ho, hg] at this ⊢
      exact this
    · have : ¬ running.val = op.val := fun h => hr (UScalar.eq_of_val_eq h)
      simpa [ho, hg, hr, this] using sampled
  | _ =>
    have hg := with_op ho
    simpa [ho, hg] using sampled

end Machine.Refine
