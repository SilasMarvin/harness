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
theorem Good.input (k : Good s) (c : i.Counted) (ticket : Nat)
    (hw : s.writing = none ∨ ∀ d, i ≠ .written d) :
    Good { s with log := s.log ++ [.input i], ticket := ticket } :=
  ⟨k.sound.arrive _ _, k.counted, k.given_arrive c, k.journaled.imp fun _ j => j.arrive i _ hw,
    k.queued.arrive _ _⟩

theorem Good.arrive (k : Good s) (c : i.Counted) (hw : s.writing = none ∨ ∀ d, i ≠ .written d) :
    Good (s.arrive i) := k.input c _ hw

/-- The action that takes the answer to a write. -/
theorem Good.answer (k : Good s) {d : Written} {u : State} {n m : Nat} {h h' : Option Held}
    (a : Act (.written d) n m (s.arrive (.written d)) h u h') (hu : u.writing = none) : Good u := by
  have c : Input.Counted (.written d) := trivial
  cases hw : s.writing with
  | none => exact (k.arrive c (.inl hw)).act a
  | some w =>
    have ks : Sound (s.arrive (.written d)) := k.sound.arrive _ _
    refine ⟨ks.act a, Counted.act (s := s.arrive (.written d)) k.counted a k.turns,
        (k.given_arrive c).act a ks.new_writing, ?_,
        Queued.act (s := s.arrive (.written d)) (k.queued.arrive _ _) ks k.distinct a⟩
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
  exact ⟨k.sound.arrive _ s.ticket, k.counted, fun op j seed h =>
      k.given op j seed (by simpa [State.say] using h), k.journaled.imp fun _ j => j.say he,
      k.queued.arrive _ s.ticket⟩

theorem Good.new (keepParked : Bool) : Good (.new keepParked) where
  sound := .new keepParked
  counted := by simp [Counted, State.new]
  given := by simp [Given, State.new]
  journaled := ⟨[], .empty keepParked⟩
  queued := .new keepParked

theorem Good.step (k : Good s) (c : i.Counted) : Good (s.step i) := by
  rcases step_eq s i with ⟨⟨op, ht, -⟩, h⟩ | ⟨-, h⟩ <;> rw [h]
  · have hi : ∀ d, i ≠ .written d := by rintro d rfl; simp [Input.ticket] at ht
    refine Good.say (s := { s with log := s.log ++ [.input i] }) ⟨k.sound.arrive _ s.ticket,
      k.counted, k.given_arrive c, ?_, k.queued.arrive _ s.ticket⟩ rfl
    exact k.journaled.imp fun _ j => j.arrive i s.ticket (.inr hi)
  · exact (k.take c).acts (walk_settle (k.take c))

/-- What `take` does keeps `P` if each action does. `P` also takes the ticket that is in no field of
the state. The answer to a write comes with the action that takes it, as the state and the journal
disagree in between. -/
theorem Good.take_ind {P : State → Option Held → Prop} (k : Good s) (c : i.Counted)
    (arrive : s.writing = none ∨ (∀ d, i ≠ .written d) → P (s.arrive i) i.held)
    (first : ∀ {d : Written} {w : Writing} {n m : Nat} {t : State} {h : Option Held},
      i = .written d → s.writing = some w → Act (.written d) n m (s.arrive (.written d)) none t h →
      t.writing = none → P t h)
    (act : ∀ {n m : Nat} {t t' : State} {h h' : Option Held}, Good t →
      (∀ d, i = .written d → t.writing = none) → P t h → Act i n m t h t' h' → P t' h') :
    P ((s.arrive i).take i) none := by
  have acts : ∀ {n m : Nat} {t t' : State} {h h' : Option Held}, Good t →
      (∀ d, i = .written d → t.writing = none) → P t h → Acts i n m t h t' h' →
      P t' h' ∧ ∀ d, i = .written d → t'.writing = none := by
    intro n m t t' h h' g hw p a
    induction a with
    | refl => exact ⟨p, hw⟩
    | snoc a b ih =>
      obtain ⟨h1, h2⟩ := ih g hw p
      refine ⟨act (g.acts a) h2 h1 b, fun d hd => ?_⟩
      exact b.unwriting (by simp [hd]) (h2 d hd)
    | weaken _ _ _ ih => exact ih g hw p
  rcases walk_take (i := i) (k.sound.arrive _ _ : Sound (s.arrive i))
    (by simp [State.arrive, Fresh]) with ⟨hw, a⟩ | ⟨u, h, n, m, a, -, hu, -, b⟩
  · exact (acts (k.arrive c hw) (fun d hd => hw.elim id fun h => absurd hd (h d)) (arrive hw) a).1
  · refine (acts (k.first c a hu) (fun _ _ => hu) ?_ b).1
    by_cases hw : s.writing = none ∨ ∀ d, i ≠ .written d
    · exact act (k.arrive c hw) (fun d hd => hw.elim id fun h => absurd hd (h d)) (arrive hw) a
    · simp only [not_or, Classical.not_forall, Decidable.not_not] at hw
      obtain ⟨hw, d, rfl⟩ := hw
      obtain ⟨w, hw⟩ := Option.ne_none_iff_exists'.mp hw
      exact first rfl hw a hu

/-- And so does what follows it. -/
theorem Good.settle_held {P : State → Option Held → Prop} (k : Good s) (p : P s none)
    (act : ∀ {n m : Nat} {t t' : State} {h h' : Option Held}, Good t → P t h →
      Act .deliver n m t h t' h' → P t' h') : P s.settle none := by
  have acts : ∀ {n m : Nat} {t t' : State} {h h' : Option Held}, Good t → P t h →
      Acts .deliver n m t h t' h' → P t' h' := by
    intro n m t t' h h' g p a
    induction a with
    | refl => exact p
    | snoc a b ih => exact act (g.acts a) (ih g p) b
    | weaken _ _ _ ih => exact ih g p
  exact acts k p (walk_settle k)

theorem Good.settle_ind {P : State → Prop} (k : Good s) (p : P s)
    (act : ∀ {n m : Nat} {t t' : State} {h h' : Option Held}, Good t → P t →
      Act .deliver n m t h t' h' → P t') : P s.settle :=
  k.settle_held (P := fun t _ => P t) p act

/-- To prove `P` of every state after a step, prove that each action keeps it. -/
theorem Good.step_ind {P : State → Prop} (k : Good s) (c : i.Counted)
    (arrive : ∀ ticket, s.writing = none ∨ (∀ d, i ≠ .written d) →
      P { s with log := s.log ++ [.input i], ticket := ticket })
    (first : ∀ {d : Written} {w : Writing} {n m : Nat} {t : State} {h : Option Held},
      i = .written d → s.writing = some w → Act (.written d) n m (s.arrive (.written d)) none t h →
      t.writing = none → P t)
    (act : ∀ {j : Input} {n m : Nat} {t t' : State} {h h' : Option Held}, Good t →
      (∀ d, j = .written d → t.writing = none) → P t → Act j n m t h t' h' → P t') :
    P (s.step i) := by
  rcases step_eq s i with ⟨⟨op, ht, -⟩, h⟩ | ⟨-, h⟩ <;> rw [h]
  · have hi : ∀ d, i ≠ .written d := by rintro d rfl; simp [Input.ticket] at ht
    exact act (j := i) (h := none) (k.input c s.ticket (.inr hi))
      (fun d hd => absurd hd (hi d)) (arrive s.ticket (.inr hi))
      (.refused .usedTicket)
  · refine (k.take c).settle_ind ?_ fun g p a => act g (by simp) p a
    exact k.take_ind (P := fun t _ => P t) c (arrive _) first act

end State
end Machine
