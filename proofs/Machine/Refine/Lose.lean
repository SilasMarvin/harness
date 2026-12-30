import Machine.Refine.Drop
import Machine.Refine.Running

/-!
# What ends when a write is lost
-/

open Aeneas Aeneas.Std Result ControlFlow
open harness_kernel

namespace Machine.Refine

open History.Loops State

variable {past : List Event} {g : kernel.State} {out : alloc.vec.Vec io.Effect} {n : Nat}

theorem record (op : U64) (f : Small g out 1) :
    Gives past (kernel.write.State.record g op out) ((View.state past g out).record op.val) := by
  have hl := f.lists
  have closed := told (past := past) op (.Err .Closed) f
  have lost := told (past := past) op (.Err .Journal) f
  have go : Gives past (do
      let items ← kernel.one (⟨.Record, .Given op⟩ : io.Item)
      let g' ← kernel.write.State.enqueue g items (.Recorded op)
      ok (g', out)) ((View.state past g out).enqueue [⟨.record, .given op.val⟩] (.recorded op.val))
          := by
    obtain ⟨items, h1, h2⟩ := one (⟨.Record, .Given op⟩ : io.Item)
    obtain ⟨g', h3, h4⟩ := enqueue (past := past) (out := out) (g := g) items (.Recorded op)
      (by omega)
    exact ⟨g', out, by simp [h1, h3], by rw [h4]; simp [View.items, h2, View.item,
      History.View.entry]⟩
  unfold kernel.write.State.record State.record
  cases g with
  | mk _ phase _ _ failed =>
    cases phase <;> cases failed <;> first
      | simpa using closed
      | simpa using lost
      | simpa using go

theorem finish (hp : View.phase g.phase ≠ .running) (f : Small g out 1) :
    GivesState past out (kernel.write.State.finish g) (View.state past g out).finish := by
  have hl := f.lists
  have ho := f.opened
  obtain ⟨v, h1, h2⟩ : ∃ v, (if g.failed then ok (alloc.vec.Vec.new io.Item)
      else kernel.calls.State.answers { g with phase := .Closing }) = ok v ∧
      View.items v = if g.failed then [] else (View.state past g out).answers := by
    cases hf : g.failed with
    | true => exact ⟨_, rfl, by simp [View.items]⟩
    | false =>
      obtain ⟨v, h1, h2⟩ := answers (past := past) (g := { g with phase := .Closing }) (n := 1)
        f.fields
      have keeps : (View.state past { g with phase := .Closing } out).keeps =
          (View.state past g out).keeps := by
        simp [State.keeps, View.state, hp]
      refine ⟨v, h1, h2.trans ?_⟩
      simp only [State.answers, keeps]
      rfl
  have h3 : v.val.length ≤ g.history.open.val.length := by
    have := congrArg List.length h2
    simp only [View.items, List.length_map] at this
    rw [this]
    split
    · simp
    · simp only [State.answers, List.length_map]
      refine Nat.le_trans (List.length_filter_le _ _) ?_
      simp [History.View.history]
  obtain ⟨w, h4, h5⟩ := push v (⟨.Finished g.stop, .Agent⟩ : io.Item) (by omega)
  obtain ⟨g', h6, h7⟩ := enqueue (past := past) (out := out) (g := { g with phase := .Closing }) w
    .Finished (by dsimp only; omega)
  refine ⟨g', by simp [kernel.write.State.finish, h1, kernel.agent, h4, h6], ?_⟩
  rw [h7]
  have h8 : View.items w = (if g.failed then [] else (View.state past g out).answers) ++
      [agent (.finished (g.stop.map History.View.cause))] := by
    rw [← h2]; simp [View.items, h5]; rfl
  rw [h8]
  rfl

theorem end_report (e : io.Error) (f : Small g out 0) :
    Gives past (kernel.write.State.end_report g e out)
      ((View.state past g out).endReport (View.error e)) := by
  have hl := f.lists
  obtain ⟨w, h1, h2⟩ := push_slice (fun op : U64 => io.Effect.Reply op (.Err e))
    (body := fun (it, w) => kernel.write.State.end_report_loop.body e it w)
    (by intro it w hn; simp [kernel.write.State.end_report_loop.body, hn])
    (by intro it it' w w' x hn hp
        simp [kernel.write.State.end_report_loop.body, hn, kernel.tell, hp])
    g.telling.deref out (by rw [deref_val]; omega)
  have h1 : kernel.write.State.end_report_loop ⟨g.telling.deref, 0⟩ e out = ok w := h1
  exact ⟨{ g with op := .None, telling := alloc.vec.Vec.new U64 }, w,
    by simp [kernel.write.State.end_report, h1], by
    simp [View.state, State.endReport, State.sayAll, View.effects, h2, Function.comp_def,
      History.View.ids]⟩

theorem end_sample (op : U64) (r : core.result.Result io.Outcome io.Error) (f : Small g out 1) :
    Gives past (kernel.write.State.end_sample g op r out)
      ((View.state past g out).endSample op.val (View.reply r)) := by
  obtain ⟨o, v, h1, hv, h2⟩ := remove_sample (past := past) (g := g) (out := out) op
  have := told (past := past) op r (f.samples hv)
  unfold kernel.write.State.end_sample State.endSample
  rw [h2]
  cases o with
  | none => exact ⟨_, out, by simp [h1]; rfl, by simp⟩
  | some b => simpa [h1] using this

theorem tell_some (op : Option U64) (r : core.result.Result io.Outcome io.Error)
    (f : Small g out 1) : ∃ w, (match op with
        | none => ok out
        | some op => kernel.tell out op r) = ok w ∧ w.val.length ≤ out.val.length + 1 ∧
      ∀ g, View.state past g w =
        (View.state past g out).tellSome (op.map (·.val)) (View.reply r) := by
  cases op with
  | none => exact ⟨out, rfl, by omega, fun g => rfl⟩
  | some op =>
    obtain ⟨w, h1, h2, h3⟩ := tell (past := past) (out := out) op r (by have := f.lists; omega)
    exact ⟨w, h1, by simp [h2], h3⟩

theorem unwritten (next : kernel.Then) (f : Small g out 1) :
    Gives past (kernel.write.State.unwritten g next out)
      ((View.state past g out).unwritten (View.next next)) := by
  have hl := f.lists
  cases next with
  | Spawned op => exact ⟨g, out, rfl, rfl⟩
  | Resumed op => exact ⟨g, out, rfl, rfl⟩
  | Finished => exact ⟨g, out, rfl, rfl⟩
  | Done op r landed => exact end_op (past := past) op (.Err .Journal) f
  | Sampled op => exact end_sample (past := past) op (.Err .Journal) f
  | Recorded op => exact told (past := past) op (.Err .Journal) f
  | Call call op =>
    obtain ⟨w, h1, h2, h3⟩ := tell_some (past := past) op (.Err .Journal) f
    obtain ⟨g', h4, h5⟩ := wrote_for_call (past := past) call (f.wider (m := 0) (by omega))
    refine ⟨g', w, ?_, by rw [h5, h3]; rfl⟩
    cases op <;> simp only [ok.injEq] at h1 <;>
      simp [kernel.write.State.unwritten, h1, h4]
  | Reported interrupt =>
    obtain ⟨w, h1, h2, h3⟩ := tell (past := past) (out := out) interrupt (.Ok .Ignored) (by omega)
    obtain ⟨g', w', h4, h5⟩ := end_report (past := past) .Journal
      (f.wider (w := w) (m := 0) (by simp [h2]))
    exact ⟨g', w', by simp [kernel.write.State.unwritten, h1, h4], by rw [h5, h3]; rfl⟩

/-- Queued writes that a loop has taken from the state leave room. -/
theorem Fit.queued {ws : List Write} {h : Option Held} (hq : g.queue.val = [])
    (f : Fit past { View.state past g out with queue := ws } h n) :
    Small g out (n + 2 * ws.length) := by
  refine Room.small (past := past) (h := h) ?_ (by have := f.good.distinct; exact this)
  have := f.room
  simp only [Room, State.load, state_queue, hq, List.length_map, List.length_nil] at this ⊢
  generalize View.state past g out = s at this ⊢
  exact Nat.le_trans (Nat.le_of_eq (by omega)) this

theorem lose_loop (ws : alloc.vec.Vec kernel.Write) (hq : g.queue.val = [])
    (hf : g.failed = true) (hw : g.writing = none)
    (f : Fit past { View.state past g out with queue := ws.val.map View.write } none n) :
    ∃ g' o', kernel.write.State.lose_loop1 ws g out = ok (g', o') ∧
      View.state past g' o' = (ws.val.map View.write).foldl (fun s w => s.unwritten w.next)
        (View.state past g out) ∧ Fit past (View.state past g' o') none n := by
  obtain ⟨⟨g', o'⟩, h1, h2, -, -, h3, h4⟩ := over_vec
    (fun it (st : kernel.State × alloc.vec.Vec io.Effect) => (it, st.1, st.2)) id
    (body := fun (it, g, out) => kernel.write.State.lose_loop1.body it g out)
    (P := fun st l => st.1.queue.val = [] ∧ st.1.failed = true ∧ st.1.writing = none ∧
      (l.map View.write).foldl (fun s w => s.unwritten w.next) (View.state past st.1 st.2) =
        (ws.val.map View.write).foldl (fun s w => s.unwritten w.next) (View.state past g out) ∧
      Fit past { View.state past st.1 st.2 with queue := l.map View.write } none n)
    (by intro it st hn _; simp [kernel.write.State.lose_loop1.body, hn])
    (by
      rintro it it' ⟨g, out⟩ x xs hn ⟨h1, h2, h3, h4, f⟩
      dsimp only at h1 h2 h3 h4 f ⊢
      obtain ⟨g', o', h5, h6⟩ := unwritten (past := past) x.then
        ((Fit.queued h1 f).le (by simp; omega))
      have a := f.free (Act.lostQueued (i := .deliver) (.inr rfl)
        (s := { View.state past g out with queue := (x :: xs).map View.write })
        (w := View.write x) (rest := xs.map View.write) h2 (by simp [h3]) rfl).one
      refine ⟨(g', o'), by simp [kernel.write.State.lose_loop1.body, hn, h5], ?_, ?_, ?_, ?_, ?_⟩
      · have := congrArg State.queue h6
        simpa [unwritten_eq, h1] using this
      · have := congrArg State.failed h6
        simpa [unwritten_eq, h2] using this
      · have := congrArg State.writing h6
        simpa [unwritten_eq, h3] using this
      · dsimp only; rw [h6, ← h4]; rfl
      · dsimp only; rw [h6, ← unwritten_queue]; exact a)
    (v := ws) (st := (g, out)) ⟨hq, hf, hw, rfl, f⟩
  exact ⟨g', o', h1, by simpa using h3, by simpa [View.state, h2] using h4⟩

/-- What follows the loss of one write, in the translated code. -/
theorem lose_rest (hf : g.failed = true) (hw : g.writing = none)
    (f : Fit past (View.state past g out) none 2) :
    Gives past (do
        let (v, v1) ← kernel.drain g.queue
        let iter ← alloc.vec.IntoIteratorVec.into_iter v
        let (g1, out1) ← kernel.write.State.lose_loop1 iter { g with queue := v1 } out
        let (g2, out2) ← kernel.stop.State.abort g1 rules.Cause.Cancelled out1
        let (g3, out3) ← kernel.stop.State.forget_interrupts g2 out2
        let (g4, out4) ← kernel.inbox.State.end_waits g3 io.Error.Journal out3
        let b ← kernel.Phase.Insts.CoreCmpPartialEqPhase.eq g4.phase kernel.Phase.Closing
        if b then
          let g5 ← kernel.write.State.finish g4
          ok (g5, out4)
        else ok (g4, out4)) (View.state past g out).loseRest := by
  obtain ⟨g1, o1, h1, h2, f1⟩ := lose_loop (past := past)
    (g := { g with queue := alloc.vec.Vec.new kernel.Write }) (out := out) g.queue rfl hf hw f
  have hf1 : g1.failed = true := by
    have := congrArg State.failed h2
    rw [foldl_unwritten_failed] at this
    exact this.trans hf
  obtain ⟨g2, o2, h3, h4⟩ := abort (past := past) .Cancelled (f1.small.le (by omega))
  have f2 := f1.free (walk_abort (i := .deliver) (.inr ⟨rfl, .inl hf1⟩))
  rw [show History.Cause.cancelled = History.View.cause .Cancelled from rfl, ← h4] at f2
  have c2 : (View.state past g2 o2).canBeInterrupted = false := by
    have : (View.state past g2 o2).failed = true := by
      rw [h4]; exact (abort_same _).2.1.trans hf1
    unfold canBeInterrupted
    rw [this]
    simp
  obtain ⟨g3, o3, h5, h6, -⟩ := forget_interrupts (past := past) (f2.small.le (by omega))
  have f3 := f2.free (Act.forgetInterrupts (i := .deliver) c2).one
  rw [← h6] at f3
  obtain ⟨g4, o4, h7, h8⟩ := end_waits (past := past) (g := g3) (out := o3) .Journal
    (by have := f3.small.lists; omega)
  have f4 := f3.free (Act.endWaits (i := .deliver) .journal (by rw [h6]; exact c2) rfl).one
  rw [show Error.journal = View.error .Journal from rfl, ← h8] at f4
  have hm : ((((View.state past g out).queue.foldl (fun (s : State) w => s.unwritten w.next)
      { View.state past g out with queue := [] }).abort .cancelled).forgetInterrupts).endWaits
        .journal = View.state past g4 o4 := by
    rw [h8, h6, h4, h2]; rfl
  unfold State.loseRest
  simp only [hm]
  by_cases hp : View.phase g4.phase = .closing
  · obtain ⟨g5, h9, h10⟩ := finish (past := past) (by simp [hp]) (f4.small.le (by omega))
    exact ⟨g5, o4, by simp [kernel.drain, core.mem.replace, h1, h3, h5, h7, hp, h9],
      by simp [hp, h10]⟩
  · exact ⟨g4, o4, by simp [kernel.drain, core.mem.replace, h1, h3, h5, h7, hp], by simp [hp]⟩

/-- `g` is the state without the write for `next`, which was lost in the state `s`. -/
theorem lose {i : Input} {s : State} (next : kernel.Then)
    (l : Lost i s (View.next next) (View.state past g out)) (hw : g.writing = none)
    (hr : ∀ op, next = .Spawned op → i ≠ .written .refused) (m : Small g out 2)
    (f : ∀ u, Act i 0 0 s none u none → u.writing = none → Fit past u none 2) :
    Gives past (kernel.write.State.lose g next out)
      ((View.state past g out).lose (View.next next)) := by
  have hl := m.lists
  have m1 := m.le (by omega : 1 ≤ 2)
  have rest : ∀ next : kernel.Then, Lost i s (View.next next) (View.state past g out) →
      (View.next next).isStart = false → View.next next ≠ .finished →
      ∃ g' o', kernel.write.State.unwritten { g with failed := true } next out = ok (g', o') ∧
        g'.failed = true ∧ g'.writing = none ∧
        View.state past g' o' =
          ({ View.state past g out with failed := true } : State).unwritten (View.next next) ∧
        Fit past (View.state past g' o') none 2 := by
    intro next l h1 h2
    obtain ⟨g', o', h3, h4⟩ := unwritten (past := past) (g := { g with failed := true }) (out :=
        out)
      next m1.fields
    have h5 := f _ (.lost l h1 h2) (by simp [unwritten_eq, hw])
    refine ⟨g', o', h3, ?_, ?_, h4, by rw [h4]; exact h5⟩
    · simpa [unwritten_eq] using congrArg State.failed h4
    · simpa [unwritten_eq, hw] using congrArg State.writing h4
  cases next with
  | Finished =>
    exact over (past := past) (g := { g with failed := true }) false m1.fields
  | Resumed op =>
    obtain ⟨w, h1, h2, h3⟩ := tell (past := past) (out := out) op (.Err .Journal) (by omega)
    obtain ⟨g', o', h4, h5⟩ := over (past := past) (g := { g with failed := true }) (out := w) false
      ((m.wider (m := 1) (by simp [h2])).fields)
    exact ⟨g', o', by simp [kernel.write.State.lose, h1, h4], by rw [h5, h3]; rfl⟩
  | Spawned op =>
    obtain ⟨w, h1, h2, h3⟩ := tell (past := past) (out := out) op (.Err .Journal) (by omega)
    have h4 := f _ (.spawnLost l (hr _ rfl)) (by simp [State.tell, State.say, hw])
    have h5 : ({ View.state past g out with failed := true, phase := .closing } : State).tell op.val
        (.error .journal) = View.state past { g with failed := true, phase := .Closing } w := by
      rw [h3]; rfl
    rw [h5] at h4
    obtain ⟨g', o', h6, h7⟩ := lose_rest (past := past) (g := { g with failed := true, phase :=
        .Closing })
      rfl hw h4
    refine ⟨g', o', ?_, by rw [h7, ← h5]; rfl⟩
    simp only [kernel.write.State.lose, h1, bind_ok]
    exact h6
  | _ =>
    obtain ⟨g1, o1, h1, h2, h3, h4, h5⟩ := rest _ l rfl (by simp)
    obtain ⟨g', o', h6, h7⟩ := lose_rest h2 h3 h5
    refine ⟨g', o', ?_, by rw [h7, h4]; rfl⟩
    simp only [kernel.write.State.lose, h1, bind_ok]
    exact h6

end Machine.Refine
