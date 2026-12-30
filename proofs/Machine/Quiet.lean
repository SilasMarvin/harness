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

variable {i : Input} {n m : Nat} {s s' : State} {h h' : Option Held}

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

theorem handed_append (a b : List Event) : handed (a ++ b) = handed a ++ handed b := by
  simp [handed]

theorem handed_quiet {log es : List Event} (h : ∀ e ∈ es, e.quiet) :
    handed (log ++ es) = handed log := by
  have : handed es = [] := by
    rw [handed, List.flatMap_eq_nil_iff]
    intro e he
    have := h e he
    unfold Event.quiet at this
    split at this <;> simp_all
  rw [handed_append, this, List.append_nil]

/-- What is no write leaves the writes as they were. -/
theorem _root_.Machine.EachWrite.append {P : List Event → List Item → Prop} {log es : List Event}
    (k : EachWrite P log) (h : ∀ items, .effect (.write items) ∉ es) :
    EachWrite P (log ++ es) := by
  intro past items rest e
  rcases List.append_eq_append_iff.mp e with ⟨a, rfl, h2⟩ | ⟨a, h1, h2⟩
  · exact absurd (h2 ▸ List.mem_append_right _ (List.mem_cons_self ..)) (h items)
  · cases a with
    | nil => exact absurd ((List.nil_append es ▸ h2) ▸ List.mem_cons_self ..) (h items)
    | cons x a =>
      simp only [List.cons_append, List.cons.injEq] at h2
      exact k past items a (by rw [h1, h2.1])

theorem _root_.Machine.EachWrite.quiet {P : List Event → List Item → Prop} {log es : List Event}
    (k : EachWrite P log) (h : ∀ e ∈ es, e.quiet) : EachWrite P (log ++ es) :=
  k.append fun _ hw => absurd (h _ hw) (by simp [Event.quiet])

theorem _root_.Machine.EachWrite.write {P : List Event → List Item → Prop} {log : List Event}
    {items : List Item} (k : EachWrite P log) (h : P log items) :
    EachWrite P (log ++ [.effect (.write items)]) := by
  intro past items' rest e
  rcases List.eq_nil_or_concat rest with rfl | ⟨rest, x, rfl⟩
  · obtain ⟨rfl, e'⟩ := List.append_inj' e rfl
    cases e'
    exact h
  · rw [List.concat_eq_append, ← List.cons_append, ← List.append_assoc] at e
    exact k past items' rest (List.append_inj_left' e rfl)

theorem Sound.new_writing (k : Sound s) (h : s.phase = .new) : s.writing = none := by
  have := k.phase
  rw [h] at this
  have := this.2.1
  simp [thens] at this
  exact this.1

/-- Every entry that waits to be written counts turns that fit the counter. -/
def Counted (s : State) : Prop := ∀ w ∈ s.queue, ∀ x ∈ w.items, x.entry.Counted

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
      ((s'.history = s.history ∧ (s'.phase = .new → s.phase = .new) ∧
          (s.resume = none → s'.resume = none)) ∨
        ∃ op journal seed r, .input (.resume op journal seed) ∈ s.log ∧ s.phase = .new ∧
          s'.phase = .starting ∧ s'.queue = s.queue ∧
          s.planResume op journal seed = .ok (s'.history, r)) := by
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
      s'.history = s.history ∧ s'.phase = s.phase ∧ s'.resume = s.resume ∧
      s'.log = s.log ++ [.effect (.write w.items)] ∧ s'.queue = rest) ∨
    s.Fresh i ∧ s'.writing = none ∧ s'.phase ≠ .new ∧
      (∃ es, s'.log = s.log ++ es ∧ ∀ e ∈ es, e.quiet) ∧ (s.resume = none → s'.resume = none) ∧
      ∃ w, s.writing = some w ∧
        (i = .written .durable ∧ s'.history = w.after ∨
          (i = .written .failed ∨ i = .written .refused) ∧ s'.history = s.history) := by
  acts a
  all_goals first
    | exact absurd rfl hw
    | exact .inl ⟨_, _, _, ‹_›, ‹_›, ‹_›, rfl, trivial, trivial, trivial, rfl, rfl⟩
    | (refine .inr ⟨‹_›, trivial, by grind, ?_, by simp, _, ‹_›, by grind⟩
       first
        | exact ⟨[], (List.append_nil _).symm, by simp⟩
        | (refine ⟨_, by (try simp only [List.append_assoc]); rfl, ?_⟩
           grind [Event.quiet]))

/-- Only what follows an input writes. -/
theorem _root_.Machine.Act.unwriting (a : Act i n m s h s' h') (hi : i ≠ .deliver)
    (hw : s.writing = none) : s'.writing = none := by
  acts a
  case write => exact absurd ‹_› hi
  all_goals first
    | exact hw
    | rfl

end State
end Machine
