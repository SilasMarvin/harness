import Machine.Walk.Step

/-!
# What holds after every step
-/

namespace Machine

open History

/-- The turns in a journal given to resume from fit the counter. The kernel's `u32` always does. -/
def Input.Counted : Input → Prop
  | .resume _ journal _ => ∀ e ∈ journal, e.Counted
  | _ => True

namespace State

/-- `s` with an input, its ticket noted. -/
def arrive (s : State) (i : Input) : State :=
  { s with log := s.log ++ [.input i], ticket := i.ticket.getD s.ticket }

/-- The input brings a ticket that is not new. -/
def Stale (s : State) (i : Input) : Prop := ∃ op, i.ticket = some op ∧ op ≤ s.ticket

theorem step_eq (s : State) (i : Input) :
    (s.Stale i ∧ s.step i = ({ s with log := s.log ++ [.input i] } : State).say
        (.refused .usedTicket)) ∨
      (¬ s.Stale i ∧ s.step i = ((s.arrive i).take i).settle) := by
  unfold step admit Stale arrive
  cases i.ticket with
  | none => right; simp
  | some op => by_cases h : op ≤ s.ticket <;> simp [h]

variable {i : Input} {s : State}

theorem Good.given_arrive (k : Good s) (c : i.Counted) : Given (s.log ++ [.input i]) := by
  intro op journal seed h
  rcases List.mem_append.mp h with h | h
  · exact k.given op journal seed h
  · simp only [List.mem_singleton, Event.input.injEq] at h
    rw [← h] at c
    exact c

/-- An input that answers no write leaves the state as it was. -/
theorem Good.arrive (k : Good s) (c : i.Counted) (hw : s.writing = none ∨ ∀ d, i ≠ .written d) :
    Good (s.arrive i) :=
  ⟨k.sound.arrive _ _, k.counted, k.given_arrive c, k.journaled.imp fun _ j => j.arrive i _ hw⟩

/-- The action that takes the answer to a write. -/
theorem Good.answer (k : Good s) {d : Written} {u : State} {n m : Nat} {h h' : Option Held}
    (a : Act (.written d) n m (s.arrive (.written d)) h u h') (hu : u.writing = none) : Good u := by
  have c : Input.Counted (.written d) := trivial
  cases hw : s.writing with
  | none => exact (k.arrive c (.inl hw)).act a
  | some w =>
    have ks : Sound (s.arrive (.written d)) := k.sound.arrive _ _
    refine ⟨ks.act a, Counted.act (s := s.arrive (.written d)) k.counted a k.turns,
        (k.given_arrive c).act a ks.new_writing, ?_⟩
    exact k.journaled.imp fun _ j => (j.answer hw d _).act a ks.new_writing hu

theorem Good.first (k : Good s) (c : i.Counted) {u : State} {n m : Nat} {h h' : Option Held}
    (a : Act i n m (s.arrive i) h u h') (hu : u.writing = none) : Good u := by
  by_cases hi : ∃ d, i = .written d
  · obtain ⟨d, rfl⟩ := hi
    exact k.answer a hu
  · exact (k.arrive c (.inr (by simpa using hi))).act a

/-- What an input does in the end, once the state is `Good` again. -/
theorem Good.take (k : Good s) (c : i.Counted) : Good ((s.arrive i).take i) := by
  have hf : (s.arrive i).Fresh i := by simp [State.arrive, Fresh]
  have t := walk_take (k.sound.arrive _ _ : Sound (s.arrive i)) hf
  rcases t with ⟨hw, a⟩ | ⟨u, h, n, m, a, -, hu, -, b⟩
  · exact (k.arrive c hw).acts a
  · exact (k.first c a hu).acts b

theorem Good.say {e : Effect} (k : Good s) (he : (Event.effect e).quiet) : Good (s.say e) := by
  have hb : book (s.log ++ [.effect e]) = book s.log := book_quiet (by simpa using he)
  refine ⟨k.sound.arrive _ s.ticket, k.counted, fun op j seed h =>
      k.given op j seed (by simpa [State.say] using h), ?_⟩
  exact k.journaled.imp fun base j => {
    given := j.given.imp_right fun ⟨op, seed, h⟩ => ⟨op, seed, by simp [State.say, h]⟩
    new := fun h => by simpa only [State.say, hb] using j.new h
    flight := by simpa only [State.say, hb] using j.flight
    legal := by simpa only [State.say, hb] using j.legal
    history := by simpa only [State.say, hb] using j.history }

theorem Good.new (keepParked : Bool) : Good (.new keepParked) where
  sound := .new keepParked
  counted := by simp [Counted, State.new]
  given := by simp [Given, State.new]
  journaled := ⟨[], {
    given := .inl rfl
    new := fun _ => ⟨rfl, rfl⟩
    flight := .inl ⟨rfl, rfl⟩
    legal := legal_nil
    history := means_new }⟩

theorem Good.step (k : Good s) (c : i.Counted) : Good (s.step i) := by
  rcases step_eq s i with ⟨⟨op, ht, -⟩, h⟩ | ⟨-, h⟩ <;> rw [h]
  · have hi : ∀ d, i ≠ .written d := by rintro d rfl; simp [Input.ticket] at ht
    refine Good.say (s := { s with log := s.log ++ [.input i] }) ⟨k.sound.arrive _ s.ticket,
      k.counted, k.given_arrive c, ?_⟩ rfl
    exact k.journaled.imp fun _ j => j.arrive i s.ticket (.inr hi)
  · exact (k.take c).acts (walk_settle (i := i) (k.take c))

end State
end Machine
