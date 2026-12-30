import History.Replay
import Machine.Quiet

/-!
# Every write is legal
-/

namespace Machine

open History

theorem all_agrees {start : Ckpt} (es past : List Entry) {s s' : St} (h : Means start past s)
    (hl : LegalFrom start past) (hc : ∀ e ∈ es, e.Counted) (hs : St.all es s = .ok s') :
    LegalFrom start (past ++ es) ∧ Means start (past ++ es) s' := by
  induction es generalizing past s with
  | nil =>
    simp only [St.all, Except.ok.injEq] at hs
    simpa [← hs] using ⟨hl, h⟩
  | cons e es ih =>
    have ha := next_agrees h e (hc e (by simp))
    simp only [St.all] at hs
    split at hs
    · rename_i t ht
      rw [ht] at ha
      have := ih (past ++ [e]) ha.2 (legal_snoc.mpr ⟨hl, ha.1⟩) (fun e he => hc e (by simp [he])) hs
      simpa using this
    · simp at hs

theorem newest_split {es before after : List Entry} {c : Ckpt}
    (h : newest es = some (before, c, after)) : es = before ++ .checkpoint c :: after := by
  induction es generalizing before with
  | nil => simp [newest] at h
  | cons e es ih =>
    simp only [newest] at h
    split at h
    · rename_i hn
      simp only [Option.some.injEq, Prod.mk.injEq] at h
      obtain ⟨rfl, rfl, rfl⟩ := h
      simp [← ih hn]
    · split at h <;> simp at h
      obtain ⟨rfl, rfl, rfl⟩ := h
      rfl

/-- What `replay` accepts is legal from its newest checkpoint on. -/
theorem replay_agrees {journal : List Entry} {h : St} (hc : ∀ e ∈ journal, e.Counted)
    (hr : replay journal = .ok h) :
    LegalFrom (origin journal) (later journal) ∧ Means (origin journal) (later journal) h := by
  simp only [replay] at hr
  simp only [origin, later]
  cases hn : newest journal with
  | none =>
    simp only [hn] at hr
    have := run_agrees journal [] 0 means_new legal_nil hc
    rw [hr] at this
    exact this
  | some x =>
    obtain ⟨before, c, after⟩ := x
    have hs := newest_split hn
    simp only [hn] at hr
    have h1 := restore_agrees c (hc (.checkpoint c) (by simp [hs]))
    split at hr
    · rename_i s hr'
      rw [hr'] at h1
      have := run_agrees after [] (before.length + 1) h1.2 legal_nil
        (fun e he => hc e (by simp [hs, he]))
      rw [hr] at this
      exact this
    · simp at hr

namespace State

/-- The entries written after those of `base`, and those being written, are legal, and the state
holds the histories they give. -/
structure Journaled (base : List Entry) (s : State) : Prop where
  given : base = [] ∨ ∃ op seed, .input (.resume op base seed) ∈ s.log
  new : s.phase = .new → base = [] ∧ (book s.log).durable = []
  flight : (s.writing = none ∧ (book s.log).flight = none) ∨
    ∃ w es, s.writing = some w ∧ (book s.log).flight = some es ∧
      LegalFrom (origin base) (later base ++ (book s.log).durable ++ es) ∧
      Means (origin base) (later base ++ (book s.log).durable ++ es) w.after
  legal : LegalFrom (origin base) (later base ++ (book s.log).durable)
  history : Means (origin base) (later base ++ (book s.log).durable) s.history

variable {i : Input} {n m : Nat} {s s' : State} {h h' : Option Held}

theorem book_fresh {d : Written} (h : s.Fresh i) (hi : i = .written d) :
    (book s.log).flight = none := by
  obtain ⟨log, hl⟩ := List.getLast?_eq_some_iff.mp h
  rw [hl, hi, book_snoc]
  cases d <;> rfl

/-- The turns in every journal given to resume from fit the counter. -/
def Given (log : List Event) : Prop :=
  ∀ op journal seed, .input (.resume op journal seed) ∈ log → ∀ e ∈ journal, e.Counted

theorem planResume_replay {s : State} {op : Nat} {journal : List Entry} {seed : List Msg}
    {x : St × Resume} (h : s.planResume op journal seed = .ok x) : replay journal = .ok x.1 := by
  unfold planResume at h
  repeat' split at h
  all_goals grind

theorem Journaled.act {base : List Entry} (k : Journaled base s) (c : Counted s) (g : Given s.log)
    (a : Act i n m s h s' h') (hn : s.phase = .new → s.writing = none) :
    ∃ base', Journaled base' s' ∧ (base' = base ∨ base = []) := by
  by_cases hw : s'.writing = s.writing
  · obtain ⟨⟨es, hl, hq⟩, hh⟩ := a.quiet hw
    have hb : book s'.log = book s.log := by rw [hl, book_quiet hq]
    rcases hh with ⟨hh, hp⟩ | ⟨op, journal, seed, r, hi, hp, hp', hr⟩
    · refine ⟨base, ?_, .inl rfl⟩
      exact {
        given := k.given.imp_right fun ⟨op, seed, h⟩ => ⟨op, seed, by rw [hl]; simp [h]⟩
        new := fun h => hb ▸ k.new (hp h)
        flight := by rw [hw, hb]; exact k.flight
        legal := by rw [hb]; exact k.legal
        history := by rw [hb, hh]; exact k.history }
    · have hd := (k.new hp).2
      have ⟨h1, h2⟩ := replay_agrees (g op journal seed hi) (planResume_replay hr)
      refine ⟨journal, ?_, .inr (k.new hp).1⟩
      exact {
        given := .inr ⟨op, seed, by rw [hl]; simp [hi]⟩
        new := fun h => by simp [hp'] at h
        flight := by
          rw [hw, hb]
          rcases k.flight with h | ⟨w, es, h, -⟩
          · exact .inl h
          · simp [hn hp] at h
        legal := by simpa [hb, hd] using h1
        history := by simpa [hb, hd] using h2 }
  · refine ⟨base, ?_, .inl rfl⟩
    rcases a.moves hw hn with ⟨w, rest, after, h1, h2, h3, h4, h5, h6, h7⟩ | ⟨hf, -, -, -, w, hw,
        hi⟩
    · have hb : book s'.log = ⟨(book s.log).durable, some (w.items.map (·.entry))⟩ := by
        rw [h7, book_snoc]; rfl
      have ha := all_agrees _ _ k.history k.legal (by
        intro e he
        obtain ⟨x, hx, rfl⟩ := List.mem_map.mp he
        exact c w (by simp [h2]) x hx) h3
      exact {
        given := k.given.imp_right fun ⟨op, seed, h⟩ => ⟨op, seed, by rw [h7]; simp [h]⟩
        new := fun h => by rw [hb]; exact k.new (h6 ▸ h)
        flight := .inr ⟨_, _, h4, by rw [hb], by rw [hb]; exact ha.1, by rw [hb]; exact ha.2⟩
        legal := by rw [hb]; exact k.legal
        history := by rw [hb, h5]; exact k.history }
    · have : (book s.log).flight = none := by
        rcases hi with ⟨hi, -⟩ | ⟨hi | hi, -⟩ <;> exact book_fresh hf hi
      rcases k.flight with ⟨h, -⟩ | ⟨_, _, -, h, -⟩ <;> simp_all

/-- The state once the answer to the write in flight is known, and before the kernel acts on it. -/
structure Answered (base : List Entry) (i : Input) (s : State) (w : Writing) : Prop where
  writing : s.writing = some w
  given : base = [] ∨ ∃ op seed, .input (.resume op base seed) ∈ s.log
  legal : LegalFrom (origin base) (later base ++ (book s.log).durable)
  flight : (book s.log).flight = none
  history : Means (origin base) (later base ++ (book s.log).durable)
    (if i = .written .durable then w.after else s.history)

/-- The answer to a write leaves the journal legal. -/
theorem Journaled.answer {base : List Entry} (k : Journaled base s) {w : Writing}
    (hw : s.writing = some w) (d : Written) (ticket : Nat) :
    Answered base (.written d) { s with log := s.log ++ [.input (.written d)], ticket := ticket }
      w := by
  rcases k.flight with ⟨h, -⟩ | ⟨w', es, h, hf, hl, hm⟩
  · simp [hw] at h
  · obtain rfl : w = w' := by simpa [hw] using h
    have given := k.given.imp_right fun ⟨op, seed, h⟩ =>
      (⟨op, seed, by simp [h]⟩ : ∃ op seed, Event.input (.resume op base seed) ∈
        s.log ++ [Event.input (.written d)])
    cases d
    case durable =>
      exact ⟨hw, given, by simpa [book_snoc, Book.after, hf] using hl, by simp [book_snoc,
          Book.after],
        by simpa [book_snoc, Book.after, hf] using hm⟩
    all_goals exact ⟨hw, given, by simpa [book_snoc, Book.after] using k.legal,
      by simp [book_snoc, Book.after], by simpa [book_snoc, Book.after] using k.history⟩

/-- The first action after the answer to a write brings the state up to the journal. -/
theorem Answered.act {base : List Entry} {w : Writing} (k : Answered base i s w)
    (a : Act i n m s h s' h') (hn : s.phase = .new → s.writing = none) (hw : s'.writing = none) :
    Journaled base s' := by
  rcases a.moves (by simp [hw, k.writing]) hn with
    ⟨w, rest, after, h1, -⟩ | ⟨-, -, hp, ⟨es, hl, hq⟩, w', h1, hi⟩
  · simp [k.writing] at h1
  · obtain rfl : w = w' := by simpa [k.writing] using h1
    have hb : book s'.log = book s.log := by rw [hl, book_quiet hq]
    exact {
      given := k.given.imp_right fun ⟨op, seed, h⟩ => ⟨op, seed, by rw [hl]; simp [h]⟩
      new := fun h => absurd h hp
      flight := .inl ⟨hw, by rw [hb]; exact k.flight⟩
      legal := by rw [hb]; exact k.legal
      history := by
        have := k.history
        rw [hb]
        rcases hi with ⟨rfl, hi⟩ | ⟨rfl | rfl, hi⟩ <;> simpa [hi] using this }

/-- Any other input leaves the journal as it was. -/
theorem Journaled.arrive {base : List Entry} (k : Journaled base s) (i : Input) (ticket : Nat)
    (hi : s.writing = none ∨ ∀ d, i ≠ .written d) :
    Journaled base { s with log := s.log ++ [.input i], ticket := ticket } := by
  have hb : book (s.log ++ [.input i]) = book s.log := by
    rw [book_snoc]
    rcases hi with hi | hi
    · have hf : (book s.log).flight = none := by
        rcases k.flight with ⟨-, h⟩ | ⟨_, _, h, -⟩
        · exact h
        · simp [hi] at h
      generalize book s.log = b at hf
      obtain ⟨durable, flight⟩ := b
      cases i with
      | written d => cases d <;> simp_all [Book.after]
      | _ => rfl
    · cases i with
      | written d => exact absurd rfl (hi d)
      | _ => rfl
  exact {
    given := k.given.imp_right fun ⟨op, seed, h⟩ => ⟨op, seed, by simp [h]⟩
    new := fun h => by simpa only [hb] using k.new h
    flight := by simpa only [hb] using k.flight
    legal := by simpa only [hb] using k.legal
    history := by simpa only [hb] using k.history }

end State
end Machine
