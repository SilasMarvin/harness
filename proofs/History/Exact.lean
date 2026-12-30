import History.Model

/-!
# The model keeps the rules

`Means start es s` says that `s` is what the entries `es` imply. Every step keeps it, and takes an
entry exactly when the rules allow it.
-/

namespace History

/-! ### Lists -/

theorem snoc_eq_split {α : Type} {l before after : List α} {x e : α} :
    l ++ [x] = before ++ e :: after ↔
      (after = [] ∧ l = before ∧ x = e) ∨ ∃ mid, after = mid ++ [x] ∧ l = before ++ e :: mid := by
  rcases List.eq_nil_or_concat after with rfl | ⟨mid, y, rfl⟩
  · constructor
    · intro h
      obtain ⟨h1, h2⟩ := List.append_inj' h rfl
      exact .inl ⟨rfl, h1, by simpa using h2⟩
    · rintro (⟨_, rfl, rfl⟩ | ⟨mid, h, _⟩)
      · rfl
      · simp at h
  · rw [List.concat_eq_append]
    constructor
    · intro h
      rw [← List.cons_append, ← List.append_assoc] at h
      obtain ⟨h1, h2⟩ := List.append_inj' h rfl
      exact .inr ⟨mid, by simpa using h2.symm, h1⟩
    · rintro (⟨h, _⟩ | ⟨mid', h, rfl⟩)
      · simp at h
      · obtain ⟨h1, h2⟩ := List.append_inj' h rfl
        simp only [List.cons.injEq, and_true] at h2
        subst h1 h2
        simp

/-! ### The notions of the rules, one entry at a time -/

theorem since_snoc {mark undo : Entry → Prop} {es : List Entry} {e : Entry} :
    Since mark undo (es ++ [e]) ↔ mark e ∨ Since mark undo es ∧ ¬ undo e := by
  constructor
  · rintro ⟨before, x, after, h, hm, hu⟩
    rcases snoc_eq_split.mp h with ⟨rfl, rfl, rfl⟩ | ⟨mid, rfl, rfl⟩
    · exact .inl hm
    · exact .inr ⟨⟨before, x, mid, rfl, hm, fun a ha => hu a (by simp [ha])⟩, hu e (by simp)⟩
  · rintro (hm | ⟨⟨before, x, after, rfl, hm, hu⟩, hn⟩)
    · exact ⟨es, e, [], rfl, hm, by simp⟩
    · refine ⟨before, x, after ++ [e], by simp, hm, fun a ha => ?_⟩
      rcases List.mem_append.mp ha with ha | ha
      · exact hu a ha
      · rw [List.mem_singleton.mp ha]; exact hn

theorem not_since_nil {mark undo : Entry → Prop} : ¬ Since mark undo [] := by
  rintro ⟨before, x, after, h, -⟩
  simp at h

theorem unanswered_snoc (ms : List Msg) (m : Msg) :
    unanswered (ms ++ [m]) = (unanswered ms).filter (· ∉ m.results) ++ m.uses := by
  induction ms with
  | nil => simp [unanswered]
  | cons x xs ih =>
    simp only [List.cons_append, unanswered, ih, List.filter_append, List.append_assoc,
      List.filter_filter]
    congr 1
    apply List.filter_congr
    intro c _
    simp only [List.mem_append, List.mem_singleton, ← Bool.decide_and, decide_eq_decide]
    constructor
    · exact fun h => ⟨h m (.inr rfl), fun l hl => h l (.inl hl)⟩
    · rintro ⟨h1, h2⟩ l (hl | rfl)
      · exact h2 l hl
      · exact h1

theorem messages_snoc (start : Ckpt) (es : List Entry) (e : Entry) :
    messages start (es ++ [e]) = match e with
      | .message m _ => messages start es ++ [m]
      | .checkpoint c => c.messages
      | _ => messages start es := by
  unfold messages
  rw [List.foldl_append]
  cases e <;> rfl

theorem turns_snoc (start : Ckpt) (es : List Entry) (e : Entry) :
    turns start (es ++ [e]) = turns start es + if e.isTurn then 1 else 0 := by
  simp [turns, List.countP_append, List.countP_cons, Nat.add_assoc]

theorem endsInReply_snoc (start : Ckpt) (es : List Entry) (e : Entry) :
    EndsInReply start (es ++ [e]) ↔
      (∃ m, e = .message m true) ∨ EndsInReply start es ∧ ¬ e.isMessage := by
  simp only [EndsInReply, since_snoc, List.mem_append, List.mem_singleton]
  constructor
  · rintro ((h | h) | ⟨h1, h2⟩)
    · exact .inl h
    · exact .inr ⟨.inl h.1, h.2⟩
    · exact .inr ⟨.inr ⟨h1, fun x hx => h2 x (.inl hx)⟩, h2 e (.inr rfl)⟩
  · rintro (h | ⟨h | ⟨h1, h2⟩, h3⟩)
    · exact .inl (.inl h)
    · exact .inl (.inr ⟨h, h3⟩)
    · exact .inr ⟨h1, fun x hx => hx.elim (h2 x) fun h => h ▸ h3⟩

theorem isInterrupted_snoc (start : Ckpt) (es : List Entry) (e : Entry) :
    IsInterrupted start (es ++ [e]) ↔
      (∃ note, e = .interrupted note) ∨ IsInterrupted start es ∧ ¬ e.isMessage := by
  simp only [IsInterrupted, since_snoc, List.mem_append, List.mem_singleton]
  constructor
  · rintro ((h | h) | ⟨h1, h2⟩)
    · exact .inl h
    · exact .inr ⟨.inl h.1, h.2⟩
    · exact .inr ⟨.inr ⟨h1, fun x hx => h2 x (.inl hx)⟩, h2 e (.inr rfl)⟩
  · rintro (h | ⟨h | ⟨h1, h2⟩, h3⟩)
    · exact .inl (.inl h)
    · exact .inl (.inr ⟨h, h3⟩)
    · exact .inr ⟨h1, fun x hx => hx.elim (h2 x) fun h => h ▸ h3⟩

theorem isParked_snoc (es : List Entry) (e : Entry) (call : Nat) :
    IsParked (es ++ [e]) call ↔
      e = .parked call ∨ IsParked es call ∧ e ≠ .unparked call ∧ ¬ e.answers call := by
  simp only [IsParked, since_snoc, not_or, ne_eq]

theorem valid_nil : Valid [] := by
  intro before m after h
  simp at h

theorem valid_snoc {ms : List Msg} {m : Msg} : Valid (ms ++ [m]) ↔ Valid ms ∧ Fits ms m := by
  constructor
  · intro h
    exact ⟨fun b x a e => h b x (a ++ [m]) (by simp [e]), h ms m [] rfl⟩
  · rintro ⟨h1, h2⟩ b x a e
    rcases snoc_eq_split.mp e with ⟨_, rfl, rfl⟩ | ⟨mid, _, e⟩
    · exact h2
    · exact h1 b x mid e

theorem legal_nil {start : Ckpt} : LegalFrom start [] := by
  intro past e rest h
  simp at h

theorem legal_snoc {start : Ckpt} {es : List Entry} {e : Entry} :
    LegalFrom start (es ++ [e]) ↔ LegalFrom start es ∧ Allowed start es e := by
  constructor
  · intro h
    exact ⟨fun b x a eq => h b x (a ++ [e]) (by simp [eq]), h es e [] rfl⟩
  · rintro ⟨h1, h2⟩ b x a eq
    rcases snoc_eq_split.mp eq with ⟨_, rfl, rfl⟩ | ⟨mid, _, eq⟩
    · exact h2
    · exact h1 b x mid eq

/-- What was legal stays so without what came last. -/
theorem LegalFrom.prefix {start : Ckpt} {a b : List Entry} (h : LegalFrom start (a ++ b)) :
    LegalFrom start a :=
  fun p e r eq => h p e (r ++ b) (by simp [eq])

/-! ### Closing calls -/

theorem mem_without {ids : List Nat} {id x : Nat} : x ∈ St.without ids id ↔ x ∈ ids ∧ x ≠ id := by
  simp [St.without]

/-- `close` succeeds when the results are distinct and open, and drops them. -/
theorem close_eq (results opened parked : List Nat) :
    St.close results opened parked =
      if results.Nodup ∧ ∀ c ∈ results, c ∈ opened then
        some (opened.filter (· ∉ results), parked.filter (· ∉ results))
      else none := by
  induction results generalizing opened parked with
  | nil =>
    have hf : ∀ l : List Nat, l.filter (· ∉ ([] : List Nat)) = l :=
      fun l => List.filter_eq_self.mpr (by simp)
    rw [ite_eq_left ⟨.nil, by simp⟩, hf, hf]
    rfl
  | cons r rs ih =>
    simp only [St.close, ih, mem_without]
    by_cases hr : r ∈ opened
    · have hiff : (rs.Nodup ∧ ∀ c ∈ rs, c ∈ opened ∧ c ≠ r) ↔
          ((r :: rs).Nodup ∧ ∀ c ∈ r :: rs, c ∈ opened) := by
        simp only [List.nodup_cons, List.mem_cons, forall_eq_or_imp]
        constructor
        · exact fun ⟨h1, h2⟩ => ⟨⟨fun h => (h2 r h).2 rfl, h1⟩, hr, fun c hc => (h2 c hc).1⟩
        · exact fun ⟨⟨h1, h2⟩, _, h3⟩ => ⟨h2, fun c hc => ⟨h3 c hc, fun e => h1 (e ▸ hc)⟩⟩
      have hf : ∀ l : List Nat,
          (St.without l r).filter (· ∉ rs) = l.filter (· ∉ r :: rs) := by
        intro l
        simp only [St.without, List.filter_filter]
        apply List.filter_congr
        intro c _
        simp [Bool.and_comm]
      simp only [hr, ite_true, hiff, hf]
    · simp [hr]

/-! ### The invariant -/

/-- `s` is what the entries `es`, after the checkpoint `start`, imply. -/
structure Means (start : Ckpt) (es : List Entry) (s : St) : Prop where
  opened : s.opened = openCalls start es
  openedDistinct : s.opened.Nodup
  parked : ∀ call, call ∈ s.parked ↔ IsParked es call
  parkedDistinct : s.parked.Nodup
  parkedOpen : ∀ call ∈ s.parked, call ∈ s.opened
  turns : s.turns = turns start es
  turnsBound : s.turns ≤ maxTurns
  empty : s.empty = true ↔ messages start es = []
  reply : s.reply = true ↔ EndsInReply start es
  interrupted : s.interrupted = true ↔ IsInterrupted start es

theorem means_new : Means .empty [] .new where
  opened := rfl
  openedDistinct := .nil
  parked := by simp [St.new, IsParked, not_since_nil]
  parkedDistinct := .nil
  parkedOpen := by simp [St.new]
  turns := rfl
  turnsBound := Nat.zero_le _
  empty := by simp [St.new, messages, Ckpt.empty]
  reply := by simp [St.new, EndsInReply, not_since_nil, Ckpt.empty]
  interrupted := by simp [St.new, IsInterrupted, not_since_nil, Ckpt.empty]

/-- Whether the model takes `e`: exactly when the rules allow it, and then it stays meaningful. -/
def Agrees (start : Ckpt) (es : List Entry) (e : Entry) : Except Rule St → Prop
  | .ok s' => Allowed start es e ∧ Means start (es ++ [e]) s'
  | .error _ => ¬ Allowed start es e

/-- An entry that adds no message and parks or unparks nothing leaves what `es` implies. -/
theorem Means.skip {start : Ckpt} {es : List Entry} {s : St} (h : Means start es s) {e : Entry}
    (he : (∃ b, e = .spawned b) ∨ e = .record ∨ ∃ c, e = .finished c) :
    Means start (es ++ [e]) s := by
  rcases he with ⟨b, rfl⟩ | rfl | ⟨c, rfl⟩ <;> exact {
    opened := by simp only [openCalls, messages_snoc]; exact h.opened
    openedDistinct := h.openedDistinct
    parked := by simp [isParked_snoc, h.parked, Entry.answers]
    parkedDistinct := h.parkedDistinct
    parkedOpen := h.parkedOpen
    turns := by simp [turns_snoc, h.turns, Entry.isTurn]
    turnsBound := h.turnsBound
    empty := by simp only [messages_snoc]; exact h.empty
    reply := by simp [endsInReply_snoc, h.reply, Entry.isMessage]
    interrupted := by simp [isInterrupted_snoc, h.interrupted, Entry.isMessage] }

theorem append_agrees {start : Ckpt} {es : List Entry} {s : St} (h : Means start es s) (m : Msg)
    (reply : Bool) : Agrees start es (.message m reply) (s.append m reply) := by
  have ho : s.opened = unanswered (messages start es) := h.opened
  unfold St.append
  split
  · rename_i c; exact fun a => c.1 (a.2.1 c.2)
  rename_i c1
  split
  · rename_i c; exact fun a => c.1 (a.1.usesPlaced c.2)
  rename_i c2
  split
  · rename_i hr
    have hreply : reply = false := by
      cases reply
      · rfl
      · exact absurd ⟨by simp [hr], rfl⟩ c1
    have huses : m.uses = [] := by
      apply Classical.byContradiction
      exact fun hu => c2 ⟨by simp [hr], hu⟩
    unfold St.answer
    split
    · rename_i he; exact fun a => a.1.resultsPlaced.mpr hr he
    rename_i he
    rw [close_eq]
    split
    · rename_i hc
      split at hc
      · simp at hc
      · rename_i hn
        exact fun a => hn ⟨a.1.resultsDistinct, by rw [ho]; exact a.1.resultsAnswer⟩
    · rename_i o p hc
      split at hc
      · rename_i hn
        simp only [Option.some.injEq, Prod.mk.injEq] at hc
        obtain ⟨rfl, rfl⟩ := hc
        refine ⟨⟨⟨fun _ => hr, by simp [huses], by simp [huses], by simp [he, hr],
          by rw [← ho]; exact hn.2, hn.1⟩, by simp [hreply], by simp [hr]⟩, ?_⟩
        exact {
          opened := by simp [openCalls, messages_snoc, unanswered_snoc, huses, ho]
          openedDistinct := h.openedDistinct.filter _
          parked := by
            intro call
            simp [isParked_snoc, ← h.parked, Entry.answers]
          parkedDistinct := h.parkedDistinct.filter _
          parkedOpen := by
            intro call hc
            simp only [List.mem_filter] at hc ⊢
            exact ⟨h.parkedOpen call hc.1, hc.2⟩
          turns := by simp [turns_snoc, h.turns, Entry.isTurn, hr]
          turnsBound := h.turnsBound
          empty := by simp [messages_snoc]
          reply := by simp [endsInReply_snoc, hreply, Entry.isMessage]
          interrupted := by simp [isInterrupted_snoc, Entry.isMessage] }
      · simp at hc
  rename_i hr
  split
  · rename_i c; exact fun a => hr (a.1.waits (by rw [← ho]; exact c))
  rename_i c3
  have c3 : s.opened = [] := Classical.byContradiction c3
  split
  · rename_i c; exact fun a => hr (a.1.resultsPlaced.mp c)
  rename_i c4
  have c4 : m.results = [] := Classical.byContradiction c4
  split
  · rename_i c; exact fun a => c a.1.usesDistinct
  rename_i c5
  have c5 : m.uses.Nodup := Classical.byContradiction c5
  have hfits : Fits (messages start es) m :=
    ⟨fun w => absurd (ho ▸ c3) w, fun hu => Classical.byContradiction fun hn => c2 ⟨hn, hu⟩, c5,
      by simp [c4, hr], by simp [c4], by simp [c4]⟩
  have hrep : reply = true → m.role = .assistant :=
    fun hu => Classical.byContradiction fun hn => c1 ⟨hn, hu⟩
  have hopen : openCalls start (es ++ [.message m reply]) = m.uses := by
    simp [openCalls, messages_snoc, unanswered_snoc, ← ho, c3]
  have hnone : ∀ call, ¬ IsParked es call := by
    intro call hp
    have := h.parkedOpen call ((h.parked call).mpr hp)
    simp [c3] at this
  have key : ∀ t, t = turns start es + (if m.role = .assistant then 1 else 0) → t ≤ maxTurns →
      Means start (es ++ [.message m reply]) ⟨m.uses, [], t, false, reply, false⟩ := by
    intro t ht hb
    exact {
      opened := hopen.symm
      openedDistinct := c5
      parked := by simp [isParked_snoc, hnone]
      parkedDistinct := .nil
      parkedOpen := by simp
      turns := by simp [turns_snoc, ht, Entry.isTurn]
      turnsBound := hb
      empty := by simp [messages_snoc]
      reply := by simp [endsInReply_snoc, Entry.isMessage]
      interrupted := by simp [isInterrupted_snoc, Entry.isMessage] }
  have hb := h.turnsBound
  have ht := h.turns
  split
  · rename_i ha
    split
    · rename_i c; exact fun a => absurd (a.2.2 ha) (by omega)
    · rename_i c
      exact ⟨⟨hfits, hrep, fun _ => by omega⟩, key _ (by simp [ha, ht]) (by show s.turns + 1 ≤ _; omega)⟩
  · rename_i ha
    exact ⟨⟨hfits, hrep, fun c => absurd c ha⟩, key _ (by simp [ha, ht]) hb⟩

/-! ### Checkpoints -/

/-- The messages of a checkpoint, as the entries that would append them. -/
def entries (ms : List Msg) : List Entry := ms.map (.message · false)

theorem messages_entries (ms : List Msg) : messages .empty (entries ms) = ms := by
  suffices H : ∀ start, messages start (entries ms) = start.messages ++ ms by
    simpa [Ckpt.empty] using H .empty
  intro start
  induction ms generalizing start with
  | nil => simp [entries, messages]
  | cons m ms ih =>
    have := ih { start with messages := start.messages ++ [m] }
    simpa [entries, messages] using this

theorem turns_entries (ms : List Msg) : turns .empty (entries ms) = assistants ms := by
  simp [turns, assistants, entries, Ckpt.empty, List.countP_map, Function.comp_def, Entry.isTurn]

theorem entries_snoc (ms : List Msg) (m : Msg) :
    entries (ms ++ [m]) = entries ms ++ [.message m false] := by simp [entries]

theorem assistants_append (a b : List Msg) : assistants (a ++ b) = assistants a + assistants b := by
  simp [assistants, List.countP_append]

/-- `appendAll` takes the messages that are valid and few enough to count. -/
theorem appendAll_agrees (ms done : List Msg) {s : St} (h : Means .empty (entries done) s)
    (hv : Valid done) :
    match St.appendAll ms s with
    | .ok s' => Valid (done ++ ms) ∧ Means .empty (entries (done ++ ms)) s'
    | .error _ => ¬ (Valid (done ++ ms) ∧ assistants (done ++ ms) ≤ maxTurns) := by
  induction ms generalizing done s with
  | nil => simpa [St.appendAll] using ⟨hv, h⟩
  | cons m ms ih =>
    have step := append_agrees h m false
    unfold St.appendAll
    cases hs : s.append m false with
    | ok s' =>
      rw [hs, Agrees, ← entries_snoc] at step
      have hv' : Valid (done ++ [m]) := valid_snoc.mpr ⟨hv, by
        have := step.1.1; rwa [messages_entries] at this⟩
      simpa using ih (done ++ [m]) step.2 hv'
    | error r =>
      rw [hs, Agrees] at step
      rintro ⟨h1, h2⟩
      apply step
      refine ⟨?_, by simp, fun ha => ?_⟩
      · rw [messages_entries]
        exact h1 done m ms rfl
      · rw [turns_entries]
        have : assistants [m] = 1 := by simp [assistants, ha]
        rw [show done ++ m :: ms = done ++ ([m] ++ ms) by simp, assistants_append,
          assistants_append] at h2
        omega

theorem restore_agrees (c : Ckpt) (hc : c.turns ≤ maxTurns) :
    match St.restore c with
    | .ok s => Standalone c ∧ Means c [] s
    | .error _ => ¬ Standalone c := by
  have h := appendAll_agrees c.messages [] (s := .new) means_new valid_nil
  simp only [List.nil_append] at h
  unfold St.restore
  split
  · rename_i s hs
    split at hs
    · rename_i s0 h0
      simp only [h0] at h
      obtain ⟨hv, hm⟩ := h
      have hopen := hm.opened
      have hturns := hm.turns
      have hempty := hm.empty
      rw [openCalls, messages_entries] at hopen
      rw [turns_entries] at hturns
      rw [messages_entries] at hempty
      unfold St.finish at hs
      split at hs
      · simp at hs
      rename_i c1
      have c1 : s0.opened = [] := Classical.byContradiction c1
      split at hs
      · simp at hs
      rename_i c2
      split at hs
      · simp at hs
      rename_i c4
      split at hs
      · simp at hs
      rename_i c3
      simp only [Except.ok.injEq] at hs
      subst hs
      refine ⟨⟨hv, by rw [← hopen, c1], by omega, hc,
        fun he => Classical.byContradiction fun hn => c4 ⟨he, hn⟩,
        fun hr => Classical.byContradiction fun hn => c3 ⟨hr, hn⟩⟩, ?_⟩
      have hp : s0.parked = [] := by
        apply List.eq_nil_iff_forall_not_mem.mpr
        intro x hx
        have := hm.parkedOpen x hx
        simp [c1] at this
      exact {
        opened := hopen
        openedDistinct := hm.openedDistinct
        parked := by simp [hp, IsParked, not_since_nil]
        parkedDistinct := hm.parkedDistinct
        parkedOpen := hm.parkedOpen
        turns := by simp [turns]
        turnsBound := hc
        empty := by simpa [messages] using hempty
        reply := by simp [EndsInReply, not_since_nil]
        interrupted := by simp [IsInterrupted, not_since_nil] }
    · simp at hs
  · rename_i r hs
    split at hs
    · rename_i s0 h0
      simp only [h0] at h
      obtain ⟨hv, hm⟩ := h
      have hopen := hm.opened
      have hturns := hm.turns
      rw [openCalls, messages_entries] at hopen
      rw [turns_entries] at hturns
      intro hst
      unfold St.finish at hs
      split at hs
      · rename_i c1; exact c1 (by rw [hopen, hst.answered])
      split at hs
      · rename_i c2; have := hst.turnsKept; omega
      split at hs
      · rename_i c4; exact c4.2 (hst.emptyTurns c4.1)
      split at hs
      · rename_i c3; exact c3.2 (hst.replyKept c3.1)
      · simp at hs
    · rename_i r0 h0
      simp only [h0] at h
      exact fun hst => h ⟨hst.valid, Nat.le_trans hst.turnsKept hc⟩

/-- A checkpoint that carries a history on implies what the history before it did. -/
theorem Means.replaced {start : Ckpt} {es : List Entry} {s : St} {c : Ckpt} (h : Means c [] s)
    (a : Allowed start es (.checkpoint c)) (hn : ∀ call, ¬ IsParked es call) :
    Means start (es ++ [.checkpoint c]) s := by
  obtain ⟨-, hst, -, ht, hr, hi⟩ := a
  have hp : s.parked = [] := List.eq_nil_iff_forall_not_mem.mpr fun x hx =>
    not_since_nil ((h.parked x).mp hx)
  exact {
    opened := by simp only [openCalls, messages_snoc]; exact h.opened
    openedDistinct := h.openedDistinct
    parked := by simp [hp, isParked_snoc, hn]
    parkedDistinct := h.parkedDistinct
    parkedOpen := h.parkedOpen
    turns := by rw [h.turns, turns_snoc, ← ht]; simp [History.turns, Entry.isTurn]
    turnsBound := h.turnsBound
    empty := by simp only [messages_snoc]; exact h.empty
    reply := by
      rw [h.reply, endsInReply_snoc, ← hr]; simp [EndsInReply, not_since_nil, Entry.isMessage]
    interrupted := by
      rw [h.interrupted, isInterrupted_snoc, ← hi]
      simp [IsInterrupted, not_since_nil, Entry.isMessage] }

theorem replace_agrees {start : Ckpt} {es : List Entry} {s : St} (h : Means start es s) (c : Ckpt)
    (hc : c.turns ≤ maxTurns) : Agrees start es (.checkpoint c) (s.replace c) := by
  have ho := h.opened
  unfold St.replace
  split
  · rename_i c1; exact fun a => c1 (by rw [ho]; exact a.1)
  rename_i c1
  have c1 : s.opened = [] := Classical.byContradiction c1
  split
  · rename_i c2; exact fun a => absurd (h.empty.mpr (a.2.2.1 c2.1)) (by simp [c2.2])
  rename_i c2
  split
  · rename_i c3; exact fun a => c3 (by rw [h.turns]; exact a.2.2.2.1)
  rename_i c3
  have c3 : c.turns = s.turns := Classical.byContradiction c3
  split
  · rename_i c4
    exact fun a => c4 (Bool.eq_iff_iff.mpr (a.2.2.2.2.1.trans h.reply.symm))
  rename_i c4
  have c4 : c.reply = s.reply := Classical.byContradiction c4
  split
  · rename_i c5
    exact fun a => c5 (Bool.eq_iff_iff.mpr (a.2.2.2.2.2.trans h.interrupted.symm))
  rename_i c5
  have c5 : c.interrupted = s.interrupted := Classical.byContradiction c5
  have hrest := restore_agrees c hc
  split at hrest
  · rename_i s' hs
    rw [hs]
    have ha : Allowed start es (.checkpoint c) :=
      ⟨ho ▸ c1, hrest.1, fun he => h.empty.mp (by simpa using fun hf => c2 ⟨he, hf⟩),
        by rw [c3, h.turns], by rw [c4, h.reply], by rw [c5, h.interrupted]⟩
    refine ⟨ha, hrest.2.replaced ha fun call hp => ?_⟩
    have := h.parkedOpen call ((h.parked call).mpr hp)
    simp [c1] at this
  · rename_i r hs
    rw [hs]
    exact fun a => hrest a.2.1

/-! ### Every entry -/

/-- The checkpoints of the entry count their turns in a `u32`, as every one of the kernel does. -/
def Entry.Counted : Entry → Prop
  | .checkpoint c => c.turns ≤ maxTurns
  | _ => True

theorem next_agrees {start : Ckpt} {es : List Entry} {s : St} (h : Means start es s) (e : Entry)
    (hc : e.Counted) : Agrees start es e (s.next e) := by
  have ho := h.opened
  cases e with
  | spawned b => exact ⟨trivial, h.skip (.inl ⟨b, rfl⟩)⟩
  | record => exact ⟨trivial, h.skip (.inr (.inl rfl))⟩
  | finished c => exact ⟨trivial, h.skip (.inr (.inr ⟨c, rfl⟩))⟩
  | message m reply => exact append_agrees h m reply
  | checkpoint c => exact replace_agrees h c hc
  | interrupted note =>
    simp only [St.next]
    split
    · rename_i c1; exact fun a => c1 (by rw [ho]; exact a)
    rename_i c1
    have c1 : s.opened = [] := Classical.byContradiction c1
    refine ⟨show openCalls start es = [] from ho ▸ c1, ?_⟩
    exact {
      opened := by simp only [openCalls, messages_snoc]; exact ho
      openedDistinct := h.openedDistinct
      parked := by simp [isParked_snoc, h.parked, Entry.answers]
      parkedDistinct := h.parkedDistinct
      parkedOpen := h.parkedOpen
      turns := by simp [turns_snoc, h.turns, Entry.isTurn]
      turnsBound := h.turnsBound
      empty := by simp only [messages_snoc]; exact h.empty
      reply := by simp [endsInReply_snoc, h.reply, Entry.isMessage]
      interrupted := by simp [isInterrupted_snoc] }
  | parked call =>
    simp only [St.next]
    split
    · rename_i c1
      rintro ⟨a1, a2⟩
      rcases c1 with c1 | c1
      · exact c1 (by rw [ho]; exact a1)
      · exact a2 ((h.parked call).mp c1)
    rename_i c1
    simp only [not_or, Classical.not_not] at c1
    refine ⟨⟨by rw [← ho]; exact c1.1, fun hp => c1.2 ((h.parked call).mpr hp)⟩, ?_⟩
    exact {
      opened := by simp only [openCalls, messages_snoc]; exact ho
      openedDistinct := h.openedDistinct
      parked := by
        intro x
        simp [isParked_snoc, h.parked, Entry.answers, or_comm, eq_comm]
      parkedDistinct := by
        rw [List.nodup_append]
        refine ⟨h.parkedDistinct, by simp, ?_⟩
        intro a ha b hb hab
        rw [List.mem_singleton] at hb
        exact c1.2 (hb ▸ hab ▸ ha)
      parkedOpen := by
        intro x hx
        rcases List.mem_append.mp hx with hx | hx
        · exact h.parkedOpen x hx
        · rw [List.mem_singleton.mp hx]; exact c1.1
      turns := by simp [turns_snoc, h.turns, Entry.isTurn]
      turnsBound := h.turnsBound
      empty := by simp only [messages_snoc]; exact h.empty
      reply := by simp [endsInReply_snoc, h.reply, Entry.isMessage]
      interrupted := by simp [isInterrupted_snoc, h.interrupted, Entry.isMessage] }
  | unparked call =>
    simp only [St.next]
    split
    · rename_i c1; exact fun a => c1 ((h.parked call).mpr a)
    rename_i c1
    have c1 := Classical.not_not.mp c1
    refine ⟨(h.parked call).mp c1, ?_⟩
    exact {
      opened := by simp only [openCalls, messages_snoc]; exact ho
      openedDistinct := h.openedDistinct
      parked := by
        intro x
        simp only [isParked_snoc, ← h.parked, mem_without, Entry.answers, ne_eq, reduceCtorEq,
          Entry.unparked.injEq, false_or, not_false_eq_true, and_true, eq_comm]
      parkedDistinct := h.parkedDistinct.filter _
      parkedOpen := fun x hx => h.parkedOpen x (mem_without.mp hx).1
      turns := by simp [turns_snoc, h.turns, Entry.isTurn]
      turnsBound := h.turnsBound
      empty := by simp only [messages_snoc]; exact h.empty
      reply := by simp [endsInReply_snoc, h.reply, Entry.isMessage]
      interrupted := by simp [isInterrupted_snoc, h.interrupted, Entry.isMessage] }

namespace St

/-- A checkpoint gives the same history whether or not what came before it is read. -/
theorem restore_of_replace {s s' : St} {c : Ckpt} (h : s.replace c = .ok s') :
    restore c = .ok s' := by
  unfold replace at h
  repeat' split at h
  all_goals first | exact h | simp at h

theorem run_append {a b : List Entry} {pos : Nat} {s r : St} (h : run pos (a ++ b) s = .ok r) :
    ∃ mid, run pos a s = .ok mid ∧ run (pos + a.length) b mid = .ok r := by
  induction a generalizing pos s with
  | nil => exact ⟨s, rfl, h⟩
  | cons e a ih =>
    rw [List.cons_append, run] at h
    cases hs : s.next e with
    | error rule => rw [hs] at h; simp at h
    | ok s' =>
      rw [hs] at h
      obtain ⟨mid, h1, h2⟩ := ih h
      refine ⟨mid, by rw [run, hs]; exact h1, ?_⟩
      rw [← h2, List.length_cons]
      congr 1
      omega

end St

/-- `run` takes exactly the legal entries, and otherwise names the first that is not. -/
theorem run_agrees {start : Ckpt} (es past : List Entry) {s : St} (pos : Nat)
    (h : Means start past s) (hl : LegalFrom start past) (hc : ∀ e ∈ es, e.Counted) :
    match St.run pos es s with
    | .ok s' => LegalFrom start (past ++ es) ∧ Means start (past ++ es) s'
    | .error (p, _) => ∃ before e after, es = before ++ e :: after ∧ p = pos + before.length ∧
        LegalFrom start (past ++ before) ∧ ¬ Allowed start (past ++ before) e := by
  induction es generalizing past s pos with
  | nil => simpa [St.run] using ⟨hl, h⟩
  | cons e es ih =>
    have step := next_agrees h e (hc e (by simp))
    unfold St.run
    cases hs : s.next e with
    | error r =>
      rw [hs] at step
      exact ⟨[], e, es, rfl, rfl, by simpa using hl, by rw [List.append_nil]; exact step⟩
    | ok s' =>
      rw [hs] at step
      have := ih (past ++ [e]) (pos + 1) step.2 (legal_snoc.mpr ⟨hl, step.1⟩)
        fun x hx => hc x (by simp [hx])
      simp only
      cases hr : St.run (pos + 1) es s' with
      | ok s'' => simpa [hr] using this
      | error p =>
        rw [hr] at this
        obtain ⟨b, x, a, rfl, hp, h1, h2⟩ := this
        refine ⟨e :: b, x, a, rfl, by simp only [List.length_cons]; omega, ?_, ?_⟩
        · simpa using h1
        · simpa using h2

end History
