import Machine.Refine.Write
import Machine.Refine.Answers

/-!
# A whole step
-/

open Aeneas Aeneas.Std Result ControlFlow
open harness_kernel

namespace Machine

/-- The messages an input brings for the start leave room for two items more. -/
def Input.Seeds : Input → Prop
  | .spawn _ seed | .resume _ _ seed => seed.length + 2 ≤ Usize.max
  | _ => True

namespace Refine

open History.Loops State

variable {past : List Event} {g : kernel.State} {out : alloc.vec.Vec io.Effect} {n : Nat}

theorem take (i : io.Input) (k : Sound (View.state past g out))
    (hf : (View.state past g out).Fresh (View.input i))
    (hd : (View.state past g out).history.opened.Nodup)
    (r : Room past (View.state past g out) (View.input i).held
      (23 + 8 * (View.state past g out).gives (View.input i)))
    (hs : (View.input i).Seeds)
    (kg : (View.state past g out).writing = none ∨ (∀ d, View.input i ≠ .written d) →
      Good (View.state past g out))
    (ka : ∀ d, View.input i = .written d → ∀ u, Act (View.input i) 0 0 (View.state past g out)
      none u none → u.writing = none → Fair u) :
    Gives past (kernel.State.take g i out) ((View.state past g out).take (View.input i)) := by
  have m := (Room.small r hd).le (Nat.le_add_right 23 _)
  have m1 := m.le (by omega : 1 ≤ 23)
  have hl := m.lists
  have fit : (∀ d, View.input i ≠ .written d) →
      Fit past (View.state past g out) (View.input i).held 23 := fun h =>
    Fit.le ⟨(kg (.inr h)).toFair, r⟩ (Nat.le_add_right 23 _)
  unfold kernel.State.take State.take
  cases i with
  | Spawn op seed =>
    simp only [View.input, Input.Seeds, View.messages, List.length_map] at hs
    exact spawn (past := past) op seed m1 (by omega)
  | Resume op journal seed =>
    have h := start_resume (past := past) op journal.deref seed m1 (by
      rw [deref_val]
      have : 8 * (View.state past g out).resuming (journal.val.map History.View.entry) +
        out.val.length ≤ Usize.max := by
        have := (Room.small (n := _ + _) r hd).lists
        simp only [View.input, gives] at this
        omega
      omega)
    rw [deref_val] at h
    exact h
  | Recovered call => exact (recovered (past := past) call).gives
  | Begin op request =>
    by_cases hp : View.phase g.phase = .running
    · obtain ⟨v, h1, h2⟩ := push g.pending ⟨op, request, false⟩ (by omega)
      exact ⟨{ g with pending := v, resting := false, roused := alloc.vec.Vec.new U64 }, out,
        by simp [hp, h1, kernel.inbox.State.wake],
        by simp [View.input, hp, View.state, h2, View.pending, State.wake]⟩
    · simpa [hp, View.input] using told (past := past) op (.Err .Closed) m1
  | Drop op => exact drop_op (past := past) op m1
  | ContextEnded op how => exact context_ended (past := past) op how (m.le (by omega))
  | ModelEnded op reply text => exact model_ended (past := past) op reply text (m.le (by omega))
  | CallEnded dispatch call how =>
    exact (call_ended (past := past) dispatch call how m1).gives
  | Record op => exact record (past := past) op m1
  | Park op dispatch call => exact park (past := past) op dispatch call m1
  | Unpark op dispatch call => exact unpark (past := past) op dispatch call m1
  | Deliver => exact deliver (past := past) m1
  | CloseInbox => exact close_inbox (past := past) (m.le (by omega))
  | Receive op how => exact receive op how ((fit (by simp [View.input])).le (by omega))
  | Interrupt op note =>
    obtain ⟨c, h1, h2⟩ := check_note note
    have ignored := told (past := past) op (.Ok .Ignored) m1
    cases c with
    | Err rule =>
      dsimp only at h2
      have := told (past := past) op (.Err (.Invalid ⟨0#usize, rule⟩)) m1
      simpa [View.input, h1, h2, kernel.invalid, invalid] using this
    | Ok u =>
      dsimp only at h2
      by_cases hr : g.resting = true
      · simpa [View.input, h1, h2, hr] using ignored
      by_cases hp : View.phase g.phase = .new
      · simpa [View.input, h1, h2, hr, hp] using ignored
      cases hb : (View.state past g out).canBeInterrupted with
      | false =>
        simpa [View.input, h1, h2, hr, hp, can_be_interrupted (past := past) g out, hb] using
          ignored
      | true =>
        by_cases hu : g.untold.val = []
        swap
        · simpa [View.input, h1, h2, hr, hp, can_be_interrupted (past := past) g out, hb, hu,
            History.View.ids] using ignored
        have := interrupt_work (past := past) ⟨op, note⟩ (m.le (by omega : 2 ≤ 23))
        simpa [View.input, h1, h2, hr, hp, can_be_interrupted (past := past) g out, hb, hu,
          View.interrupt, History.View.ids] using this
  | InterruptDelivery op delivery note =>
    exact interrupt_delivery (past := past) op delivery note (m.le (by omega))
  | Stop cause => exact stopped cause ((fit (by simp [View.input])).le (by omega)) hf
  | Written how =>
    have failed : ∀ refused, View.input (.Written how) =
        .written (if refused then .refused else .failed) →
        Gives past (kernel.write.State.write_failed g refused out)
          ((View.state past g out).writeFailed refused) := by
      intro refused hi
      refine write_failed refused (m.le (by omega)) fun w hw hr => ?_
      refine lose (i := View.input (.Written how)) (s := View.state past g out) w.then
        (.journal (after := History.View.history w.after) ?_ hf (by simp [hw, View.writing])) rfl
        (fun op h => by rw [hi, hr op h]; simp)
        (m.le (by omega)).fields fun u a hu => ⟨ka _ hi u a hu, ?_⟩
      · rw [hi]; cases refused <;> simp
      · have := load_act 1 (.inr rfl) k hd a
        have h0 : (View.input (.Written how)).held = none := rfl
        rw [h0] at r
        unfold Room at r ⊢
        omega
    cases how with
    | Failed => exact failed false rfl
    | Refused => exact failed true rfl
    | Durable =>
      refine durable (past := past) fun w hw => ?_
      have hg : (View.state past g out).gives (View.input (.Written .Durable)) =
          w.after.open.val.length := by
        simp [View.input, View.written, gives, hw, View.writing, History.View.history]
      rw [hg] at r
      have := (Room.small r hd).lists
      have h1 : unstarted (History.View.ids w.after.open.val) (g.calls.val.map View.call) ≤
          w.after.open.val.length := by
        refine Nat.le_trans List.countP_le_length ?_
        simp [History.View.ids]
      exact ⟨by dsimp only; omega, by dsimp only; omega, by dsimp only; omega⟩
  | Returned => exact returned ((fit (by simp [View.input])).le (by omega))
  | ChildrenClosed =>
    by_cases hp : View.phase g.phase = .finishing
    · exact ⟨{ g with children_closed := true }, out, by simp [hp], by simp [View.input, hp,
          View.state]⟩
    · exact ⟨g, out, by simp [hp], by simp [View.input, hp]⟩

/-- Which inputs are taken. -/
theorem admit (i : io.Input) : ∃ b g', kernel.State.admit g i = ok (b, g') ∧
    (b = true ∧ (View.state past g out).admit (View.input i) = some (View.state past g' out) ∨
      b = false ∧ g' = g ∧ (View.state past g out).admit (View.input i) = none) := by
  unfold kernel.State.admit State.admit
  have key : ∀ op : U64, ∃ b g', (if op <= g.ticket then ok (false, g)
      else ok (true, { g with ticket := op })) = ok (b, g') ∧
      (b = true ∧ (if op.val ≤ (View.state past g out).ticket then none else
          some { View.state past g out with ticket := op.val }) = some (View.state past g' out) ∨
        b = false ∧ g' = g ∧ (if op.val ≤ (View.state past g out).ticket then none else
          some { View.state past g out with ticket := op.val }) = none) := by
    intro op
    by_cases h : op.val ≤ g.ticket.val
    · exact ⟨false, g, by rw [ite_eq_left (by scalar_tac)], .inr ⟨rfl, rfl, by simp [h]⟩⟩
    · exact ⟨true, _, by rw [ite_eq_right (by scalar_tac)], .inl ⟨rfl, by simp [h]; rfl⟩⟩
  have free : ∃ b g', (ok (true, g) : Result (Bool × kernel.State)) = ok (b, g') ∧
      (b = true ∧ some (View.state past g out) = some (View.state past g' out) ∨
        b = false ∧ g' = g ∧ some (View.state past g out) = none) :=
    ⟨true, g, rfl, .inl ⟨rfl, rfl⟩⟩
  cases i <;> first
    | exact free
    | exact key _

/-- The state between two steps, after what is in `log`. -/
def between (log : List Event) (g : kernel.State) : State :=
  View.state log g (alloc.vec.Vec.new io.Effect)

theorem between_eq (log : List Event) (out : alloc.vec.Vec io.Effect) :
    View.state log g out = between (log ++ (View.effects out).map .effect) g := by
  simp [between, View.state, View.effects]

theorem Input.held_le (i : Input) : held i.held ≤ 3 := by unfold State.held; split <;> omega

theorem step (i : io.Input) {log : List Event} (k : Good (between log g))
    (c : (View.input i).Counted) (hs : (View.input i).Seeds) (hr : Seeded Usize.max (between log g))
    (r : (between log g).load 1 none + 8 * (between log g).gives (View.input i) + 26 ≤
      Usize.max + log.length) :
    ∃ out g', kernel.step g i = ok (out, g') ∧
      between (log ++ .input (View.input i) :: (View.effects out).map .effect) g' =
        (between log g).step (View.input i) := by
  obtain ⟨b, g1, h1, h2⟩ := admit (past := log ++ [.input (View.input i)]) (g := g)
    (out := alloc.vec.Vec.new io.Effect) i
  have hv : ({ between log g with log := (between log g).log ++ [.input (View.input i)] } : State) =
      View.state (log ++ [.input (View.input i)]) g (alloc.vec.Vec.new io.Effect) := by
    simp [between, View.state, View.effects]
  unfold kernel.step State.step
  rw [hv]
  rcases h2 with ⟨rfl, h2⟩ | ⟨rfl, rfl, h2⟩
  · simp only [h2]
    have ha : View.state (log ++ [.input (View.input i)]) g1 (alloc.vec.Vec.new io.Effect) =
        (between log g).arrive (View.input i) := by
      have := h2.symm
      rw [← hv] at this
      unfold State.admit at this
      unfold State.arrive
      cases ht : (View.input i).ticket with
      | none => simpa [ht] using this
      | some op =>
        simp only [ht] at this
        split at this
        · simp at this
        · simpa using this
    have hl : ((between log g).arrive (View.input i)).load 1 (View.input i).held ≤
        (between log g).load 1 none + 4 := by
      have := Input.held_le (View.input i)
      simp only [State.arrive, State.load, logLoad_one, List.length_append, List.length_singleton,
        State.held, Option.isSome_none] at this ⊢
      simp
      omega
    have room : Room (log ++ [.input (View.input i)]) ((between log g).arrive (View.input i))
        (View.input i).held (23 + 8 * (between log g).gives (View.input i)) := by
      unfold Room; simp only [List.length_append, List.length_singleton]; omega
    have ks : Sound ((between log g).arrive (View.input i)) := k.sound.arrive _ _
    have new : ¬ (between log g).Stale (View.input i) := by
      rintro ⟨op, h3, h4⟩
      unfold State.admit at h2
      rw [h3] at h2
      simp only at h2
      rw [ite_eq_left (by simpa [between] using h4)] at h2
      simp at h2
    have fresh : ((between log g).arrive (View.input i)).Fresh (View.input i) := by
      simp [State.arrive, Fresh]
    obtain ⟨g2, o2, h3, h4⟩ := take (past := log ++ [.input (View.input i)]) (g := g1)
      (out := alloc.vec.Vec.new io.Effect) i (by rw [ha]; exact ks) (by rw [ha]; exact fresh)
      (by rw [ha]; exact k.distinct) (by rw [ha]; exact room) hs
      (by rw [ha]; exact fun hw => k.arrive c new hw)
      (by
        rw [ha]; intro d hi u a hu
        rw [hi] at a
        exact k.answer a hu)
    have kt := k.take c new
    rw [ha] at h4
    have t := k.walk new
    have seeded : Seeded Usize.max ((between log g).arrive (View.input i)) := hr
    have hseed : ∀ op journal seed, View.input i = .resume op journal seed →
        seed.length + 2 ≤ Usize.max := by
      intro op journal seed h; rw [h] at hs; exact hs
    have after : Room (log ++ [.input (View.input i)])
        (((between log g).arrive (View.input i)).take (View.input i)) none 11 ∧
        Seeded Usize.max (((between log g).arrive (View.input i)).take (View.input i)) := by
      unfold Room at room ⊢
      rcases t with ⟨hw, a⟩ | ⟨u, h, n, m, a, hm, hu, hn, b⟩
      · have := load_acts 1 (.inr rfl) (k.arrive c new hw).toFair a
        have hg : ((between log g).arrive (View.input i)).gives (View.input i) =
          (between log g).gives (View.input i) := rfl
        exact ⟨by omega, seeded.acts a hseed⟩
      · have h1 := load_act 1 (.inr rfl) ks k.distinct a
        have h2 := load_acts 1 (.inr rfl) (k.first c new a hu) b
        have hg : ((between log g).arrive (View.input i)).gives (View.input i) =
          (between log g).gives (View.input i) := rfl
        exact ⟨by omega, (seeded.acts a.one hseed).acts b hseed⟩
    obtain ⟨g3, o3, h5, h6⟩ := settle (past := log ++ [.input (View.input i)]) (g := g2) (out := o2)
      (by rw [h4]; exact ⟨kt.toFair, after.1⟩) (by rw [h4]; exact kt.calm)
      (by rw [h4]; exact after.2)
    refine ⟨o3, g3, by simp [h1, h3, h5], ?_⟩
    rw [List.append_cons, ← between_eq, h6, h4, ha]
  · obtain ⟨w, h3, h4, h5⟩ := push_effect (past := log ++ [.input (View.input i)])
      (out := alloc.vec.Vec.new io.Effect) (.Refused .UsedTicket) (by simp; scalar_tac)
    refine ⟨w, g1, by simp [h1, h3], ?_⟩
    simp only [h2]
    rw [List.append_cons, ← between_eq, h5]
    rfl

theorem new (keepParked : Bool) : ∃ g, kernel.State.new keepParked = ok g ∧
    between [] g = .new keepParked := by
  obtain ⟨h, h1, h2⟩ := History.Refine.new
  exact ⟨_, by simp [kernel.State.new, h1]; rfl, by
    simp [between, View.state, State.new, h2, View.effects, History.View.ids]⟩

end Machine.Refine
