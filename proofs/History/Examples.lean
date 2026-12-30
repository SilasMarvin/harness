import History.Consequences

/-! Journals that are legal and journals that are not, to check the rules by. -/

namespace History

/-- The model decides whether a journal is legal. -/
theorem legal_iff_run {es : List Entry} (hc : ∀ e ∈ es, e.Counted) :
    Legal es ↔ (St.run 0 es .new).isOk = true := by
  constructor
  · intro h
    obtain ⟨s, hs, -⟩ := h.run 0
    rw [hs]
    rfl
  · intro h
    have := run_agrees es [] 0 means_new legal_nil hc
    cases hr : St.run 0 es .new with
    | ok s => rw [hr] at this; exact this.1
    | error p => rw [hr] at h; simp [Except.isOk, Except.toBool] at h

private def user : Entry := .message ⟨.user, [], []⟩ false
private def reply (calls : List Nat) : Entry := .message ⟨.assistant, calls, []⟩ true
private def results (calls : List Nat) : Entry := .message ⟨.tool, [], calls⟩ false

/-- Two calls, one of them parked across a restart, answered in two messages; then the same id used
again. -/
example : Legal [.spawned false, user, reply [1, 2], .parked 2, results [1], .finished (some .shutDown),
    .spawned true, .unparked 2, results [2], reply [1], results [1], reply []] := by
  rw [legal_iff_run (by simp [user, reply, results, Entry.Counted])]; decide

/-- A checkpoint keeps the turn count and the reply; an interrupt follows it. -/
example : Legal [user, reply [], .checkpoint ⟨[⟨.assistant, [], []⟩], 1, true, false⟩,
    .interrupted false, .checkpoint ⟨[⟨.assistant, [], []⟩], 1, true, true⟩, user] := by
  rw [legal_iff_run (by simp [user, reply, Entry.Counted, maxTurns])]; decide

/-- A user message cannot follow an open call. -/
example : ¬ Legal [user, reply [1], user] := by
  rw [legal_iff_run (by simp [user, reply, Entry.Counted])]; decide

/-- A call has one result. -/
example : ¬ Legal [user, reply [1], results [1], results [1]] := by
  rw [legal_iff_run (by simp [user, reply, results, Entry.Counted])]; decide

/-- A checkpoint cannot drop the turn count. -/
example : ¬ Legal [user, reply [], .checkpoint ⟨[⟨.user, [], []⟩], 0, false, false⟩] := by
  rw [legal_iff_run (by simp [user, reply, Entry.Counted, maxTurns])]; decide

/-- The rules do not look for an interrupt's note: this one has none before it. -/
example : Legal [.interrupted true] := by
  rw [legal_iff_run (by simp [Entry.Counted])]; decide

end History
