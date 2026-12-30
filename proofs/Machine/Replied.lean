import Machine.Stages

/-!
# What becomes of the calls that a reply opened
-/

namespace Machine

open History

namespace State

variable {i : Input} {n m op c : Nat} {s s' t u : State} {h h' : Option Held}

/-- An answer to `c` is among those the kernel gives to what is open, unless `c` is parked. -/
theorem answers_unparked (hc : Unparked c s.history) :
    ∃ e ∈ s.answers.map (·.entry), e.answers c := by
  have h : (⟨results [c], s.answerSource⟩ : Item) ∈ s.answers := by
    simp only [answers, List.mem_map, List.mem_filter]
    exact ⟨c, ⟨hc.1, by simp [hc.2]⟩, rfl⟩
  exact ⟨_, List.mem_map_of_mem h, by simp [results, Entry.answers]⟩

theorem Resolves.answers (r : Resolves s s') (k : Stage op s) (g : Sound s) (q : Queued s)
    (g' : Sound s') (q' : Queued s') (hf : s.failed = false) (hf' : s'.failed = false)
    (hc : ∀ last, Chain s.now s.queue last → Unparked c last) :
    Bare s' ∨ ∃ w, s'.queue = s.queue ++ [w] ∧ ∃ e ∈ w.entries, e.answers c := by
  have hp := k.phase g
  have here : s.op = .none ∨ (∃ d max, s.op = .dispatch d max) → Unparked c s.history := fun h =>
    hc _ (q.unchanged g hf (g.records_only hp (by rcases h with h | ⟨_, _, h⟩ <;> simp [h, ending])
      (k.calls g)))
  rcases r with ⟨h1, h2, h3⟩ | ⟨h1, h2, items, next, h3, h4⟩
  · refine .inl (.of_history g' q' hf' (h2 ▸ hp) h1 fun c' h => ?_)
    rcases h3 with h3 | ⟨h3, h4⟩
    · simp [Unparked, h3] at h
    · obtain ⟨e, he, -⟩ := answers_unparked (h3 ▸ h)
      simp [h4] at he
  · rcases h4 with ⟨x, o, text, rfl⟩ | ⟨h4, h5⟩
    · left
      intro last hl c' h
      rw [h3] at hl
      obtain ⟨u, -, h5⟩ := chain_append hl
      simp [Unparked, report_shuts h5] at h
    · obtain ⟨e, he, h6⟩ := answers_unparked (here h4)
      refine .inr ⟨_, h3, e, ?_, h6⟩
      rcases h5 with rfl | rfl <;> simp only [Write.entries, List.map_append]
      · exact he
      · exact List.mem_append_left _ he

/-- Only a call of a dispatch is parked. -/
theorem _root_.Machine.Act.parks (a : Act i n m s h s' h') {w : Write}
    (hq : s'.queue = s.queue ++ [w]) (hc : s.calls = [])
    (hp : s.phase = .running ∨ s.phase = .finishing) (hr : s.resume = none) :
    .parked c ∉ w.entries := by
  intro h1
  simp only [Write.entries, List.mem_map] at h1
  obtain ⟨x, h1, h2⟩ := h1
  acts a
  case writeLast hx =>
    simp only [List.append_cancel_left_eq, List.cons.injEq, and_true] at hq
    subst hq
    cases hx <;> simp [give, carryOn] at h1 <;> grind
  all_goals first
    | (simp at hq; done)
    | (rw [‹s.queue = _ :: _›] at hq
       have := congrArg List.length hq
       simp at this
       try omega
       done)
    | (simp [hc] at *; done)
    | (simp [hr] at *; done)
    | (rcases hp with hp | hp <;> simp [hp] at *; done)
    | skip
  all_goals
    simp only [List.append_cancel_left_eq, List.cons.injEq, and_true] at hq
    subst hq
    first
      | (simp [agent, give, results, answers] at h1; grind)
      | (simp only [reportItems] at h1; grind [results])

/-- Each call that a reply of `op` asks for is answered by a later write, or the kernel is about to
answer it. This is so unless a write failed or `Q` holds. -/
def Upheld (Q : Prop) (op : Nat) (s : State) : Prop := Failed s.log ∨ Q ∨
  ∀ before items after c, s.writes = before ++ items :: after → Replies op c items →
    (∃ e ∈ after.flatMap (·.map (·.entry)), e.answers c) ∨
      Stage op s ∧ ∀ last, Chain s.now s.queue last → Unparked c last

theorem Upheld.act {Q Q' : Prop} (k : Upheld Q op s) (w : Within i s h) (w' : Within i s' h')
    (a : Act i n m s h s' h') (hq : Q → Q') (hb : s.landed = some op → i.goesOn = true →
      (∃ p ∈ s.pending, p.dropped = false) → s'.log = s.log → Q') : Upheld Q' op s' := by
  obtain ⟨es, hl, -⟩ := a.returns
  by_cases hF : Failed s'.log
  · exact .inl hF
  have hF0 : ¬ Failed s.log := fun h => hF (hl ▸ failed_append h es)
  have hf' : s'.failed = false := by
    cases h : s'.failed with
    | true => exact absurd (w'.failure h) hF
    | false => rfl
  have hf : s.failed = false := by
    cases h : s.failed with
    | true => exact absurd (w.failure h) hF0
    | false => rfl
  have hi : i.fails = true → s.writing = none := fun h => by
    cases hw : s.writing with
    | none => rfl
    | some v => exact absurd (w.fails h (by simp [hw])) hF0
  refine .inr (Classical.or_iff_not_imp_left.mpr fun hQ => ?_)
  have k := (k.resolve_left hF0).resolve_left fun h => hQ (hq h)
  -- What was open and is not answered now stays so.
  have old : ∀ c, (Stage op s ∧ ∀ last, Chain s.now s.queue last → Unparked c last) →
      (∃ v, s'.queue = s.queue ++ [v] ∧ ∃ e ∈ v.entries, e.answers c) ∨
        Stage op s' ∧ ∀ last, Chain s'.now s'.queue last → Unparked c last := by
    intro c ⟨h1, h2⟩
    refine Classical.or_iff_not_imp_left.mpr fun hv => ?_
    have hp := h1.phase w.sound
    obtain ⟨es, ⟨-, h3⟩, h4, h5⟩ := a.adds hf' hi (by rcases hp with h | h <;> simp [h]) w.idle
    have h6 : ∀ last, Chain s'.now s'.queue last → Unparked c last := fun last' hc => by
      obtain ⟨last, h6, h7⟩ := h3 last' hc
      rcases h4 with rfl | ⟨v, h4⟩
      · cases h7; exact h2 _ h6
      · obtain rfl := h5 v h4
        refine (all_unparked h7 (h2 last h6) fun e he h => ?_).resolve_right fun h => hv ⟨v, h4, h⟩
        have hr : s.resume = none := by
          have := w.sound.phase
          rcases hp with h | h <;> rw [h] at this <;> exact this.1
        exact a.parks h4 (h1.calls w.sound) hp hr (h ▸ he)
    refine ⟨?_, h6⟩
    rcases a.stages w.sound hf' h1 with h7 | h7 | ⟨h7, h8, h9, h10⟩
    · exact h7
    · rcases h7.answers h1 w.sound w.queued w'.sound w'.queued hf hf' h2 with h8 | h8
      · obtain ⟨last, h9, -⟩ := w'.queued.chained hf'
        exact absurd (h6 last h9) (h8 last h9 c)
      · exact absurd h8 hv
    · exact absurd (hb h7 h8 h9 h10) hQ
  intro before items after c hs hr
  rcases a.given hf' w.sound.new_writing with ⟨h1, h2⟩ | ⟨v, h1, h2, h3⟩
  · rcases k before items after c (h1 ▸ hs) hr with h | h
    · exact .inl h
    · exact .inr ((old c h).resolve_left fun ⟨v, h, _⟩ => h2 v h)
  · rw [h3] at hs
    rcases List.eq_nil_or_concat after with rfl | ⟨after, last, rfl⟩
    · obtain ⟨-, h4⟩ := List.append_inj' hs rfl
      obtain rfl := List.singleton_inj.mp h4
      obtain ⟨r, h5, rfl, h6, h7, h8⟩ := a.newReply h1 hr
      refine .inr ⟨.inl ⟨h8, fun o r l h => ?_⟩, fun last hc => ?_⟩
      · simp only [thens, h1, h2, List.map_append, ← List.append_assoc] at h
        rcases List.mem_append.mp h with h | h
        · have := w.sound.records_only (.inl h7) (by simp [h6, ending])
            (w.sound.no_calls (by simp [h6])) _ h
          simp [Then.isRecord] at this
        · simp at h; exact h.2.2
      · rw [h1] at hc
        obtain ⟨u, -, h9⟩ := chain_append hc
        exact reply_unparked (all_one h9) h5
    · rw [List.concat_eq_append, ← List.cons_append, ← List.append_assoc] at hs
      obtain ⟨h4, h5⟩ := List.append_inj' hs rfl
      obtain rfl := List.singleton_inj.mp h5
      rw [List.concat_eq_append, List.flatMap_append]
      rcases k before items after c h4 hr with ⟨e, he, h⟩ | h
      · exact .inl ⟨e, List.mem_append_left _ he, h⟩
      · refine (old c h).imp (fun ⟨v', h6, e, he, h⟩ => ?_) id
        rw [h1] at h6
        obtain rfl := List.singleton_inj.mp (List.append_cancel_left h6)
        exact ⟨e, List.mem_append_right _ (by simpa [Write.entries] using he), h⟩

end State
end Machine
