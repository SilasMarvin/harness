import Machine.Drained
import Machine.Size

/-!
# When the kernel writes
-/

namespace Machine

open History

theorem answered_input {log : List Event} {es : List Entry} {how d : Written} :
    Answered (log ++ [.input (.written d)]) es how ↔
      Answered log es how ∨ d = how ∧ (book log).flight = some es := by
  constructor
  · rintro ⟨past, rest, h, hf⟩
    rcases List.eq_nil_or_concat rest with rfl | ⟨rest, x, rfl⟩
    · obtain ⟨rfl, h'⟩ := List.append_inj' h rfl
      cases h'
      exact .inr ⟨rfl, hf⟩
    · rw [List.concat_eq_append, ← List.cons_append, ← List.append_assoc] at h
      exact .inl ⟨past, rest, List.append_inj_left' h rfl, hf⟩
  · rintro (⟨past, rest, rfl, hf⟩ | ⟨rfl, hf⟩)
    · exact ⟨past, rest ++ [.input (.written d)], by simp, hf⟩
    · exact ⟨log, [], rfl, hf⟩

theorem answered_other {log : List Event} {es : List Entry} {how : Written} {e : Event}
    (h : ∀ d, e ≠ .input (.written d)) : Answered (log ++ [e]) es how ↔ Answered log es how := by
  constructor
  · rintro ⟨past, rest, h', hf⟩
    rcases List.eq_nil_or_concat rest with rfl | ⟨rest, x, rfl⟩
    · obtain ⟨-, h'⟩ := List.append_inj' h' rfl
      cases h'
      exact absurd rfl (h how)
    · rw [List.concat_eq_append, ← List.cons_append, ← List.append_assoc] at h'
      exact ⟨past, rest, List.append_inj_left' h' rfl, hf⟩
  · rintro ⟨past, rest, rfl, hf⟩
    exact ⟨past, rest ++ [e], by simp, hf⟩

theorem answered_effects {log es' : List Event} {es : List Entry} {how : Written}
    (h : ∀ e ∈ es', e.isEffect) : Answered (log ++ es') es how ↔ Answered log es how := by
  induction es' generalizing log with
  | nil => simp
  | cons e es' ih =>
    rw [List.append_cons, ih fun x hx => h x (by simp [hx]), answered_other]
    rintro d rfl
    simpa [Event.isEffect] using h _ (List.mem_cons_self ..)

theorem failed_effects {log es : List Event} (h : ∀ e ∈ es, e.isEffect) :
    Failed (log ++ es) ↔ Failed log := by simp only [Failed, answered_effects h]

theorem superseded_effects {log es : List Event} (h : ∀ e ∈ es, e.isEffect) :
    Superseded (log ++ es) ↔ Superseded log := by simp only [Superseded, answered_effects h]

theorem not_plain (c : Option Cause) : ¬ Plain (.finished c) := fun h => h.2 c rfl

theorem not_plain' (b : Bool) : ¬ Plain (.spawned b) := fun h => h.1 b rfl

theorem Shape.finished {next : Then} {es : List Entry} {c : Option Cause} (k : Shape next es)
    (h : .finished c ∈ es) : next = .finished := by
  have h1 := not_plain
  have h2 := not_plain'
  cases next <;> simp only [Shape, results] at k <;> grind

theorem Shape.spawned {next : Then} {es : List Entry} {b : Bool} (k : Shape next es)
    (h : .spawned b ∈ es) :
    ∃ op, next = .spawned op ∧ b = false ∨ next = .resumed op ∧ b = true := by
  have h1 := not_plain'
  cases next <;> simp only [Shape, results] at k
  case spawned op => refine ⟨op, .inl ⟨rfl, ?_⟩⟩; grind
  case resumed op => refine ⟨op, .inr ⟨rfl, ?_⟩⟩; grind
  all_goals grind

theorem Shape.last {next : Then} {es : List Entry} (k : Shape next es) (before : List Entry)
    (cause : Option Cause) (after : List Entry) (h : es = before ++ .finished cause :: after) :
    after = [] := by
  have hn := k.finished (c := cause) (by simp [h])
  subst hn
  obtain ⟨before', cause', rfl, hp⟩ := k
  rcases List.eq_nil_or_concat after with rfl | ⟨after, x, rfl⟩
  · rfl
  · rw [List.concat_eq_append, ← List.cons_append, ← List.append_assoc] at h
    have := List.append_inj_left' h rfl
    exact absurd rfl ((hp (.finished cause) (by simp [this])).2 cause)

namespace State

/-- The writes made were in order, and so will the next one be. -/
structure Disciplined (s : State) : Prop where
  writes : EachWrite Orderly s.log
  aloft : ∀ w, s.writing = some w → ∃ es, (book s.log).flight = some es ∧ Shape w.next es
  idle : s.writing = none → (book s.log).flight = none
  finished : ∀ c, .finished c ∈ handed s.log → s.queue = [] ∧
    (s.phase = .over ∨ s.phase = .closing ∧ ∃ w, s.writing = some w ∧ w.next = .finished)
  failed : Failed s.log → s.failed = true ∨ s.phase = .over
  failure : s.failed = true → Failed s.log
  superseded : Superseded s.log → s.phase = .over

variable {i : Input} {n m : Nat} {s s' : State} {h h' : Option Held}

theorem _root_.Machine.Act.over (a : Act i n m s h s' h') (k : Sound s) (hp : s.phase = .over) :
    s'.phase = .over := by
  have h1 : s.writing = none ∧ s.queue = [] := by
    have := k.phase
    rw [hp] at this
    simpa [thens] using this.2.2.1
  acts a <;> grind

theorem _root_.Machine.Act.fails (a : Act i n m s h s' h') (hf : s.failed = true) :
    s'.failed = true := by
  acts a <;> grind

/-- A failure comes with the answer to a write. -/
theorem _root_.Machine.Act.failing (a : Act i n m s h s' h') (d : i.fails = false → Drained s)
    (q : Queued s) (hw : ∀ d, i = .written d → s.writing = none) (hf : s'.failed = true) :
    s.failed = true := by
  have legal := fun {items next rest r} (hi : i = .deliver) =>
    (d (by rw [hi]; rfl)).legal (items := items) (next := next) (rest := rest)
    (r := r) q
  acts a
  all_goals first
    | exact hf
    | assumption
    | exact (legal ‹_› ‹_› ‹_› ‹_›).elim
    | grind

/-- The write of the finish is the last one there is. -/
theorem Sound.finishing (k : Sound s) (h : .finished ∈ s.thens) :
    s.phase = .closing ∧ ∀ t ts, s.thens = t :: ts → t = .finished → ts = [] := by
  have k3 := k.phase
  cases hp : s.phase <;> rw [hp] at k3 <;> simp only [InPhase] at k3
  case new => simp [k3.2.1] at h
  case starting =>
    rcases k3.2.2.2.2 with ⟨-, h1⟩ | ⟨-, t, h1, h2⟩
    · simp [h1] at h
    · simp only [h1, List.mem_singleton] at h; subst h; simp [Then.isStart] at h2
  case running => exact absurd rfl (k3.2 _ h).2
  case finishing => exact absurd rfl (k3.2.1 _ h).2
  case over => simp [k3.2.2.1] at h
  case closing =>
    refine ⟨rfl, fun t ts h1 h2 => ?_⟩
    rcases k3.2.2 with h3 | ⟨-, h3⟩
    · simpa [h1, h2, Closes] using h3
    · simpa [Then.isRecord] using h3 _ h

/-- Nothing follows the write of the finish. -/
theorem _root_.Machine.Act.finishing (a : Act i n m s h s' h') (k : Sound s)
    (hw : ∀ d, i = .written d → s.writing = none) (hq : s.queue = [])
    (hp : s.phase = .over ∨ s.phase = .closing ∧ ∃ w, s.writing = some w ∧ w.next = .finished) :
    s'.queue = [] ∧
      (s'.phase = .over ∨ s'.phase = .closing ∧ ∃ w, s'.writing = some w ∧ w.next = .finished) := by
  have h1 := k.phase
  have h2 : s.phase = .over → s.writing = none := fun h => by
    rw [h] at h1; have := h1.2.2.1; simp only [thens] at this; simp_all
  have h3 := k.recovering
  have h4 : s.op = .none := by
    rcases hp with h | ⟨h, -⟩ <;> rw [h] at h1 <;> exact h1.1.op
  acts a <;> grind

/-- The kernel writes in `settle`. -/
theorem _root_.Machine.Act.writes (a : Act i n m s h s' h') (hw : s.writing = none)
    (hw' : s'.writing ≠ none) : i = .deliver := by
  acts a <;> first | assumption | exact absurd hw hw' | simp at hw'

theorem Disciplined.act (o : Disciplined s) (d : i.fails = false → Drained s) (g : Fair s)
    (hw : ∀ d, i = .written d → s.writing = none) (a : Act i n m s h s' h') : Disciplined s' := by
  have q := g.queued
  have k := g.sound
  obtain ⟨es, hl, he⟩ := a.returns
  have hover := k.phase
  have failed' : Failed s'.log → s'.failed = true ∨ s'.phase = .over := fun hf => by
    rw [hl, failed_effects he] at hf
    exact (o.failed hf).imp a.fails (a.over k)
  have failure' : s'.failed = true → Failed s'.log := fun hf => by
    rw [hl, failed_effects he]; exact o.failure (a.failing d q hw hf)
  have superseded' : Superseded s'.log → s'.phase = .over := fun hs => by
    rw [hl, superseded_effects he] at hs; exact a.over k (o.superseded hs)
  by_cases hm : s'.writing = s.writing
  · obtain ⟨⟨es, hl, hq⟩, -⟩ := a.quiet hm
    refine ⟨hl ▸ o.writes.quiet hq, ?_, ?_, ?_, failed', failure', superseded'⟩
    · rw [hl, book_quiet hq, hm]; exact o.aloft
    · rw [hl, book_quiet hq, hm]; exact o.idle
    · rw [hl, handed_quiet hq]
      intro c hc
      exact a.finishing k hw (o.finished c hc).1 (o.finished c hc).2
  · rcases a.moves hm k.new_writing with ⟨w, rest, after, h1, h2, h3, h4, h5, h6, h8, h7, h9⟩ |
      ⟨hf, -, -, -, -, w, hw', hi⟩
    · have hs := q.shaped w (by simp [h2])
      have hp : s.phase ≠ .over := by
        intro hp
        rw [hp] at hover
        have := hover.2.2.1
        simp [thens, h2] at this
      refine ⟨?_, ?_, by simp [h4], ?_, failed', failure', superseded'⟩
      · rw [h7]
        refine o.writes.write ⟨?_, ?_, hs.last, ?_, ?_⟩
        · exact o.idle h1
        · intro c hc; simpa [h2] using (o.finished c hc).1
        · intro hf
          have := (o.failed hf).resolve_right hp
          exact ((d (by rw [a.writes h1 (by simp [h4])]; rfl) this).1 w (by simp [h2])).2
        · exact fun hs => hp (o.superseded hs)
      · intro v hv
        rw [h4] at hv
        cases hv
        exact ⟨_, by rw [h7, book_snoc]; rfl, hs⟩
      · intro c hc
        rw [h7, handed_append, List.mem_append] at hc
        rcases hc with hc | hc
        · simpa [h2] using (o.finished c hc).1
        · have hn : w.next = .finished := hs.finished (c := c)
            (by simpa [handed, Write.entries] using hc)
          obtain ⟨hp, ht⟩ := k.finishing (by simp [thens, h2, hn])
          have : rest = [] := by
            simpa using ht w.next (rest.map (·.next)) (by simp [thens, h1, h2]) hn
          exact ⟨h9.trans this, .inr ⟨h6.trans hp, _, h4, hn⟩⟩
    · rcases hi with ⟨hi, -⟩ | ⟨hi | hi, -⟩ <;> simp [hw _ hi] at hw'

/-- What is in flight has the shape of what it was written for. -/
def Aloft (s : State) : Prop := ∀ es, (book s.log).flight = some es →
  ∃ w, s.writing = some w ∧ Shape w.next es

theorem Disciplined.known (o : Disciplined s) : Aloft s := fun es h => by
  cases hw : s.writing with
  | none => simp [o.idle hw] at h
  | some w =>
    obtain ⟨es', h1, h2⟩ := o.aloft w hw
    exact ⟨w, rfl, Option.some.inj (h1.symm.trans h) ▸ h2⟩

theorem Aloft.arrive (k : Aloft s) (i : Input) (ticket : Nat) :
    Aloft { s with log := s.log ++ [.input i], ticket := ticket } := by
  intro es h
  rw [book_snoc] at h
  cases i <;> first | exact k es h | (rename_i d; cases d <;> cases h)

/-- What the action that takes the answer to a write does, by what the write was for. -/
theorem _root_.Machine.Act.answers {d : Written} {w : Writing} (a : Act (.written d) n m s h s' h')
    (hw : s.writing = some w) (hw' : s'.writing = none) :
    (d ≠ .durable → s'.failed = true ∨ s'.phase = .over) ∧
      (d = .durable → s'.failed = s.failed) ∧
      (d ≠ .durable → (∃ op, w.next = .resumed op) → s'.phase = .over) ∧
      (d = .refused → (∃ op, w.next = .spawned op) → s'.phase = .over) ∧
      (w.next = .finished → s'.phase = .over ∧ s'.queue = s.queue) := by
  cases d <;> acts a
  all_goals first
    | exact absurd (hw.symm.trans hw') (by simp)
    | (simp at hw'; done)
    | (simp_all [Then.isStart]; done)
    | (simp_all [Then.isStart]; grind)

theorem Disciplined.answer (o : Disciplined s) (g : Good s) {d : Written} {w : Writing}
    (hw : s.writing = some w) (a : Act (.written d) n m (s.arrive (.written d)) h s' h')
    (hw' : s'.writing = none) : Disciplined s' := by
  have k : Sound (s.arrive (.written d)) := g.sound.arrive _ _
  obtain ⟨es, hl, he⟩ := a.returns
  have hlog : (s.arrive (.written d)).log = s.log ++ [.input (.written d)] := rfl
  obtain ⟨es', hf, hs⟩ := o.aloft w hw
  have hq : ∃ es, s'.log = (s.arrive (.written d)).log ++ es ∧ ∀ e ∈ es, e.quiet := by
    rcases a.moves (fun h => absurd ((hw'.symm.trans h).trans hw) (by simp)) k.new_writing with
      ⟨_, _, _, h, -⟩ | ⟨-, -, -, h, -⟩
    · exact absurd (h.symm.trans hw) (by simp)
    · exact h
  obtain ⟨es'', hl', hq⟩ := hq
  have hp : s.phase ≠ .over := by
    intro hp
    have := g.sound.phase
    rw [hp] at this
    have := this.2.2.1
    simp [thens, hw] at this
  obtain ⟨key1, key2, key3, key4, key5⟩ := a.answers hw hw'
  have ha : ∀ es how, Answered s'.log es how ↔
      Answered s.log es how ∨ d = how ∧ es' = es := by
    intro es₁ how
    rw [hl, answered_effects he, hlog, answered_input, hf]
    simp
  have hfail : Failed s.log → s.failed = true := fun h => (o.failed h).resolve_right hp
  refine ⟨?_, by simp [hw'], ?_, ?_, ?_, ?_, ?_⟩
  · rw [hl']
    exact EachWrite.quiet (EachWrite.append o.writes (by simp)) hq
  · intro _
    rw [hl', book_quiet hq, hlog, book_snoc]
    cases d <;> rfl
  · intro c hc
    have hh : handed (s.log ++ [.input (.written d)]) = handed s.log := by simp [handed]
    rw [hl', handed_quiet hq] at hc
    replace hc : _ ∈ handed s.log := hh ▸ hc
    obtain ⟨h1, h2⟩ := o.finished c hc
    obtain ⟨-, v, hv, hn⟩ := h2.resolve_left hp
    obtain rfl : w = v := by simpa [hw] using hv
    exact ⟨(key5 hn).2.trans h1, .inl (key5 hn).1⟩
  · rintro ⟨es₁, how, h, hd⟩
    rcases (ha es₁ how).mp h with h | ⟨rfl, rfl⟩
    · by_cases hd' : d = .durable
      · exact .inl ((key2 hd').trans (hfail ⟨_, _, h, hd⟩))
      · exact key1 hd'
    · exact key1 hd
  · intro hf'
    by_cases hd : d = .durable
    · obtain ⟨es₁, how, h, hd⟩ := o.failure ((key2 hd).symm.trans hf')
      exact ⟨es₁, how, (ha _ _).mpr (.inl h), hd⟩
    · exact ⟨es', d, (ha _ _).mpr (.inr ⟨rfl, rfl⟩), hd⟩
  · rintro ⟨es₁, how, h, hd⟩
    rcases (ha es₁ how).mp h with h | ⟨rfl, rfl⟩
    · exact absurd (o.superseded ⟨_, _, h, hd⟩) hp
    · rcases hd with ⟨hd, h⟩ | ⟨hd, h⟩
      · obtain ⟨op, ⟨-, h⟩ | ⟨h, -⟩⟩ := hs.spawned h
        · simp at h
        · exact key3 hd ⟨op, h⟩
      · obtain ⟨op, ⟨h, -⟩ | ⟨-, h⟩⟩ := hs.spawned h
        · exact key4 hd ⟨op, h⟩
        · simp at h

theorem Disciplined.input (o : Disciplined s) (i : Input) (ticket : Nat)
    (hi : s.writing = none ∨ ∀ d, i ≠ .written d) :
    Disciplined { s with log := s.log ++ [.input i], ticket := ticket } := by
  have ha : ∀ es how, Answered (s.log ++ [.input i]) es how ↔ Answered s.log es how := by
    intro es how
    rcases hi with hw | hi
    · cases i with
      | written d => rw [answered_input, (o.idle hw)]; simp
      | _ => exact answered_other (by simp)
    · exact answered_other fun d h => hi d (by simpa using h)
  have hh : handed (s.log ++ [.input i]) = handed s.log := by simp [handed]
  refine ⟨EachWrite.append o.writes (by simp), ?_, ?_, ?_, ?_, ?_, ?_⟩
  · intro w hw
    obtain ⟨es, h1, h2⟩ := o.aloft w hw
    refine ⟨es, ?_, h2⟩
    have hi := hi.resolve_left (by simp [show s.writing = _ from hw])
    rw [← h1, book_snoc]
    cases i <;> first | rfl | exact absurd rfl (hi _)
  · intro hw
    have := o.idle hw
    rw [book_snoc]
    cases i with
    | written d => cases d <;> rfl
    | _ => exact this
  · intro c hc; exact o.finished c (hh ▸ hc)
  · rintro ⟨es, how, h, hd⟩; exact o.failed ⟨es, how, (ha _ _).mp h, hd⟩
  · intro h
    obtain ⟨es, how, h, hd⟩ := o.failure h
    exact ⟨es, how, (ha _ _).mpr h, hd⟩
  · rintro ⟨es, how, h, hd⟩; exact o.superseded ⟨es, how, (ha _ _).mp h, hd⟩

/-- What holds between two steps. -/
structure Ordered (s : State) : Prop where
  drained : Drained s
  disciplined : Disciplined s

theorem Ordered.new (keepParked : Bool) : Ordered (.new keepParked) := by
  have ha : ∀ es how, ¬ Answered [] es how := by rintro es how ⟨past, rest, h, -⟩; simp at h
  refine ⟨by simp [Drained, State.new], ?_, by simp [State.new], ?_, ?_, ?_, ?_, ?_⟩
  · rintro past items rest h; simp [State.new] at h
  · intro _; rfl
  · simp [State.new, handed]
  · rintro ⟨es, how, h, -⟩; exact absurd h (ha _ _)
  · simp [State.new]
  · rintro ⟨es, how, h, -⟩; exact absurd h (ha _ _)

/-- To prove `P` of every state after a step, prove that each action keeps it. Between two actions
the writes were in order. -/
theorem Ordered.step_ind {P : State → Prop} (o : Ordered s) (g : Good s) (c : i.Counted)
    (arrive : ∀ ticket, s.writing = none ∨ (∀ d, i ≠ .written d) →
      P { s with log := s.log ++ [.input i], ticket := ticket })
    (first : ∀ {d : Written} {w : Writing} {n m : Nat} {t : State} {h : Option Held},
      i = .written d → s.writing = some w → Act (.written d) n m (s.arrive (.written d)) none t h →
      t.writing = none → P t)
    (act : ∀ {j : Input} {n m : Nat} {t t' : State} {h h' : Option Held}, Fair t →
      Disciplined t → (∀ d, j = .written d → t.writing = none) → P t → Act j n m t h t' h' →
      P t') :
    Ordered (s.step i) ∧ P (s.step i) := by
  rcases step_eq s i with ⟨⟨op, ht, -⟩, h⟩ | ⟨fresh, h⟩ <;> rw [h]
  · have hi : ∀ d, i ≠ .written d := by rintro d rfl; simp [Input.ticket] at ht
    have o' := o.disciplined.input i s.ticket (.inr hi)
    have g' := (g.input c s.ticket (.inr hi) (Nat.le_refl _)).toFair
    have hw : ∀ d, i = .written d → s.writing = none := fun d hd => absurd hd (hi d)
    exact ⟨⟨o.drained, o'.act (fun _ => o.drained) g' hw (h := none) (.refused .usedTicket)⟩,
      act (h := none) g' o' hw (arrive _ (.inr hi)) (.refused .usedTicket)⟩
  · have dr := o.drained.take g c fresh
    refine Good.settle_ind (P := fun t => Ordered t ∧ P t) (g.take c fresh) ?_ fun g p a =>
      ⟨⟨p.1.drained.act g.queued g.sound a rfl,
        p.1.disciplined.act (fun _ => p.1.drained) g (by simp) a⟩,
        act g p.1.disciplined (by simp) p.2 a⟩
    have := Good.take_ind (P := fun t _ =>
      (Disciplined t ∧ (i.fails = false → Drained t)) ∧ P t) g c fresh ?_ ?_ ?_
    · exact ⟨⟨dr, this.1.1⟩, this.2⟩
    · exact fun hw => ⟨⟨o.disciplined.input i _ hw, fun _ => o.drained⟩, arrive _ hw⟩
    · intro d w n m t h hi hw a ht
      refine ⟨?_, first hi hw a ht⟩
      subst hi
      refine ⟨o.disciplined.answer g hw a ht, fun hf => ?_⟩
      exact Drained.act (s := s.arrive (.written d)) o.drained
        (g.queued.arrive _ _) (g.sound.arrive _ _) a hf
    · intro n m t t' h h' g hw p a
      exact ⟨⟨p.1.1.act p.1.2 g hw a, fun hf => (p.1.2 hf).act g.queued g.sound a hf⟩,
        act g p.1.1 hw p.2 a⟩

/-- So it is once the input has been taken. -/
theorem Ordered.take (o : Ordered s) (g : Good s) (c : i.Counted) (fresh : ¬ s.Stale i) :
    Ordered ((s.arrive i).take i) := by
  refine ⟨o.drained.take g c fresh, ?_⟩
  refine (Good.take_ind (P := fun t _ => Disciplined t ∧ (i.fails = false → Drained t)) g c fresh
    (fun hw => ⟨o.disciplined.input i _ hw, fun _ => o.drained⟩) ?_ fun g hw p a =>
      ⟨p.1.act p.2 g hw a, fun hf => (p.2 hf).act g.queued g.sound a hf⟩).1
  intro d w n m t h hi hw a ht
  subst hi
  refine ⟨o.disciplined.answer g hw a ht, fun hf => ?_⟩
  exact Drained.act (s := s.arrive (.written d)) o.drained
    (g.queued.arrive _ _) (g.sound.arrive _ _) a hf

theorem Ordered.step (o : Ordered s) (g : Good s) (c : i.Counted) : Ordered (s.step i) :=
  (o.step_ind (P := fun _ => True) g c (fun _ _ => trivial) (fun _ _ _ _ => trivial)
    fun _ _ _ _ _ => trivial).1

end State
end Machine
