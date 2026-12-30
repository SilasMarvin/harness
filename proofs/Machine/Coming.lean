import Machine.Good
import Machine.Writes

/-!
# What becomes durable unless a write fails
-/

namespace Machine

open History

/-- A call that is open stays so until it is answered. -/
theorem stays_open {e : Entry} {h t : St} {c : Nat} (k : h.next e = .ok t) (hc : c ∈ h.opened) :
    c ∈ t.opened ∨ e.answers c := by
  have hn : h.opened ≠ [] := List.ne_nil_of_mem hc
  cases e with
  | message m reply =>
    simp only [St.next, St.append] at k
    repeat' split at k
    all_goals try (simp at k; done)
    simp only [St.answer] at k
    split at k
    · simp at k
    rw [close_eq] at k
    split at k
    · simp at k
    rename_i opened parked hr
    split at hr
    · simp only [Option.some.injEq, Prod.mk.injEq] at hr
      cases k
      by_cases ha : c ∈ m.results
      · exact .inr ha
      · refine .inl ?_
        simp only [← hr.1, List.mem_filter]
        exact ⟨hc, by simpa using ha⟩
    · simp at hr
  | checkpoint c' => simp [St.next, St.replace, hn] at k
  | interrupted note => simp [St.next, hn] at k
  | parked call =>
    simp only [St.next] at k
    split at k <;> cases k
    exact .inl hc
  | unparked call =>
    simp only [St.next] at k
    split at k <;> cases k
    exact .inl hc
  | _ => cases k; exact .inl hc

theorem all_opens {es : List Entry} {h t : St} {c : Nat} (k : St.all es h = .ok t)
    (hc : c ∈ h.opened) : c ∈ t.opened ∨ ∃ e ∈ es, e.answers c := by
  induction es generalizing h with
  | nil => cases k; exact .inl hc
  | cons e es ih =>
    simp only [St.all] at k
    split at k
    · rename_i s hs
      rcases stays_open hs hc with h1 | h1
      · exact (ih k h1).imp id fun ⟨x, hx, h⟩ => ⟨x, List.mem_cons_of_mem _ hx, h⟩
      · exact .inr ⟨e, List.mem_cons_self .., h1⟩
    · simp at k

theorem chain_append {ws : List Write} {w : Write} {h last' : St} (c : Chain h (ws ++ [w]) last') :
    ∃ last, Chain h ws last ∧ St.all w.entries last = .ok last' := by
  induction ws generalizing h with
  | nil => obtain ⟨t, h1, rfl⟩ := c; exact ⟨h, rfl, h1⟩
  | cons v ws ih =>
    obtain ⟨t, h1, h2⟩ := c
    obtain ⟨last, h3, h4⟩ := ih h2
    exact ⟨last, ⟨t, h1, h3⟩, h4⟩

theorem chain_all {ws : List Write} {h last : St} (c : Chain h ws last) :
    St.all (ws.flatMap Write.entries) h = .ok last := by
  induction ws generalizing h with
  | nil => cases c; rfl
  | cons w ws ih =>
    obtain ⟨t, h1, h2⟩ := c
    rw [List.flatMap_cons, all_append, h1]
    exact ih h2

namespace State

variable {i : Input} {n m : Nat} {s s' t : State} {h h' : Option Held}

/-- The entries that are durable, those in flight, and those that wait. -/
def coming (s : State) : List Entry :=
  (book s.log).durable ++ (book s.log).flight.getD [] ++ s.queue.flatMap Write.entries

/-- The entries `es` come on top, and may follow what came before. -/
def Adds (s s' : State) (es : List Entry) : Prop := s'.coming = s.coming ++ es ∧
  ∀ last', Chain s'.now s'.queue last' →
    ∃ last, Chain s.now s.queue last ∧ St.all es last = .ok last'

/-- What an action does to the writes that wait. -/
theorem _root_.Machine.Act.queues (a : Act i n m s h s' h') (hf : s'.failed = false) :
    s'.queue = s.queue ∨ (∃ w, s'.queue = s.queue ++ [w] ∧ s'.writing = s.writing) ∨
      s.writing = none ∧ s'.writing ≠ none := by
  acts a <;> first
    | exact .inl trivial
    | grind

theorem _root_.Machine.Act.adds (a : Act i n m s h s' h') (hf : s'.failed = false)
    (hi : i.fails = true → s.writing = none) (hn : s.phase ≠ .new)
    (hd : s.writing = none → (book s.log).flight = none) :
    ∃ es, Adds s s' es ∧ (es = [] ∨ ∃ w, s'.queue = s.queue ++ [w]) ∧
      ∀ w, s'.queue = s.queue ++ [w] → es = w.entries := by
  by_cases hw : s'.writing = s.writing
  · obtain ⟨⟨es, hl, hq⟩, hh⟩ := a.quiet hw
    have hb : book s'.log = book s.log := by rw [hl, book_quiet hq]
    have hh : s'.history = s.history := by
      rcases hh with h | ⟨_, _, _, _, _, h, -⟩
      · exact h.1
      · exact absurd h hn
    have hnow : s'.now = s.now := by simp only [now, hw, hh]
    rcases a.queues hf with h1 | ⟨w, h1, -⟩ | ⟨h1, h2⟩
    · exact ⟨[], ⟨by simp [coming, hb, h1], fun last hc => ⟨last, by rwa [hnow, h1] at hc, rfl⟩⟩,
        .inl rfl, by simp [h1]⟩
    · refine ⟨w.entries, ⟨by simp [coming, hb, h1], fun last hc => ?_⟩, .inr ⟨w, h1⟩,
        fun v hv => ?_⟩
      rotate_left
      · simp only [h1, List.append_cancel_left_eq, List.cons.injEq, and_true] at hv
        rw [hv]
      rw [hnow, h1] at hc
      exact chain_append hc
    · exact absurd (hw.trans h1) h2
  · rcases a.moves hw (fun h => absurd h hn) with
      ⟨w, rest, after, h1, h2, h3, h4, h5, -, -, h7, h8⟩ | ⟨-, h2, -, ⟨es, hl, hq⟩, -, w, h3, h4⟩
    · refine ⟨[], ⟨?_, fun last hc => ⟨last, ?_, rfl⟩⟩, .inl rfl, fun v hv => ?_⟩
      rotate_right
      · have := congrArg List.length hv
        simp [h2, h8] at this
        omega
      · simp [coming, h7, h8, h2, book_snoc, Book.after, hd h1, Write.entries]
      · rw [h8] at hc
        rw [show s.now = s.history by simp [now, h1], h2]
        exact ⟨after, h3, by simpa [now, h4] using hc⟩
    · have hb : book s'.log = book s.log := by rw [hl, book_quiet hq]
      have hq' : s'.queue = s.queue := by
        rcases a.queues hf with h | ⟨w, -, h⟩ | ⟨h, -⟩
        · exact h
        · exact absurd h hw
        · simp [h3] at h
      have hh : s'.history = w.after := by
        rcases h4 with ⟨-, h4⟩ | ⟨rfl | rfl, -⟩
        · exact h4
        · simp [hi rfl] at h3
        · simp [hi rfl] at h3
      have hnow : s'.now = s.now := by simp [now, h2, h3, hh]
      exact ⟨[], ⟨by simp [coming, hb, hq'], fun last hc => ⟨last, by rwa [hnow, hq'] at hc, rfl⟩⟩,
        .inl rfl, by simp [hq']⟩

end State
end Machine
