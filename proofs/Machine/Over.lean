import Machine.Outstanding
import Machine.Heard
import Machine.Reports

/-!
# How often the driver can answer
-/

namespace Machine

open History

/-- What settles something after `log` does so after more. -/
theorem settles_append {log : List Event} {ask x : Event} (h : ask.Settles log x)
    (more : List Event) : ask.Settles (log ++ more) x := by
  unfold Event.Settles at *
  split at h <;> try exact h
  unfold Event.EndsChain at *
  split at h <;> try exact h
  · exact ⟨h.1, asked_append more h.2⟩
  · exact ⟨h.1, h.2.imp (asked_append more) (.imp (asked_append more) (asked_append more))⟩

open Classical in
/-- Each answer is to another thing that was asked for. `used` holds where. -/
theorem answers_used (log : List Event) : ∃ used : List Nat, used.Nodup ∧
    used.length = answers log ∧ ∀ n ∈ used, ∃ past ask rest, log = past ++ ask :: rest ∧
      past.length = n ∧ ask.isAsk = true ∧ ∃ x ∈ rest, ask.Settles log x := by
  induction log using snoc_induction with
  | nil => exact ⟨[], .nil, by simp [answers], by simp⟩
  | snoc log e ih =>
    obtain ⟨used, h1, h2, h3⟩ := ih
    have count : answers (log ++ [e]) = answers log +
        if ∃ i, e = .input i ∧ i.Answers log then 1 else 0 := by
      have old : ∀ n ∈ List.range log.length, (decide (∃ i, (log ++ [e])[n]? = some (.input i) ∧
          i.Answers ((log ++ [e]).take n)) = true ↔
            decide (∃ i, log[n]? = some (.input i) ∧ i.Answers (log.take n)) = true) := by
        intro n hn
        have hn := List.mem_range.mp hn
        rw [List.getElem?_append_left hn, List.take_append_of_le_length (Nat.le_of_lt hn)]
      unfold answers
      rw [List.length_append, List.length_singleton, List.range_succ, List.countP_append,
        List.countP_congr old]
      simp
    have up : ∀ n ∈ used, ∃ past ask rest, log ++ [e] = past ++ ask :: rest ∧
        past.length = n ∧ ask.isAsk = true ∧ ∃ x ∈ rest, ask.Settles (log ++ [e]) x := by
      intro n hn
      obtain ⟨past, ask, rest, h4, h5, h6, x, h7, h8⟩ := h3 n hn
      exact ⟨past, ask, rest ++ [e], by simp [h4], h5, h6, x, List.mem_append_left _ h7,
        settles_append h8 _⟩
    by_cases he : ∃ i, e = .input i ∧ i.Answers log
    · obtain ⟨i, rfl, past, ask, rest, h4, h5, h6, h7⟩ := id he
      refine ⟨past.length :: used, List.nodup_cons.mpr ⟨fun hn => ?_, h1⟩, ?_, ?_⟩
      · obtain ⟨past', ask', rest', h8, h9, -, x, h10, h11⟩ := h3 _ hn
        obtain ⟨rfl, h12⟩ := List.append_inj (h4.symm.trans h8) h9.symm
        cases h12
        exact h7 x h10 h11
      · have : i.Answers log := by simpa using he
        simp [count, h2, this]
      · intro n hn
        rcases List.mem_cons.mp hn with rfl | hn
        · exact ⟨past, ask, rest ++ [.input i], by rw [h4]; simp, rfl, h5, _,
            List.mem_append_right _ (List.mem_singleton.mpr rfl), settles_append h6 _⟩
        · exact up n hn
    · exact ⟨used, h1, by simp [count, h2, he], up⟩

/-- The driver answers no more than it was asked for. -/
theorem answers_asks (log : List Event) : answers log ≤ asks log := by
  obtain ⟨used, h1, h2, h3⟩ := answers_used log
  have h4 : used.length ≤ ((List.range log.length).filter fun n =>
      (log[n]?.map Event.isAsk).getD false).length := by
    refine h1.length_le_of_subset fun n hn => ?_
    obtain ⟨past, ask, rest, rfl, rfl, h, -⟩ := h3 n hn
    simp [h]
  have h5 : ∀ log : List Event, ((List.range log.length).filter fun n =>
      (log[n]?.map Event.isAsk).getD false).length = asks log := by
    intro log
    induction log using snoc_induction with
    | nil => simp [asks]
    | snoc log e ih =>
      simp only [asks, List.length_append, List.length_cons, List.length_nil, Nat.zero_add,
        List.range_succ, List.filter_append, List.countP_append, List.countP_singleton] at ih ⊢
      rw [← ih]
      congr 1
      · refine congrArg _ (List.filter_congr fun n hn => ?_)
        simp [List.getElem?_append_left (List.mem_range.mp hn)]
      · cases h : e.isAsk <;> simp [h]
  exact h2 ▸ Nat.le_trans h4 (Nat.le_of_eq (h5 log))

/-- A call that runs was started and has not ended since. -/
theorem running_open {log : List Event} : ∀ x ∈ running log, ∃ past rest,
    log = past ++ .effect (.startCall x.1 x.2) :: rest ∧
      ∀ how, .input (.callEnded x.1 x.2 how) ∉ rest := by
  induction log using snoc_induction with
  | nil => simp [running]
  | snoc log e ih =>
    intro x hx
    have old : x ∈ running log → (∀ how, e ≠ .input (.callEnded x.1 x.2 how)) → ∃ past rest,
        log ++ [e] = past ++ .effect (.startCall x.1 x.2) :: rest ∧
          ∀ how, .input (.callEnded x.1 x.2 how) ∉ rest := by
      intro h he
      obtain ⟨past, rest, h1, h2⟩ := ih x h
      refine ⟨past, rest ++ [e], by simp [h1], fun how hm => ?_⟩
      rcases List.mem_append.mp hm with hm | hm
      · exact h2 how hm
      · exact he how (List.mem_singleton.mp hm).symm
    simp only [running, List.foldl_append, List.foldl_cons, List.foldl_nil] at hx
    split at hx
    · rcases List.mem_append.mp hx with hx | hx
      · exact old hx (by simp)
      · obtain rfl := List.mem_singleton.mp hx
        exact ⟨log, [], rfl, by simp⟩
    · obtain ⟨hx, hn⟩ := List.mem_filter.mp hx
      refine old hx fun how h => ?_
      cases h
      simp at hn
    · rename_i hn
      exact old hx fun how h => hn _ _ how h

/-- While something is outstanding, the driver can answer. -/
theorem can_answer {log : List Event} (h : ¬ Answered.All log) : ∃ i : Input, i.Answers log := by
  refine Classical.byContradiction fun hn => h ?_
  have none : ∀ past ask rest i, log = past ++ ask :: rest → ask.isAsk = true →
      ask.Settles log (.input i) → (∀ x ∈ rest, ¬ ask.Settles log x) → False :=
    fun past ask rest i h1 h2 h3 h4 => hn ⟨i, past, ask, rest, h1, h2, h3, h4⟩
  refine ⟨?_, fun op ⟨past, e, rest, h1, h2, h3⟩ => ?_, ?_,
    fun call ⟨past, e, rest, h1, h2, h3⟩ => ?_,
    fun ⟨past, e, rest, h1, ⟨cause, h2⟩, h3⟩ => ?_⟩
  · cases hf : inFlight log with
    | none => rfl
    | some items =>
      obtain ⟨past, rest, h1, h2⟩ := inFlight_split hf
      refine (none past _ rest (.written .durable) h1 rfl ⟨_, rfl⟩ fun x hx ⟨how, h⟩ => ?_).elim
      have := h2 x hx
      simp [h, Event.aside] at this
  · subst h2
    exact none past _ rest (.drop op) h1 rfl rfl h3
  · refine List.eq_nil_iff_forall_not_mem.mpr fun x hx => ?_
    obtain ⟨past, rest, h1, h2⟩ := running_open x hx
    exact none past _ rest (.callEnded x.1 x.2 .returned) h1 rfl ⟨_, rfl⟩
      fun y hy ⟨how, h⟩ => h2 how (h ▸ hy)
  · subst h2
    exact none past _ rest (.recovered call) h1 rfl (.inl rfl) h3
  · subst h2
    exact none past _ rest .childrenClosed h1 rfl rfl h3

end Machine
