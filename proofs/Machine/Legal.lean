import Machine.Shape

/-!
# What the kernel writes of its own accord is legal
-/

namespace Machine

open History

theorem run_ok {es : List Entry} {h t : St} (pos : Nat) :
    St.run pos es h = .ok t ↔ St.all es h = .ok t := by
  induction es generalizing h pos with
  | nil => simp [St.run, St.all]
  | cons e es ih => simp only [St.run, St.all]; cases h.next e <;> simp [ih]

theorem give_entries (op : Nat) (ms : List Msg) :
    (give op ms).map (·.entry) = ms.map (.message · false) := by simp [give, Function.comp_def]

theorem all_give {op : Nat} {ms : List Msg} {h t : St} (k : checkAll h ms = .ok t) :
    St.all ((give op ms).map (·.entry)) h = .ok t := by
  rw [give_entries]; exact (run_ok 0).mp k

/-- Each of the open calls `cs` may be given a result, one after the other. -/
theorem all_results (source : Source) {cs : List Nat} {h : St} (hc : ∀ c ∈ cs, c ∈ h.opened)
    (hn : cs.Nodup) :
    ∃ t, St.all ((cs.map fun c => (⟨results [c], source⟩ : Item)).map (·.entry)) h = .ok t ∧
      t.opened = h.opened.filter (· ∉ cs) ∧ t.parked = h.parked.filter (· ∉ cs) ∧
      t.turns = h.turns := by
  induction cs generalizing h with
  | nil => exact ⟨h, rfl, (List.filter_eq_self.mpr (by simp)).symm,
    (List.filter_eq_self.mpr (by simp)).symm, rfl⟩
  | cons c cs ih =>
    simp only [List.forall_mem_cons, List.nodup_cons] at hc hn
    obtain ⟨t, h1, h2, h3, h4⟩ := ih (h := ⟨St.without h.opened c, St.without h.parked c, h.turns,
      false, false, false⟩) (fun x hx => mem_without.mpr ⟨hc.2 x hx, by grind⟩) hn.2
    refine ⟨t, ?_, ?_, ?_, h4⟩
    · simp only [List.map_cons, St.all, result_next.mpr ⟨hc.1, rfl⟩]
      exact h1
    · rw [h2]; simp only [St.without, List.filter_filter]; congr 1; funext x; grind
    · rw [h3]; simp only [St.without, List.filter_filter]; congr 1; funext x; grind

/-- A note that was checked may follow any history without open calls. -/
theorem note_next {m : Msg} {h : St} (hm : checkNote (some m) = .ok ()) (ho : h.opened = []) :
    ∃ t, h.next (.message m false) = .ok t ∧ t.opened = [] := by
  simp only [checkNote] at hm
  split at hm
  · simp at hm
  rename_i hr
  split at hm
  · rename_i u hu
    simp only [ne_eq, Decidable.not_not] at hr
    simp only [St.next, St.append, ho, hr]
    simp only [St.append, St.new, hr] at hu
    by_cases h2 : m.uses = [] <;> by_cases h3 : m.results = [] <;> simp_all
  · simp at hm

namespace State

variable {s : State}

theorem report_legal (x : Interrupt) (op : Nat) (text : Bool) (hn : s.history.opened.Nodup)
    (hx : checkNote x.note = .ok ())
    (ht : text = true → s.history.opened = [] ∧ s.history.turns ≠ maxTurns) :
    ∃ t, St.all ((s.reportItems x op text).map (·.entry)) s.history = .ok t ∧ t.opened = [] := by
  have key : ∀ h : St, h.opened = s.history.opened → ∃ t,
      St.all ((({ s with history := h } : State).reportItems x op false).map (·.entry)) h = .ok t ∧
        t.opened = [] := by
    intro h hh
    obtain ⟨t, h1, h2, -⟩ := all_results .cancelled (h := h) (cs := h.opened) (by simp) (hh ▸ hn)
    have h3 : t.opened = [] := by rw [h2]; simp
    unfold reportItems
    simp only [Bool.false_eq_true, ite_false, List.nil_append]
    rw [List.append_assoc, List.map_append, all_append, h1]
    cases hm : x.note with
    | none => simp [St.all, St.next, h3]
    | some m =>
      rw [hm] at hx
      obtain ⟨u, h4, h5⟩ := note_next hx h3
      simp only [St.next] at h4
      simp [St.all, h4, h5, St.next]
  cases text with
  | false => exact key s.history rfl
  | true =>
    obtain ⟨h1, h2⟩ := ht rfl
    obtain ⟨t, h3, h4⟩ := key ⟨[], [], s.history.turns + 1, false, true, false⟩ h1.symm
    refine ⟨t, ?_, h4⟩
    simp only [reportItems, List.append_assoc, List.map_append, List.map_nil, List.nil_append, h1,
      ite_true, Bool.false_eq_true, ite_false] at h3 ⊢
    rw [all_append]
    simp only [List.map_cons, List.map_nil, St.all, St.next, St.append, h1]
    simpa [h2] using h3

/-- After the answers only the parked calls that may be kept are open. -/
theorem answers_legal (hn : s.history.opened.Nodup) :
    ∃ t, St.all (s.answers.map (·.entry)) s.history = .ok t ∧
      (∀ c ∈ t.opened, s.keeps = true ∧ c ∈ s.history.parked ∧ c ∈ t.parked) := by
  obtain ⟨t, h1, h2, h3, -⟩ := all_results s.answerSource (h := s.history)
    (cs := s.history.opened.filter fun c => !(s.keeps && decide (c ∈ s.history.parked)))
    (by simp +contextual) (hn.filter _)
  refine ⟨t, h1, fun c hc => ?_⟩
  rw [h2] at hc
  rw [h3]
  simp only [List.mem_filter] at hc ⊢
  grind

theorem resume_legal {op : Nat} {journal : List Entry} {seed : List Msg} {x : St × Resume}
    (h : s.planResume op journal seed = .ok x) :
    ∃ t, St.all ((resumeItems x.2).map (·.entry)) x.1 = .ok t := by
  unfold planResume at h
  split at h
  · simp at h
  simp only at h
  split at h
  · simp at h
  rename_i history _ _ answered ha
  split at h
  · simp at h
  rename_i t hc
  simp only [Except.ok.injEq] at h
  subst h
  refine ⟨t, ?_⟩
  simp only [resumeItems, agent, List.cons_append, List.map_cons, List.map_append, St.all, St.next,
    all_append]
  split at ha <;> rename_i h1
  · simp only [Except.ok.injEq] at ha
    rw [ite_eq_left h1]
    simp only [List.map_nil, St.all]
    subst ha
    exact all_give hc
  · rw [ite_eq_right h1]
    simp only [List.map_cons, List.map_nil, St.all, ha]
    exact all_give hc

end State
end Machine
