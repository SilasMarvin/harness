import Machine.Concerns

/-!
# What becomes active
-/

namespace Machine

open History

namespace State

variable {i : Input} {n m op : Nat} {s s' t u : State} {h h' : Option Held}

/-- The pending operation `p` becomes the one in progress, or in hand. -/
structure Turn (p : Pending) (s : State) (h : Option Held) (s' : State) (h' : Option Held) :
    Prop where
  pending : s.pending = p :: s'.pending
  hand : h = none
  free : s.Free p.request
  log : s'.log = s.log
  samples : s'.samples = s.samples
  telling : s'.telling = s.telling
  landed : s'.landed = none
  queue : s'.queue = s.queue
  op : s'.op = .none ∧ h' = some p.held ∨ h' = none ∧ ∃ max, s'.op = .dispatch p.op max

theorem named_snoc {q : List Write} {v : Write}
    (h : ∃ w ∈ q ++ [v], ∃ item ∈ w.items, item.IsOf op) :
    (∃ w ∈ q, ∃ item ∈ w.items, item.IsOf op) ∨ ∃ item ∈ v.items, item.IsOf op := by
  obtain ⟨w, hw, h⟩ := h
  rcases List.mem_append.mp hw with hw | hw
  · exact .inl ⟨w, hw, h⟩
  · exact .inr (List.mem_singleton.mp hw ▸ h)

/-- An operation becomes active when its turn comes. A dropped one is no sample. -/
theorem _root_.Machine.Act.activates (a : Act i n m s h s' h') (g : Sound s)
    (p : Placed (brought s.log) i s h) (hd : i.drops = false) (hb : ∀ op r, i ≠ .begin op r) :
    (∀ t, s'.Active h' t → s.Active h t ∨ NoBegin (brought s.log) t) ∧
        s'.pending.Sublist s.pending ∨
      ∃ p, Turn p s h s' h' ∧ (p.request = .sample → i.goesOn = true) := by
  have k2 : ∀ r, s.resume = some r → NoBegin (brought s.log) r.op :=
    fun r h => (p.resume r h).noBegin
  have k5 : ∀ w ∈ s.waits, NoBegin (brought s.log) w.op :=
    fun w h => ⟨_, (p.waits w h).1, by simp⟩
  have k1 : ∀ w, s.writing = some w → ∀ t ∈ w.next.owed, NoBegin (brought s.log) t :=
    fun w h t ht => (p.thens _ (by simp [thens, h]) t ht).noBegin
  have k7 : ∀ w, s.writing = some w → ∀ op r l, w.next = .done op r l → s.op = .writing op :=
    fun w h op r l hw => g.done op r l (by simp [thens, h, hw])
  have k8 := g.kept
  clear p g
  generalize NoBegin (brought s.log) = K at *
  cases a
  case next p rest hg _ _ hf =>
    exact .inr ⟨p, ⟨‹_›, rfl, hf, rfl, rfl, rfl, rfl, rfl, .inl ⟨hf.1, rfl⟩⟩, fun _ => hg⟩
  case nextDropped p rest hd' hp hf _ =>
    refine .inr ⟨p, ⟨hp, rfl, hf, rfl, rfl, rfl, rfl, rfl, .inr ⟨rfl, _, rfl⟩⟩, fun h => ?_⟩
    simpa [h, isDispatch] using k8 p (by simp [hp]) hd'
  all_goals (try cases ‹Lost _ _ _ _›)
  all_goals try (rcases ‹i = .drop _ ∨ i = .returned› with rfl | rfl <;> cases hd; done)
  all_goals (try forms)
  all_goals
    unfold Active
    left
    refine ⟨?_, ?_⟩
    rotate_left
    · first
        | exact List.Sublist.refl _
        | (simp [*]; done)
        | exact absurd ‹i = .begin _ _› (hb _ _)
        | (simp [Input.drops] at hd; done)
        | (simp_all [Input.drops]; done)
  case spawn =>
    intro t ht
    rcases ht with h | h | h | h | h | h
    rotate_right
    rcases named_snoc h with h | ⟨_, h1, h2⟩
    rotate_left
    have := spawn_isOf h1 h2
    all_goals grind [Op.ticket]
  case resumeWrite =>
    intro t ht
    rcases ht with h | h | h | h | h | h
    rotate_right
    rcases named_snoc h with h | ⟨_, h1, h2⟩
    rotate_left
    have := resume_isOf h1 h2
    all_goals grind [Op.ticket]
  case writeLast =>
    intro t ht
    rcases ht with h | h | h | h | h | h
    rotate_right
    rcases named_snoc h with h | ⟨_, h1, h2⟩
    rotate_left
    have := checked_isOf ‹_› h1 h2
    all_goals grind [Op.ticket]
  case report =>
    intro t ht
    rcases ht with h | h | h | h | h | h
    rotate_right
    rcases named_snoc h with h | ⟨_, h1, h2⟩
    rotate_left
    have := report_isOf h1 h2
    all_goals grind [Op.ticket]
  case answerOpen =>
    intro t ht
    rcases ht with h | h | h | h | h | h
    rotate_right
    rcases named_snoc h with h | ⟨_, h1, h2⟩
    rotate_left
    have := answers_isOf h1 h2
    all_goals grind [Op.ticket]
  case finish =>
    intro t ht
    rcases ht with h | h | h | h | h | h
    rotate_right
    rcases named_snoc h with h | ⟨_, h1, h2⟩
    rotate_left
    have := finish_isOf h1 h2
    all_goals grind [Op.ticket]
  case finishAgain =>
    intro t ht
    rcases ht with h | h | h | h | h | h
    rotate_right
    rcases named_snoc h with h | ⟨_, h1, h2⟩
    rotate_left
    have := finish_isOf h1 h2
    all_goals grind [Op.ticket]
  case callReturned d _ _ _ source _ _ _ _ _ _ _ _ hc _ =>
    intro t ht
    rcases ht with h | h | h | h | h | h
    rotate_right
    rcases named_snoc h with h | ⟨_, h1, h2⟩
    rotate_left
    have h3 := (not_isOf h1 h2).2
    have : source = .cancelled ∨ ∃ call, source = .returned d call := by
      unfold callSource at hc
      grind
    rcases this with rfl | ⟨_, rfl⟩
    · exact absurd h3 id
    · exact .inl (.inr (.inl (by simpa [Op.ticket, *] using h3)))
    all_goals grind [Op.ticket]
  all_goals first
    | exact fun t h => .inl h
    | (simp [Input.drops] at hd; done)
    | (intro t ht
       rcases ht with h | h | h | h | h | h
       rotate_right
       rcases named_snoc h with h | ⟨_, h1, h2⟩
       rotate_left
       first | exact absurd rfl (not_isOf h1 h2).1 | exact absurd (not_isOf h1 h2).2 id
       all_goals grind [Op.ticket])
    | grind [Op.ticket, Then.owed, Input.drops]
    | (have k1 := k1 _ ‹s.writing = some _›
       have k7 := k7 _ ‹s.writing = some _›
       try rcases ‹_ = Then.spawned _ ∨ _› with rfl | rfl
       all_goals grind [Op.ticket, Then.owed])

end State
end Machine
