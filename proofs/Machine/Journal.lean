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

/-- Replaying goes on where it stopped: a checkpoint among the later entries stands for all before
it. -/
theorem replay_append {base es : List Entry} {h h' : St} (hr : replay base = .ok h)
    (ha : St.all es h = .ok h') : replay (base ++ es) = .ok h' := by
  induction es generalizing base h with
  | nil =>
    simp only [St.all, Except.ok.injEq] at ha
    simpa [← ha] using hr
  | cons e es ih =>
    simp only [St.all] at ha
    split at ha <;> [skip; simp at ha]
    rename_i t ht
    rw [List.append_cons]
    refine ih ?_ ha
    have step : ∀ (l : List Entry) (pos : Nat) (a b : St), St.run pos l a = .ok h →
        St.run pos (l ++ [e]) a = .ok t := by
      intro l
      induction l with
      | nil => intro pos a b h1; simp only [St.run, Except.ok.injEq] at h1; simp [St.run, h1, ht]
      | cons x l ih =>
        intro pos a b h1
        simp only [List.cons_append, St.run] at h1 ⊢
        split at h1 <;> [skip; simp at h1]
        exact ih _ _ b h1
    have hn : ∀ l : List Entry, newest (l ++ [e]) = match e with
        | .checkpoint c => some (l, c, [])
        | _ => (newest l).map fun (b, c, a) => (b, c, a ++ [e]) := by
      intro l
      induction l with
      | nil => cases e <;> rfl
      | cons x l ih =>
        simp only [List.cons_append, newest, ih]
        cases e <;> cases newest l <;> simp <;> cases x <;> simp
    unfold replay at hr ⊢
    rw [hn]
    cases e with
    | checkpoint c => simp [St.restore_of_replace (show h.replace c = .ok t from ht), St.run]
    | _ =>
      cases hb : newest base with
      | none => simp only [hb, Option.map_none] at hr ⊢; exact step _ _ _ h hr
      | some x =>
        simp only [hb, Option.map_some] at hr ⊢
        split at hr <;> [skip; simp at hr]
        exact step _ _ _ h hr

theorem all_of_legal {start : Ckpt} (es past : List Entry) {s : St} (h : Means start past s)
    (hl : LegalFrom start (past ++ es)) (hc : ∀ e ∈ es, e.Counted) :
    ∃ s', St.all es s = .ok s' := by
  induction es generalizing past s with
  | nil => exact ⟨s, rfl⟩
  | cons e es ih =>
    have ha := next_agrees h e (hc e (by simp))
    rw [List.append_cons] at hl
    simp only [St.all]
    cases hs : s.next e with
    | error r => rw [hs] at ha; exact absurd (legal_snoc.mp hl.prefix).2 ha
    | ok t => rw [hs] at ha; exact ih _ ha.2 hl fun e he => hc e (by simp [he])

theorem _root_.History.LegalFrom.counted {start : Ckpt} {es : List Entry} (h : LegalFrom start es) :
    ∀ e ∈ es, e.Counted := by
  intro e he
  obtain ⟨past, rest, rfl⟩ := List.append_of_mem he
  have := h past e rest rfl
  cases e with
  | checkpoint c => exact this.2.1.turnsBound
  | _ => trivial

/-- What may follow a legal journal as far as `replay` reads it, may follow it. -/
theorem _root_.Machine.Extends.legal {base es : List Entry} (h : Extends base es)
    (hb : Legal base) : Legal (base ++ es) := by
  obtain ⟨s, hs⟩ := all_of_legal base [] means_new hb hb.counted
  have hl := all_agrees base [] means_new legal_nil hb.counted hs
  have ho := replay_agrees hb.counted (replay_append (base := []) rfl hs)
  have hc : ∀ e ∈ es, e.Counted := fun e he => h.counted e (by simp [he])
  obtain ⟨t, ht⟩ := all_of_legal es _ ho.2 h hc
  exact (all_agrees es _ hl.2 hl.1 hc ht).1

namespace State

/-- No `Spawned { resumed }` was written or is to be. -/
def NoStart (resumed : Bool) (s : State) : Prop :=
  .spawned resumed ∉ handed s.log ∧ ∀ w ∈ s.queue, ∀ x ∈ w.items, x.entry ≠ .spawned resumed

/-- `base` is the journal the agent continues. -/
def Bases (base : List Entry) (s : State) : Prop :=
  (∃ h, replay base = .ok h) ∧ ((base = [] ∧ s.resume = none ∧ s.NoStart true) ∨
    (∃ op seed, .input (.resume op base seed) ∈ s.log) ∧ s.phase ≠ .new ∧ s.NoStart false)

/-- One write at a time, each legal where it is. -/
def Writes (base : List Entry) : List Event → Prop :=
  EachWrite fun past items => (book past).flight = none ∧
    Extends base ((book past).durable ++ items.map (·.entry))

/-- The entries written after those of `base`, and those being written, are legal, and the state
holds the histories they give. -/
structure Journaled (base : List Entry) (s : State) : Prop where
  bases : Bases base s
  new : s.phase = .new → base = [] ∧ (book s.log).durable = [] ∧
    ∀ items, .effect (.write items) ∉ s.log
  writes : Writes base s.log
  flight : (s.writing = none ∧ (book s.log).flight = none) ∨
    ∃ w es, s.writing = some w ∧ (book s.log).flight = some es ∧
      St.all es s.history = .ok w.after ∧
      LegalFrom (origin base) (later base ++ (book s.log).durable ++ es) ∧
      Means (origin base) (later base ++ (book s.log).durable ++ es) w.after
  legal : LegalFrom (origin base) (later base ++ (book s.log).durable)
  history : Means (origin base) (later base ++ (book s.log).durable) s.history
  replays : replay (base ++ (book s.log).durable) = .ok s.history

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

theorem handed_none {log : List Event} (h : ∀ items, .effect (.write items) ∉ log) :
    handed log = [] := by
  rw [handed, List.flatMap_eq_nil_iff]
  intro e he
  split
  · exact absurd he (h _)
  · rfl

theorem NoStart.act {b : Bool} (k : s.NoStart b) (a : Act i n m s h s' h')
    (hn : s.phase = .new → s.writing = none) (ht : b = true → s.resume = none)
    (hf : b = false → s.phase ≠ .new) : s'.NoStart b := by
  obtain ⟨k1, k2⟩ := k
  constructor
  · by_cases hw : s'.writing = s.writing
    · obtain ⟨⟨es, hl, hq⟩, -⟩ := a.quiet hw
      rwa [hl, handed_quiet hq]
    · rcases a.moves hw hn with ⟨w, rest, after, -, h2, -, -, -, -, -, h7, -⟩ |
        ⟨-, -, -, ⟨es, hl, hq⟩, -⟩
      · rw [h7, handed_append, List.mem_append, not_or]
        refine ⟨k1, ?_⟩
        simp only [handed, List.flatMap_cons, List.flatMap_nil, List.append_nil, List.mem_map,
          not_exists, not_and]
        exact k2 w (by simp [h2])
      · rwa [hl, handed_quiet hq]
  · clear k1
    cases a
    case writeLast c =>
      simp only [writeLast, enqueue]
      cases c <;> simp [give] <;> grind [carryOn]
    all_goals (try cases ‹Lost _ _ _ _›)
    all_goals forms
    all_goals grind [agent, give, results, answers, reportItems, resumeItems]

theorem Bases.act {base : List Entry} (k : Bases base s) (a : Act i n m s h s' h')
    (hn : s.phase = .new → s.writing = none) (hr : s.resume = none → s'.resume = none)
    (hp : s'.phase = .new → s.phase = .new) (hl : ∃ es, s'.log = s.log ++ es) :
    Bases base s' := by
  refine ⟨k.1, ?_⟩
  rcases k.2 with ⟨k1, k2, k3⟩ | ⟨⟨op, seed, k1⟩, k2, k3⟩
  · exact .inl ⟨k1, hr k2, k3.act a hn (fun _ => k2) (by simp)⟩
  · obtain ⟨es, hl⟩ := hl
    exact .inr ⟨⟨op, seed, by rw [hl]; simp [k1]⟩, fun h => k2 (hp h),
      k3.act a hn (by simp) fun _ => k2⟩

theorem Journaled.act {base : List Entry} (k : Journaled base s) (c : Counted s) (g : Given s.log)
    (a : Act i n m s h s' h') (ks : Sound s) :
    ∃ base', Journaled base' s' ∧ (base' = base ∨ base = []) := by
  have hn := ks.new_writing
  by_cases hw : s'.writing = s.writing
  · obtain ⟨⟨es, hl, hq⟩, hh⟩ := a.quiet hw
    have hb : book s'.log = book s.log := by rw [hl, book_quiet hq]
    rcases hh with ⟨hh, hp, hr⟩ | ⟨op, journal, seed, r, hi, hp, hp', hu, hr⟩
    · refine ⟨base, ?_, .inl rfl⟩
      exact {
        bases := k.bases.act a hn hr hp ⟨es, hl⟩
        new := fun h => by
          obtain ⟨h1, h2, h3⟩ := k.new (hp h)
          refine ⟨h1, hb ▸ h2, fun items => ?_⟩
          rw [hl, List.mem_append, not_or]
          exact ⟨h3 items, fun h => by simpa [Event.quiet] using hq _ h⟩
        writes := by unfold Writes; rw [hl]; exact k.writes.quiet hq
        flight := by rw [hw, hb, hh]; exact k.flight
        legal := by rw [hb]; exact k.legal
        history := by rw [hb, hh]; exact k.history
        replays := by rw [hb, hh]; exact k.replays }
    · obtain ⟨-, hd, hn'⟩ := k.new hp
      have ⟨h1, h2⟩ := replay_agrees (g op journal seed hi) (planResume_replay hr)
      refine ⟨journal, ?_, .inr (k.new hp).1⟩
      have hs : s.queue = [] := by
        have := ks.phase
        rw [hp] at this
        have := this.2.1
        simp only [thens, List.append_eq_nil_iff, List.map_eq_nil_iff] at this
        exact this.2
      have hl' : ∀ items, .effect (.write items) ∉ s'.log := fun items => by
        rw [hl, List.mem_append, not_or]
        exact ⟨hn' items, fun h => by simpa [Event.quiet] using hq _ h⟩
      exact {
        bases := ⟨⟨_, planResume_replay hr⟩,
          .inr ⟨⟨op, seed, by rw [hl]; simp [hi]⟩, by simp [hp'], by
          rw [NoStart, handed_none hl', hu, hs]
          simp⟩⟩
        new := fun h => by simp [hp'] at h
        writes := fun past items rest e => absurd (by simp [e]) (hl' items)
        flight := by
          rw [hw, hb]
          rcases k.flight with h | ⟨w, es, h, -⟩
          · exact .inl h
          · simp [hn hp] at h
        legal := by simpa [hb, hd] using h1
        history := by simpa [hb, hd] using h2
        replays := by simpa [hb, hd] using planResume_replay hr }
  · refine ⟨base, ?_, .inl rfl⟩
    rcases a.moves hw hn with ⟨w, rest, after, h1, h2, h3, h4, h5, h6, h8, h7, -⟩ |
      ⟨hf, -, -, -, -, w, hw, hi⟩
    · have hb : book s'.log = ⟨(book s.log).durable, some (w.items.map (·.entry))⟩ := by
        rw [h7, book_snoc]; rfl
      have ha := all_agrees _ _ k.history k.legal (by
        intro e he
        obtain ⟨x, hx, rfl⟩ := List.mem_map.mp he
        exact c w (by simp [h2]) x hx) h3
      have hf : (book s.log).flight = none := by
        rcases k.flight with ⟨-, h⟩ | ⟨_, _, h, -⟩
        · exact h
        · simp [h1] at h
      exact {
        bases := k.bases.act a hn (h8 ▸ id) (h6 ▸ id) ⟨_, h7⟩
        new := fun h => by
          have := ks.phase
          rw [← h6, h] at this
          have := this.2.1
          simp [thens, h2] at this
        writes := by
          unfold Writes
          rw [h7]
          exact EachWrite.write k.writes ⟨hf, by simpa [Extends] using ha.1⟩
        flight := .inr ⟨_, _, h4, by rw [hb], by rw [h5]; exact h3, by rw [hb]; exact ha.1,
          by rw [hb]; exact ha.2⟩
        legal := by rw [hb]; exact k.legal
        history := by rw [hb, h5]; exact k.history
        replays := by rw [hb, h5]; exact k.replays }
    · have : (book s.log).flight = none := by
        rcases hi with ⟨hi, -⟩ | ⟨hi | hi, -⟩ <;> exact book_fresh hf hi
      rcases k.flight with ⟨h, -⟩ | ⟨_, _, -, h, -⟩ <;> simp_all

/-- The state once the answer to the write in flight is known, and before the kernel acts on it. -/
structure Arrived (base : List Entry) (i : Input) (s : State) (w : Writing) : Prop where
  writing : s.writing = some w
  bases : Bases base s
  writes : Writes base s.log
  legal : LegalFrom (origin base) (later base ++ (book s.log).durable)
  flight : (book s.log).flight = none
  history : Means (origin base) (later base ++ (book s.log).durable)
    (if i = .written .durable then w.after else s.history)
  replays : replay (base ++ (book s.log).durable) =
    .ok (if i = .written .durable then w.after else s.history)

theorem Bases.input {base : List Entry} (k : Bases base s) (i : Input) (ticket : Nat) :
    Bases base { s with log := s.log ++ [.input i], ticket := ticket } := by
  have h : handed (s.log ++ [.input i]) = handed s.log := by simp [handed]
  refine ⟨k.1, ?_⟩
  rcases k.2 with ⟨h1, h2, h3⟩ | ⟨⟨op, seed, h1⟩, h2, h3⟩
  · exact .inl ⟨h1, h2, h ▸ h3.1, h3.2⟩
  · exact .inr ⟨⟨op, seed, by simp [h1]⟩, h2, h ▸ h3.1, h3.2⟩

theorem Writes.input {base : List Entry} {log : List Event} (k : Writes base log) (i : Input) :
    Writes base (log ++ [.input i]) :=
  EachWrite.append k (by simp)

/-- The answer to a write leaves the journal legal. -/
theorem Journaled.answer {base : List Entry} (k : Journaled base s) {w : Writing}
    (hw : s.writing = some w) (d : Written) (ticket : Nat) :
    Arrived base (.written d) { s with log := s.log ++ [.input (.written d)], ticket := ticket }
      w := by
  rcases k.flight with ⟨h, -⟩ | ⟨w', es, h, hf, ha, hl, hm⟩
  · simp [hw] at h
  · obtain rfl : w = w' := by simpa [hw] using h
    have hr := replay_append k.replays ha
    refine ⟨hw, k.bases.input _ _, k.writes.input _, ?_, ?_, ?_, ?_⟩ <;> cases d
    case refine_1.durable => simpa [book_snoc, Book.after, hf] using hl
    case refine_3.durable => simpa [book_snoc, Book.after, hf] using hm
    case refine_4.durable => simpa [book_snoc, Book.after, hf] using hr
    all_goals first
      | (simp [book_snoc, Book.after]; done)
      | simpa [book_snoc, Book.after] using k.legal
      | simpa [book_snoc, Book.after] using k.history
      | simpa [book_snoc, Book.after] using k.replays

/-- The first action after the answer to a write brings the state up to the journal. -/
theorem Arrived.act {base : List Entry} {w : Writing} (k : Arrived base i s w)
    (a : Act i n m s h s' h') (hn : s.phase = .new → s.writing = none) (hw : s'.writing = none) :
    Journaled base s' := by
  rcases a.moves (by simp [hw, k.writing]) hn with
    ⟨w, rest, after, h1, -⟩ | ⟨-, -, hp, ⟨es, hl, hq⟩, hr, w', h1, hi⟩
  · simp [k.writing] at h1
  · obtain rfl : w = w' := by simpa [k.writing] using h1
    have hb : book s'.log = book s.log := by rw [hl, book_quiet hq]
    have hh : (if i = .written .durable then w.after else s.history) = s'.history := by
      rcases hi with ⟨rfl, hi⟩ | ⟨rfl | rfl, hi⟩ <;> simp [hi]
    exact {
      bases := k.bases.act a hn hr (fun h => absurd h hp) ⟨es, hl⟩
      new := fun h => absurd h hp
      writes := by unfold Writes; rw [hl]; exact k.writes.quiet hq
      flight := .inl ⟨hw, by rw [hb]; exact k.flight⟩
      legal := by rw [hb]; exact k.legal
      history := by rw [hb, ← hh]; exact k.history
      replays := by rw [hb, ← hh]; exact k.replays }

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
    bases := k.bases.input _ _
    new := fun h => by simpa [hb] using k.new h
    writes := k.writes.input _
    flight := by simpa only [hb] using k.flight
    legal := by simpa only [hb] using k.legal
    history := by simpa only [hb] using k.history
    replays := by simpa only [hb] using k.replays }

/-- An effect that writes nothing changes nothing here. -/
theorem Journaled.say {base : List Entry} {e : Effect} (k : Journaled base s)
    (he : (Event.effect e).quiet) : Journaled base (s.say e) := by
  have hq : ∀ x ∈ [Event.effect e], x.quiet := by simpa using he
  have hb : book (s.log ++ [.effect e]) = book s.log := book_quiet hq
  have hh : handed (s.log ++ [.effect e]) = handed s.log := handed_quiet hq
  exact {
    bases := by simpa [Bases, NoStart, State.say, hh] using k.bases
    new := fun h => by
      obtain ⟨h1, h2, h3⟩ := k.new h
      refine ⟨h1, by rw [State.say, hb]; exact h2, fun items => ?_⟩
      simp only [State.say, List.mem_append, not_or]
      exact ⟨h3 items, fun h => absurd (hq _ h) (by simp [Event.quiet])⟩
    writes := k.writes.quiet hq
    flight := by simpa only [State.say, hb] using k.flight
    legal := by simpa only [State.say, hb] using k.legal
    history := by simpa only [State.say, hb] using k.history
    replays := by simpa only [State.say, hb] using k.replays }

theorem Journaled.continues {base : List Entry} (k : Journaled base s) : Continues s.log base := by
  rcases k.bases.2 with ⟨rfl, -, h⟩ | ⟨⟨op, seed, h1⟩, -, h⟩
  · exact .spawned h.1
  · exact .resumed h1 h.1

theorem Journaled.empty (keepParked : Bool) : Journaled [] (.new keepParked) where
  bases := ⟨⟨_, rfl⟩, .inl ⟨rfl, rfl, by simp [NoStart, State.new, handed]⟩⟩
  new _ := ⟨rfl, rfl, by simp [State.new]⟩
  writes := fun past items rest h => by simp [State.new] at h
  flight := .inl ⟨rfl, rfl⟩
  legal := legal_nil
  history := means_new
  replays := rfl

end State
end Machine
