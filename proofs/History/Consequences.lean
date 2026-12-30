import History.Exact

/-!
# What the rules imply

Consequences of the rules alone, about any legal journal and any valid list of messages.
-/

namespace History

theorem snoc_induction {α : Type} {P : List α → Prop} (nil : P [])
    (snoc : ∀ l a, P l → P (l ++ [a])) (l : List α) : P l := by
  rw [← List.reverse_reverse l]
  induction l.reverse with
  | nil => exact nil
  | cons a l ih => rw [List.reverse_cons]; exact snoc _ a ih

/-! ### Uses and results -/

/-- The entry has a tool use `call`. -/
def Entry.uses (call : Nat) : Entry → Prop
  | .message m _ => call ∈ m.uses
  | _ => False

/-- The entry can come between a tool use and its result. -/
def Entry.betweenUseAndResult : Entry → Prop
  | .message m _ => m.role = .tool
  | .checkpoint _ | .interrupted _ => False
  | _ => True

theorem LegalFrom.at {start : Ckpt} {past rest : List Entry} {e : Entry}
    (h : LegalFrom start (past ++ e :: rest)) : Allowed start past e := h past e rest rfl

theorem not_open_after_answer {start : Ckpt} {past : List Entry} {e : Entry} {call : Nat}
    (h : Allowed start past e) (ha : e.answers call) : call ∉ openCalls start (past ++ [e]) := by
  cases e with
  | message m reply =>
    have hr : m.role = .tool := h.1.resultsPlaced.mp (List.ne_nil_of_mem ha)
    have hu : m.uses = [] := by
      apply Classical.byContradiction
      intro hu
      have := h.1.usesPlaced hu
      simp [hr] at this
    have ha : call ∈ m.results := ha
    simp [openCalls, messages_snoc, unanswered_snoc, hu, ha]
  | _ => exact absurd ha id

/-- A call that is not open stays so until it is used. -/
theorem not_open_until_used {start : Ckpt} {past : List Entry} {call : Nat} (mid : List Entry)
    (h : LegalFrom start (past ++ mid)) (hn : call ∉ openCalls start past)
    (hu : ∀ e ∈ mid, ¬ e.uses call) : call ∉ openCalls start (past ++ mid) := by
  induction mid using snoc_induction with
  | nil => simpa using hn
  | snoc mid e ih =>
    rw [← List.append_assoc] at h ⊢
    have ih := ih (legal_snoc.mp h).1 fun x hx => hu x (by simp [hx])
    have hu := hu e (by simp)
    have ha := (legal_snoc.mp h).2
    rw [openCalls, messages_snoc]
    cases e with
    | message m reply =>
      have hu : call ∉ m.uses := hu
      rw [unanswered_snoc]
      simp only [List.mem_append, List.mem_filter, not_or, not_and]
      exact ⟨fun hc => absurd hc ih, hu⟩
    | checkpoint c => simp [ha.2.1.answered]
    | _ => exact ih

/-- Two results for one id have a tool use with that id between them, so no use has two results. -/
theorem one_result {start : Ckpt} {past mid rest : List Entry} {r₁ r₂ : Entry} {call : Nat}
    (h : LegalFrom start (past ++ r₁ :: mid ++ r₂ :: rest)) (h₁ : r₁.answers call)
    (h₂ : r₂.answers call) : ∃ e ∈ mid, e.uses call := by
  apply Classical.byContradiction
  intro hn
  have ha := h.at
  have hl := h.prefix
  have := not_open_until_used (past := past ++ [r₁]) mid (by simpa using hl)
    (not_open_after_answer hl.at h₁) fun e he hu => hn ⟨e, he, hu⟩
  cases r₂ with
  | message m reply => exact this (by simpa [openCalls] using ha.1.resultsAnswer call h₂)
  | _ => exact h₂

/-- A result comes after a tool use with its id. -/
theorem result_has_use {past rest : List Entry} {r : Entry} {call : Nat}
    (h : Legal (past ++ r :: rest)) (hr : r.answers call) : ∃ e ∈ past, e.uses call := by
  apply Classical.byContradiction
  intro hn
  have := not_open_until_used (start := .empty) (past := []) (call := call) past (by simpa using h.prefix)
    (by simp [openCalls, messages, Ckpt.empty, unanswered]) fun e he hu => hn ⟨e, he, hu⟩
  cases r with
  | message m reply => exact this (h.at.1.resultsAnswer call hr)
  | _ => exact hr

/-- Between a tool use and its result there are only tool messages and entries that are not part of
the history. -/
theorem only_tools_between {start : Ckpt} {past mid rest : List Entry} {u r : Entry} {call : Nat}
    (h : LegalFrom start (past ++ u :: mid ++ r :: rest)) (hr : r.answers call)
    (hu : ∀ e ∈ mid, ¬ e.uses call) : ∀ e ∈ mid, e.betweenUseAndResult := by
  intro e he
  obtain ⟨a, b, rfl⟩ := List.append_of_mem he
  have hrA := h.at
  have hl := h.prefix
  have heq : past ++ u :: (a ++ e :: b) = (past ++ u :: a) ++ (e :: b) := by simp
  rw [heq] at hl hrA
  have hopen : openCalls start (past ++ u :: a) ≠ [] := by
    intro hnil
    have := not_open_until_used (call := call) (e :: b) hl (by simp [hnil]) fun x hx =>
      hu x (by simp only [List.mem_append]; exact .inr hx)
    cases r with
    | message m reply => exact this (hrA.1.resultsAnswer call hr)
    | _ => exact hr
  have ha := hl.at
  cases e with
  | message m reply => exact ha.1.waits hopen
  | checkpoint c => exact hopen ha.1
  | interrupted note => exact hopen ha
  | _ => trivial

/-- A model reply never follows an open call. -/
theorem reply_after_answers {start : Ckpt} {past rest : List Entry} {m : Msg}
    (h : LegalFrom start (past ++ .message m true :: rest)) : openCalls start past = [] := by
  apply Classical.byContradiction
  intro hn
  have h1 := h.at.1.waits hn
  have h2 := h.at.2.1 rfl
  simp [h1] at h2

/-! ### The messages a provider is given -/

/-- The history's messages are valid at every point. -/
theorem LegalFrom.valid {start : Ckpt} (hs : Valid start.messages) {es : List Entry}
    (h : LegalFrom start es) : Valid (messages start es) := by
  induction es using snoc_induction with
  | nil => exact hs
  | snoc es e ih =>
    obtain ⟨h1, h2⟩ := legal_snoc.mp h
    rw [messages_snoc]
    cases e with
    | message m reply => exact valid_snoc.mpr ⟨ih h1, h2.1⟩
    | checkpoint c => exact h2.2.1.valid
    | _ => exact ih h1

theorem Valid.prefix {a b : List Msg} (h : Valid (a ++ b)) : Valid a :=
  fun x m y e => h x m (y ++ b) (by simp [e])

theorem unanswered_until_used {before : List Msg} {call : Nat} (mid : List Msg)
    (hn : call ∉ unanswered before) (hu : ∀ m ∈ mid, call ∉ m.uses) :
    call ∉ unanswered (before ++ mid) := by
  induction mid using snoc_induction with
  | nil => simpa using hn
  | snoc mid m ih =>
    rw [← List.append_assoc, unanswered_snoc]
    simp only [List.mem_append, List.mem_filter, not_or, not_and]
    exact ⟨fun hc => absurd hc (ih fun x hx => hu x (by simp [hx])), hu m (by simp)⟩

/-- `one_result` for the messages of a history. -/
theorem Valid.one_result {before mid after : List Msg} {r₁ r₂ : Msg} {call : Nat}
    (h : Valid (before ++ r₁ :: mid ++ r₂ :: after)) (h₁ : call ∈ r₁.results)
    (h₂ : call ∈ r₂.results) : ∃ m ∈ mid, call ∈ m.uses := by
  apply Classical.byContradiction
  intro hn
  have hf := h.prefix before r₁ mid rfl
  have hu : r₁.uses = [] := by
    apply Classical.byContradiction
    intro hu
    have h1 := hf.usesPlaced hu
    have h2 := hf.resultsPlaced.mp (List.ne_nil_of_mem h₁)
    simp [h1] at h2
  have := unanswered_until_used (before := before ++ [r₁]) (call := call) mid
    (by simp [unanswered_snoc, hu, h₁]) fun m hm hc => hn ⟨m, hm, hc⟩
  exact this (by simpa using (h _ r₂ after rfl).resultsAnswer call h₂)

/-- `only_tools_between` for the messages of a history. -/
theorem Valid.only_tools_between {before mid after : List Msg} {u r : Msg} {call : Nat}
    (h : Valid (before ++ u :: mid ++ r :: after)) (hr : call ∈ r.results)
    (hu : ∀ m ∈ mid, call ∉ m.uses) : ∀ m ∈ mid, m.role = .tool := by
  intro m hm
  obtain ⟨a, b, rfl⟩ := List.append_of_mem hm
  refine (h (before ++ u :: a) m (b ++ r :: after) (by simp)).waits fun hnil => ?_
  have := unanswered_until_used (before := before ++ u :: a) (call := call) (m :: b)
    (by simp [hnil]) fun x hx => hu x (by simp only [List.mem_append]; exact .inr hx)
  exact this (by simpa using (h _ r after rfl).resultsAnswer call hr)

/-- If the history ends in a reply, its last message is an assistant message. -/
theorem EndsInReply.last {start : Ckpt}
    (hs : start.reply = true → ∃ m, start.messages.getLast? = some m ∧ m.role = .assistant)
    {es : List Entry} (h : LegalFrom start es) (hr : EndsInReply start es) :
    ∃ m, (messages start es).getLast? = some m ∧ m.role = .assistant := by
  induction es using snoc_induction with
  | nil => exact hs (by simpa [EndsInReply, not_since_nil] using hr)
  | snoc es e ih =>
    obtain ⟨h1, h2⟩ := legal_snoc.mp h
    rw [messages_snoc]
    rw [endsInReply_snoc] at hr
    cases e with
    | message m reply =>
      have : reply = true := by simpa [Entry.isMessage] using hr
      exact ⟨m, by simp, h2.2.1 this⟩
    | checkpoint c =>
      have : EndsInReply start es := by simpa [Entry.isMessage] using hr
      exact h2.2.1.replyKept (h2.2.2.2.2.1.mpr this)
    | _ => exact ih h1 (by simpa [Entry.isMessage] using hr)

/-! ### Checkpoints -/

theorem LegalFrom.counted {start : Ckpt} {es : List Entry} (h : LegalFrom start es) :
    ∀ e ∈ es, e.Counted := by
  intro e he
  obtain ⟨a, b, rfl⟩ := List.append_of_mem he
  have := h.at
  cases e with
  | checkpoint c => exact this.2.1.turnsBound
  | _ => trivial

/-- A new agent's legal journal, run. -/
theorem Legal.run {es : List Entry} (h : Legal es) (pos : Nat) :
    ∃ s, St.run pos es .new = .ok s ∧ Means .empty es s := by
  have := run_agrees es [] pos means_new legal_nil h.counted
  cases hr : St.run pos es .new with
  | ok s => rw [hr] at this; exact ⟨s, rfl, this.2⟩
  | error p =>
    rw [hr] at this
    obtain ⟨b, e, a, rfl, _, _, hn⟩ := this
    exact absurd h.at hn

/-- After a legal checkpoint, what is legal does not depend on what came before it. -/
theorem legal_after_checkpoint {past after : List Entry} {c : Ckpt}
    (h : Legal (past ++ [.checkpoint c])) :
    Legal (past ++ .checkpoint c :: after) ↔ LegalFrom c after := by
  obtain ⟨h1, ha⟩ := legal_snoc.mp h
  obtain ⟨s, -, hs⟩ := Legal.run h1 0
  have hrep := replace_agrees hs c ha.2.1.turnsBound
  have hres := restore_agrees c ha.2.1.turnsBound
  cases hr : s.replace c with
  | error r => rw [hr] at hrep; exact absurd ha hrep
  | ok s' =>
    rw [hr] at hrep
    rw [St.restore_of_replace hr] at hres
    have hassoc : past ++ .checkpoint c :: after = past ++ [.checkpoint c] ++ after := by simp
    have counted : ∀ {start}, LegalFrom start after → ∀ e ∈ after, e.Counted := fun h => h.counted
    constructor
    · intro hl
      have hc : ∀ e ∈ after, e.Counted := fun e he => LegalFrom.counted hl e (by simp [he])
      have g1 := run_agrees after _ 0 hrep.2 h hc
      have g2 := run_agrees after [] 0 hres.2 legal_nil hc
      cases hrun : St.run 0 after s' with
      | ok x => rw [hrun] at g2; exact g2.1
      | error p =>
        rw [hrun] at g1
        obtain ⟨b, e, a, rfl, _, _, hn⟩ := g1
        exact absurd (hl _ e a (by simp)) hn
    · intro hl
      have hc := counted hl
      have g1 := run_agrees after _ 0 hrep.2 h hc
      have g2 := run_agrees after [] 0 hres.2 legal_nil hc
      cases hrun : St.run 0 after s' with
      | ok x => rw [hrun] at g1; rw [hassoc]; exact g1.1
      | error p =>
        rw [hrun] at g2
        obtain ⟨b, e, a, rfl, _, _, hn⟩ := g2
        exact absurd (hl _ e a rfl) hn

/-- A new agent whose history is empty has had no turns. -/
theorem no_turns_of_empty {es : List Entry} (h : Legal es) (he : messages .empty es = []) :
    turns .empty es = 0 := by
  induction es using snoc_induction with
  | nil => rfl
  | snoc es e ih =>
    obtain ⟨h1, h2⟩ := legal_snoc.mp h
    rw [messages_snoc] at he
    rw [turns_snoc]
    cases e with
    | message m reply => simp at he
    | checkpoint c => simp [Entry.isTurn, ih h1 (h2.2.2.1 he)]
    | _ => simp [Entry.isTurn, ih h1 he]

/-- A message that is neither a call nor a result. -/
def plain (role : Role) : Msg := ⟨role, [], []⟩

theorem fits_plain {before : List Msg} {role : Role} (hr : role ≠ .tool)
    (h : unanswered before = []) : Fits before (plain role) :=
  ⟨fun hn => absurd h hn, by simp [plain], by simp [plain], by simpa [plain] using hr,
    by simp [plain], by simp [plain]⟩

theorem legal_plain {past : List Entry} {role : Role} {reply : Bool} (h : Legal past)
    (hr : role ≠ .tool) (ho : openCalls .empty past = []) (hrep : reply = true → role = .assistant)
    (ht : role = .assistant → turns .empty past < maxTurns) :
    Legal (past ++ [.message (plain role) reply]) ∧
      openCalls .empty (past ++ [.message (plain role) reply]) = [] := by
  refine ⟨legal_snoc.mpr ⟨h, fits_plain hr ho, hrep, ht⟩, ?_⟩
  rw [openCalls, messages_snoc]
  simp only [unanswered_snoc]
  rw [openCalls] at ho
  simp [ho, plain]

/-- There is a legal journal with any number of turns that can be counted. -/
theorem some_turns (n : Nat) (hn : n ≤ maxTurns) :
    ∃ past, Legal past ∧ openCalls .empty past = [] ∧ turns .empty past = n := by
  induction n with
  | zero => exact ⟨[], legal_nil, rfl, rfl⟩
  | succ n ih =>
    obtain ⟨past, h1, h2, h3⟩ := ih (by omega)
    obtain ⟨g1, g2⟩ := legal_plain (reply := false) (role := .assistant) h1 (by simp) h2 (by simp)
      fun _ => by omega
    exact ⟨_, g1, g2, by simp [turns_snoc, h3, Entry.isTurn, plain]⟩

/-- Some legal journal ends with any checkpoint that can stand alone, but for an empty one that
claims turns. -/
theorem Standalone.has_past {c : Ckpt} (h : Standalone c)
    (he : c.messages = [] → c.turns = 0) : ∃ past, Legal (past ++ [.checkpoint c]) := by
  suffices H : ∃ past, Legal past ∧ openCalls .empty past = [] ∧ turns .empty past = c.turns ∧
      (c.messages = [] → messages .empty past = []) ∧ (EndsInReply .empty past ↔ c.reply = true) ∧
      ¬ IsInterrupted .empty past by
    obtain ⟨past, h1, h2, h3, h4, h5, h6⟩ := H
    cases hi : c.interrupted with
    | false => exact ⟨past, legal_snoc.mpr ⟨h1, h2, h, h4, h3.symm, h5.symm, by simp [hi, h6]⟩⟩
    | true =>
      refine ⟨past ++ [.interrupted false], legal_snoc.mpr
        ⟨(legal_snoc (e := .interrupted false)).mpr ⟨h1, h2⟩, ?_⟩⟩
      refine ⟨?_, h, ?_, ?_, ?_, ?_⟩
      · rw [openCalls, messages_snoc]; exact h2
      · rw [messages_snoc]; exact h4
      · simp [turns_snoc, h3, Entry.isTurn]
      · simp [endsInReply_snoc, h5, Entry.isMessage]
      · simp [isInterrupted_snoc, hi]
  have hlast : c.reply = true → 0 < c.turns := by
    intro hr
    obtain ⟨m, hm, ha⟩ := h.replyKept hr
    have : 0 < assistants c.messages :=
      List.countP_pos_iff.mpr ⟨m, List.mem_of_getLast? hm, by simpa using ha⟩
    have := h.turnsKept
    omega
  by_cases hm : c.messages = []
  · have ht := he hm
    refine ⟨[], legal_nil, rfl, ht.symm, fun _ => rfl, ?_, ?_⟩
    · have : ¬ c.reply = true := fun hr => by have := hlast hr; omega
      simp [EndsInReply, not_since_nil, Ckpt.empty, this]
    · simp [IsInterrupted, not_since_nil, Ckpt.empty]
  · obtain ⟨past, h1, h2, h3⟩ := some_turns (c.turns - 1) (by have := h.turnsBound; omega)
    by_cases ht : c.turns = 0
    · obtain ⟨g1, g2⟩ := legal_plain (reply := false) (role := .user) h1 (by simp) h2 (by simp)
        (by simp)
      refine ⟨_, g1, g2, by simp [turns_snoc, h3, ht, Entry.isTurn, plain], fun hn => absurd hn hm,
        ?_, by simp [isInterrupted_snoc, Entry.isMessage]⟩
      have : ¬ c.reply = true := fun hr => by have := hlast hr; omega
      simp [endsInReply_snoc, Entry.isMessage, this]
    · obtain ⟨g1, g2⟩ := legal_plain (reply := c.reply) (role := .assistant) h1 (by simp) h2
        (by simp) fun _ => by have := h.turnsBound; omega
      refine ⟨_, g1, g2, ?_, fun hn => absurd hn hm,
        by simp [endsInReply_snoc, Entry.isMessage], by simp [isInterrupted_snoc, Entry.isMessage]⟩
      simp only [turns_snoc, h3, Entry.isTurn, plain]
      simp
      omega

end History
