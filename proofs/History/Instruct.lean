import History.Consequences

/-!
# New instructions for a history

An agent that is resumed with other instructions than its history starts with gets a checkpoint of
the same history under the new ones. The rules allow it.
-/

namespace History

/-- A system message: it uses no tool and has no result. -/
structure Msg.Instructs (m : Msg) : Prop where
  role : m.role = .system
  uses : m.uses = []
  results : m.results = []

/-- `ms` with `system` at its head, in place of the system message it starts with if it does. -/
def instruct (system : Msg) : List Msg → List Msg
  | [] => [system]
  | m :: ms => if m.role = .system then system :: ms else system :: m :: ms

theorem unanswered_silent {m : Msg} (hu : m.uses = []) (ms : List Msg) :
    unanswered (m :: ms) = unanswered ms := by simp [unanswered, hu]

theorem valid_silent {m : Msg} (hm : m.role ≠ .tool) (hu : m.uses = []) (hr : m.results = [])
    {ms : List Msg} : Valid (m :: ms) ↔ Valid ms := by
  have fits : ∀ before x, Fits (m :: before) x ↔ Fits before x := by
    intro before x
    have e := unanswered_silent hu before
    constructor <;> rintro ⟨h1, h2, h3, h4, h5, h6⟩
    · exact ⟨e ▸ h1, h2, h3, h4, e ▸ h5, h6⟩
    · exact ⟨e.symm ▸ h1, h2, h3, h4, e.symm ▸ h5, h6⟩
  constructor
  · intro h before x after e
    exact (fits before x).mp (h (m :: before) x after (by simp [e]))
  · intro h before x after e
    cases before with
    | nil =>
      cases e
      exact ⟨by simp [unanswered], by simp [hu], by simp [hu], by simp [hr, hm], by simp [hr],
        by simp [hr]⟩
    | cons y before =>
      cases e
      exact (fits before x).mpr (h before x after rfl)

/-- The first message of a history, if it is a system message, is one that `Instructs`. -/
theorem Valid.first {m : Msg} {ms : List Msg} (h : Valid (m :: ms)) (hm : m.role = .system) :
    m.Instructs := by
  have f := h [] m ms rfl
  refine ⟨hm, ?_, ?_⟩
  · exact Classical.byContradiction fun hn => by simp [f.usesPlaced hn] at hm
  · exact Classical.byContradiction fun hn => by simp [f.resultsPlaced.mp hn] at hm

variable {system : Msg} {ms : List Msg}

theorem Msg.Instructs.valid (s : system.Instructs) (h : Valid ms) : Valid (instruct system ms) := by
  have key : ∀ ms, Valid ms → Valid (system :: ms) := fun ms h =>
    (valid_silent (by simp [s.role]) s.uses s.results).mpr h
  cases ms with
  | nil => exact key _ h
  | cons m ms =>
    by_cases hm : m.role = .system
    · have f := h.first hm
      rw [instruct, ite_eq_left hm]
      exact key _ ((valid_silent (by simp [hm]) f.uses f.results).mp h)
    · rw [instruct, ite_eq_right hm]
      exact key _ h

theorem Msg.Instructs.unanswered (s : system.Instructs) (h : Valid ms) :
    unanswered (instruct system ms) = unanswered ms := by
  cases ms with
  | nil => exact unanswered_silent s.uses _
  | cons m ms =>
    by_cases hm : m.role = .system
    · rw [instruct, ite_eq_left hm, unanswered_silent s.uses, unanswered_silent (h.first hm).uses]
    · rw [instruct, ite_eq_right hm, unanswered_silent s.uses]

theorem Msg.Instructs.assistants (s : system.Instructs) :
    assistants (instruct system ms) = assistants ms := by
  unfold instruct
  repeat' split
  all_goals simp_all [History.assistants, s.role]

theorem instruct_ne_nil : instruct system ms ≠ [] := by
  unfold instruct
  repeat' split
  all_goals simp

theorem instruct_last {m : Msg} (h : ms.getLast? = some m) (hm : m.role = .assistant) :
    (instruct system ms).getLast? = some m := by
  unfold instruct
  split
  · simp at h
  · rename_i x ms
    split
    · rename_i hx
      cases ms with
      | nil => simp only [List.getLast?_singleton, Option.some.injEq] at h; subst h; simp [hm] at hx
      | cons y ms => simpa using h
    · simpa using h

/-- The messages of a history hold no more turns than it counts. -/
theorem LegalFrom.assistants_le {start : Ckpt} (hs : assistants start.messages ≤ start.turns)
    {es : List Entry} (h : LegalFrom start es) :
    assistants (messages start es) ≤ turns start es := by
  induction es using snoc_induction with
  | nil => exact hs
  | snoc es e ih =>
    obtain ⟨h, a⟩ := legal_snoc.mp h
    have := ih h
    rw [messages_snoc, turns_snoc]
    cases e with
    | message m reply =>
      simp only [assistants_append, Entry.isTurn]
      have h1 : assistants [m] = if m.role = .assistant then 1 else 0 := by
        simp [assistants, List.countP_singleton]
      rw [h1]
      split <;> simp_all <;> omega
    | checkpoint c =>
      have := a.2.1.turnsKept
      have := a.2.2.2.1
      simp only [Entry.isTurn]
      omega
    | _ => simpa [Entry.isTurn] using this

/-- The checkpoint that changes the instructions may come after any history that has messages and no
open call. -/
theorem allowed_instruct {start : Ckpt} {past : List Entry} {c : Ckpt}
    (s : system.Instructs) (h : LegalFrom start past) (hs : start = .empty ∨ Standalone start)
    (closed : openCalls start past = []) (nonempty : messages start past ≠ [])
    (bound : turns start past ≤ maxTurns)
    (messages : c.messages = instruct system (messages start past))
    (turns : c.turns = turns start past) (reply : c.reply = true ↔ EndsInReply start past)
    (interrupted : c.interrupted = true ↔ IsInterrupted start past) :
    Allowed start past (.checkpoint c) := by
  have hv : Valid (History.messages start past) := h.valid (by
    rcases hs with rfl | hs
    · exact valid_nil
    · exact hs.valid)
  have hn : c.messages ≠ [] := messages ▸ instruct_ne_nil
  refine ⟨closed, ⟨?_, ?_, ?_, by omega, fun hc => absurd hc hn, fun hr => ?_⟩,
    fun hc => absurd hc hn, turns, reply, interrupted⟩
  · rw [messages]; exact s.valid hv
  · rw [messages, s.unanswered hv]; exact closed
  · rw [messages, s.assistants, turns]
    exact h.assistants_le (by
      rcases hs with rfl | hs
      · simp [Ckpt.empty, assistants]
      · exact hs.turnsKept)
  · obtain ⟨m, h1, h2⟩ := EndsInReply.last (by
      rcases hs with rfl | hs
      · simp [Ckpt.empty]
      · exact hs.replyKept) h (reply.mp hr)
    exact ⟨m, by rw [messages]; exact instruct_last h1 h2, h2⟩

end History
