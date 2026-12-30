import History.Exact
import Machine.Sound

/-!
# What an action does to the journal and what waits for it
-/

namespace Machine

open History

theorem book_snoc (log : List Event) (e : Event) : book (log ++ [e]) = (book log).after e := by
  simp [book]

namespace State

/-- An effect that hands nothing to the journal. -/
def _root_.Machine.Event.quiet : Event → Bool
  | .effect (.write _) | .input _ => false
  | .effect _ => true

theorem book_quiet {log es : List Event} (h : ∀ e ∈ es, e.quiet) : book (log ++ es) = book log := by
  induction es generalizing log with
  | nil => simp
  | cons e es ih =>
    rw [List.append_cons, ih (fun x hx => h x (by simp [hx])), book_snoc]
    have := h e (by simp)
    unfold Event.quiet at this
    split at this <;> simp_all [Book.after]

/-- Every entry that waits to be written counts turns that fit the counter. -/
def Counted (s : State) : Prop := ∀ w ∈ s.queue, ∀ x ∈ w.items, x.entry.Counted

variable {i : Input} {n m : Nat} {s s' : State} {h h' : Option Held}

theorem Counted.act (k : Counted s) (a : Act i n m s h s' h') (hh : s.history.turns ≤ maxTurns) :
    Counted s' := by
  simp only [Counted] at k ⊢
  cases a
  case writeLast c =>
    simp only [writeLast, enqueue]
    cases c <;> simp [give] <;> grind [Entry.Counted, carryOn]
  all_goals (try cases ‹Lost _ _ _ _›)
  all_goals forms
  all_goals grind [Entry.Counted, agent, give, results, answers, reportItems, resumeItems]

/-- What an action does that neither writes nor ends a write. -/
theorem _root_.Machine.Act.quiet (a : Act i n m s h s' h') (hw : s'.writing = s.writing) :
    (∃ es, s'.log = s.log ++ es ∧ ∀ e ∈ es, e.quiet) ∧
      ((s'.history = s.history ∧ (s'.phase = .new → s.phase = .new)) ∨
        ∃ op journal seed r, .input (.resume op journal seed) ∈ s.log ∧ s.phase = .new ∧
          s'.phase = .starting ∧ s.planResume op journal seed = .ok (s'.history, r)) := by
  constructor
  · acts a
    all_goals first
      | exact ⟨[], (List.append_nil _).symm, by simp⟩
      | (refine ⟨_, by (try simp only [List.append_assoc]); rfl, ?_⟩; simp [Event.quiet]; done)
      | (refine ⟨_, by (try simp only [List.append_assoc]); rfl, ?_⟩; grind [Event.quiet])
  · acts a <;> grind

/-- What an action that writes or ends a write does. -/
theorem _root_.Machine.Act.moves (a : Act i n m s h s' h') (hw : s'.writing ≠ s.writing)
    (hn : s.phase = .new → s.writing = none) :
    (∃ w rest after, s.writing = none ∧ s.queue = w :: rest ∧
      afterAll s.history w.items = .ok after ∧ s'.writing = some ⟨after, w.next⟩ ∧
      s'.history = s.history ∧ s'.phase = s.phase ∧
      s'.log = s.log ++ [.effect (.write w.items)]) ∨
    s.Fresh i ∧ s'.writing = none ∧ s'.phase ≠ .new ∧
      (∃ es, s'.log = s.log ++ es ∧ ∀ e ∈ es, e.quiet) ∧
      ∃ w, s.writing = some w ∧
        (i = .written .durable ∧ s'.history = w.after ∨
          (i = .written .failed ∨ i = .written .refused) ∧ s'.history = s.history) := by
  acts a
  all_goals first
    | exact absurd rfl hw
    | exact .inl ⟨_, _, _, ‹_›, ‹_›, ‹_›, rfl, trivial, trivial, rfl⟩
    | (refine .inr ⟨‹_›, trivial, by grind, ?_, _, ‹_›, by grind⟩
       first
        | exact ⟨[], (List.append_nil _).symm, by simp⟩
        | (refine ⟨_, by (try simp only [List.append_assoc]); rfl, ?_⟩
           grind [Event.quiet]))

end State
end Machine
