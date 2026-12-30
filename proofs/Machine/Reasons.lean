import Machine.Sequence
import Machine.Speaks
import Machine.Wakes

/-!
# What decided a reply that is still to be given
-/

namespace Machine

open History

/-- An operation that only writes is told its own result. What another is told was decided in the
past, by what applied then, and `A` holds of what passed since. -/
def Reasoned (A : List Event → Prop) (log : List Event) (t : Nat) (q : Request) (r : Reply) :
    Prop :=
  q.isWrite = true ∧ r.isOwn = true ∨ q.isWrite = false ∧ ∃ before after, log = before ++ after ∧
    (ChainEnded before t ∨ (CallsEnded before t ∨ TurnCame before t ∧ r ≠ .ok .completed) ∧
      RecordAloft before ∧ A after) ∧ Names before t r

theorem Reasoned.append {A B : List Event → Prop} {log es : List Event} {t : Nat} {q : Request}
    {r : Reply} (k : Reasoned A log t q r) (f : ∀ after, A after → B (after ++ es)) :
    Reasoned B (log ++ es) t q r := by
  refine k.imp id fun ⟨h1, before, after, h2, h3, h4⟩ => ⟨h1, before, after ++ es, ?_, ?_, h4⟩
  · rw [h2, List.append_assoc]
  · exact h3.imp id fun h => ⟨h.1, h.2.1, f _ h.2.2⟩

theorem Waits.append {t : Nat} {log es : List Event} (k : Waits t log)
    (h : ∀ e ∈ es, e.Mute t) : Waits t (log ++ es) := fun e he =>
  (List.mem_append.mp he).elim (k e) fun he => .inl (h e he)

theorem Waits.record {t : Nat} {log : List Event} {items : List Item} (k : Waits t log)
    (h : items.map (·.entry) = [.record]) : Waits t (log ++ [.effect (.write items)]) :=
  fun e he => (List.mem_append.mp he).elim (k e) fun he =>
    .inr ⟨items, List.mem_singleton.mp he, h⟩

theorem Waits.last {t : Nat} {log : List Event} {items : List Item} (k : Waits t log)
    (h : IsLast items) : WritesLast t (log ++ [.effect (.write items)]) :=
  ⟨log, items, [], rfl, k, h, by simp⟩

theorem WritesLast.append {t : Nat} {log es : List Event} (k : WritesLast t log)
    (h : ∀ e ∈ es, e.Mute t) : WritesLast t (log ++ es) := by
  obtain ⟨before, items, after, rfl, h1, h2, h3⟩ := k
  exact ⟨before, items, after ++ es, by simp, h1, h2, fun e he =>
    (List.mem_append.mp he).elim (h3 e) (h e)⟩

theorem ChainEnded.append {log es : List Event} {t : Nat} (k : ChainEnded log t)
    (h : ∀ e ∈ es, e.isEffect) : ChainEnded (log ++ es) t := by
  obtain ⟨past, i, rest, rfl, h1, h2⟩ := k
  exact ⟨past, i, rest ++ es, by simp, fun e he => (List.mem_append.mp he).elim (h1 e) (h e), h2⟩

/-- What the answer `r` to the operation `t` says, that `q` asked for, after `past`. -/
def Verdict (past : List Event) (t : Nat) (q : Request) (r : Reply) : Prop :=
  r = .error .dropped ∧ (.input (.drop t) ∈ past ∨ .input .returned ∈ past) ∨
    r = .error .closed ∧ (JustAsked past t q ∨ .input .returned ∈ past) ∨
    r = .error .journal ∧ Failed past ∨
    ¬ Failed past ∧ (Reasoned (Concludes t) past t q r ∨
      (∃ max, q = .dispatch max) ∧ (∀ call, .effect (.startCall t call) ∉ past) ∧
        r = .ok .completed)

namespace State

variable {i : Input} {n m : Nat} {s s' : State} {h h' : Option Held}

/-- The ticket `t` was brought for an operation, of whose request `P` holds. -/
def AskedFor (b : Nat → Option Input) (t : Nat) (P : Request → Prop) : Prop :=
  ∃ q, b t = some (.begin t q) ∧ P q

/-- The ticket in hand is of an operation whose end is decided now. -/
def Due (i : Input) (s : State) (x : Held) (q : Request) : Prop :=
  s.phase ≠ .over ∧ (i.ends x.op ∧ ChainEnded s.log x.op ∧ q.isWrite = false ∧ x.request = none ∨
    i.goesOn = true ∧ s.op = .none ∧ x.by_ = none ∧ RecordAloft s.log ∧
      (x.request = none ∧ q.isWrite = false ∧ (CallsEnded s.log x.op ∨
        TurnCame s.log x.op ∧ (s.failed = true ∨ s.stop ≠ none ∨ s.interrupt ≠ none)) ∨
        x.request = some q ∧ TurnCame s.log x.op))

/-- What was decided, and what the log says of each reply. -/
structure Decides (i : Input) (s : State) (h : Option Held) : Prop where
  still : ∀ w, s.writing = some w → w.next.isRecord = true → w.after.opened = s.history.opened
  found : ∀ t max, s.op = .dispatch t max → s.dropped = false →
    (∃ call, .effect (.startCall t call) ∈ s.log) ∨ s.calls = [] ∧ s.history.opened ≠ []
  fallen : Failed s.log → i.fails = true ∨ s.failed = true ∨ s.phase = .over
  lost : s.failed = true → ∀ w, s.writing = some w → w.next = .finished
  op : ∀ t, s.op.ticket = some t → s.op ≠ .writing t → s.dropped = false →
    AskedFor (brought s.log) t (·.isWrite = false)
  samples : ∀ x ∈ s.samples, AskedFor (brought s.log) x.op (·.isWrite = false)
  ended : ∀ t, i.ends t → s.Chains t ∨ (∃ x, h = some x ∧ x.op = t) → ChainEnded s.log t
  held : ∀ x, h = some x → NoBegin (brought s.log) x.op ∨ (∃ q, i = .begin x.op q) ∨
    (i = .drop x.op ∨ i = .returned) ∨ AskedFor (brought s.log) x.op (s.Due i x)
  last : ∀ w ∈ s.queue, w.next.isEnd = true → IsLast w.items
  sampled : ∀ t, .sampled t ∈ s.thens → AskedFor (brought s.log) t fun q =>
    Reasoned (fun _ => False) s.log t q (.ok .completed)
  queue : ∀ u ∈ s.queue.map (·.next), ∀ t r, s.Says u t r → NoBegin (brought s.log) t ∨
    AskedFor (brought s.log) t fun q => Reasoned (Waits t) s.log t q r
  writing : ∀ u, s.writing.map (·.next) = some u → ∀ t r, s.Says u t r →
    NoBegin (brought s.log) t ∨
      AskedFor (brought s.log) t fun q => Reasoned (WritesLast t) s.log t q r
  log : ∀ past t r rest, s.log = past ++ .effect (.reply t r) :: rest → NoBegin (brought past) t ∨
    AskedFor (brought past) t fun q => Verdict past t q r

/-- Where nothing is in progress and no interrupt is pending, none is accepted. -/
theorem Within.accepted_none (w : Within i s h) (hi : i.reports = true) (ho : s.op = .none)
    (hx : s.interrupt = none) (a : Nat) : ¬ Accepted s.log a := fun ha => by
  rcases w.ledger.posted.holds w.ledger.answers w.ledger.numbered.taken ha with h | h |
    ⟨m, hm, rfl, h⟩
  · simp [hx] at h
  · simpa [ho] using w.sound.reported _ h
  · rcases w.ledger.posted.ahead m hm with h1 | ⟨op, rfl, -⟩
    · omega
    · simp [Input.reports, Input.goesOn] at hi

theorem Within.request (w : Within i s h) {x : Held} (hx : h = some x) {q q' : Request}
    (hb : brought s.log x.op = some (.begin x.op q)) (hq : x.request = some q') : q' = q := by
  have := (w.placed.asked x hx q' hq).1.symm.trans hb
  simpa using this

theorem Due.reports {x : Held} {q : Request} (d : s.Due i x q) : i.reports = true := by
  rcases d.2 with ⟨h, -⟩ | ⟨h, -⟩
  · cases i <;> simp [Input.ends] at h <;> rfl
  · exact Input.goesOn_reports h

theorem Due.reasoned {A : List Event → Prop} {x : Held} {q : Request} {r : Reply}
    (d : s.Due i x q) (hA : s.op = .none → A []) (hq : q.isWrite = false)
    (hn : Names s.log x.op r) (hc : r = .ok .completed → i.goesOn = false ∨
      s.failed = false ∧ s.stop = none ∧ s.interrupt = none ∧ x.request = none) :
    Reasoned A s.log x.op q r := by
  refine .inr ⟨hq, s.log, [], by simp, ?_, hn⟩
  rcases d.2 with ⟨-, h, -⟩ | ⟨hg, h1, -, h2, ⟨-, -, h3⟩ | ⟨h4, h3⟩⟩
  · exact .inl h
  · refine .inr ⟨h3.imp id fun h => ⟨h.1, fun hr => ?_⟩, h2, hA h1⟩
    rcases hc hr with h5 | ⟨h5, h6, h7, -⟩
    · simp [hg] at h5
    · simp [h5, h6, h7] at h
  · refine .inr ⟨.inr ⟨h3, fun hr => ?_⟩, h2, hA h1⟩
    rcases hc hr with h5 | ⟨-, -, -, h5⟩
    · simp [hg] at h5
    · simp [h4] at h5

theorem concludes_nil (t : Nat) : Concludes t [] := .inl (by simp)

/-- What is told of an operation whose end is decided now. -/
theorem Due.verdict {x : Held} {q : Request} {r : Reply} (d : s.Due i x q) (w : Within i s h)
    (k : Decides i s h) (hb : brought s.log x.op = some (.begin x.op q))
    (hj : s.Judges x.request r) (ht : r = .ok .completed → s.Through i x) :
    Verdict s.log x.op q r := by
  have hr := d.reports
  rcases hj with ⟨hf, rfl⟩ | ⟨hf, hj⟩
  · exact .inr (.inr (.inl ⟨rfl, w.failure hf⟩))
  have nf : ¬ Failed s.log := fun h => by
    rcases k.fallen h with h | h | h
    · cases i <;> simp [Input.fails, Input.reports, Input.goesOn] at h hr
    · simp [hf] at h
    · exact d.1 h
  refine .inr (.inr (.inr ⟨nf, ?_⟩))
  have now := d.reasoned (A := Concludes x.op) (r := r) fun _ => concludes_nil _
  have kind : x.request.any Request.isAside = false → q.isWrite = false := fun h => by
    rcases d.2 with ⟨-, -, h1, -⟩ | ⟨-, -, -, -, ⟨-, h1, -⟩ | ⟨h1, -⟩⟩
    · exact h1
    · exact h1
    · rw [h1] at h; cases q <;> simp [Request.isAside, Request.isWrite] at h ⊢
  have found : ∀ max, x.request = some (.dispatch max) → r = .ok .completed →
      (∃ max, q = .dispatch max) ∧ (∀ call, .effect (.startCall x.op call) ∉ s.log) ∧
        r = .ok .completed := fun max ha hr => by
    rcases d.2 with ⟨-, -, -, h1⟩ | ⟨-, -, -, -, ⟨h1, -, -⟩ | ⟨h1, h2⟩⟩
    · simp [h1] at ha
    · simp [h1] at ha
    · exact ⟨⟨max, Option.some.inj (h1.symm.trans ha)⟩, h2.2.1, hr⟩
  rcases hj with ⟨cause, hs, rfl, ha⟩ | ⟨ho, ha | ⟨⟨max, ha⟩, rfl⟩ | ⟨-, hs, hi, hop⟩⟩
  · exact .inl (now (kind ha) (.stop (w.placing.stop ▸ hs)) (by simp))
  · rcases d.2 with ⟨-, -, -, h1⟩ | ⟨-, -, -, -, ⟨h1, -, -⟩ | ⟨h1, h2⟩⟩
    · simp [h1] at ha
    · simp [h1] at ha
    · rw [h1] at ha
      exact .inl (.inl ⟨by simpa using ha, ho⟩)
  · exact .inr (found max ha rfl)
  · cases hq : q.isWrite
    · by_cases hx : (∃ max, x.request = some (.dispatch max)) ∧ r = .ok .completed
      · exact .inr (found _ hx.1.choose_spec hx.2)
      refine .inl (now hq (.own (w.placing.stop ▸ hs) (w.accepted_none hr hop hi) ho)
        fun h => ?_)
      cases ht h with
      | started h2 | context h2 => rw [h2]; exact .inl rfl
      | calls _ h2 => exact .inr ⟨hf, hs, hi, h2⟩
      | dispatch _ h2 => exact absurd ⟨⟨_, h2⟩, h⟩ hx
      | push _ h2 =>
        rcases d.2 with ⟨-, -, -, h1⟩ | ⟨-, -, -, -, ⟨h1, -, -⟩ | ⟨h1, -⟩⟩
        · simp [h1] at h2
        · simp [h1] at h2
        · cases h1.symm.trans h2; cases hq
    · exact .inl (.inl ⟨hq, ho⟩)

theorem Verdict.append {past es : List Event} {t : Nat} {q : Request} {r : Reply}
    (k : Verdict past t q r) (h : ∀ e ∈ es, e.isEffect ∧ e.isMute = true) :
    Verdict (past ++ es) t q r := by
  have he := fun e hm => (h e hm).1
  rcases k with h1 | h1 | ⟨h1, h2⟩ | ⟨h1, h2⟩
  · exact .inl ⟨h1.1, h1.2.imp (List.mem_append_left _) (List.mem_append_left _)⟩
  · refine .inr (.inl ⟨h1.1, h1.2.imp ?_ (List.mem_append_left _)⟩)
    rintro ⟨before, after, rfl, h2⟩
    exact ⟨before, after ++ es, by simp, fun e hm => (List.mem_append.mp hm).elim (h2 e) (he e)⟩
  · exact .inr (.inr (.inl ⟨h1, failed_append h2 es⟩))
  refine .inr (.inr (.inr ⟨by rwa [failed_effects he], ?_⟩))
  refine h2.imp (fun h2 => h2.append fun after h3 => ?_) fun ⟨h2, h3, h4⟩ =>
    ⟨h2, fun c hc => ?_, h4⟩
  · rcases h3 with h3 | h3
    · exact .inl fun e hm => (List.mem_append.mp hm).elim (h3 e) fun hm =>
        ⟨he e hm, Event.isMute.mute (h e hm).2 t⟩
    · exact .inr (h3.append fun e hm => Event.isMute.mute (h e hm).2 t)
  · refine h3 c ((List.mem_append.mp hc).resolve_right fun hc => ?_)
    have := (h _ hc).2; simp [Event.isMute] at this

/-- Beside records nothing waits for the journal, and nothing else is in flight. -/
theorem Within.recordAloft (w : Within i s h) (hr : ∀ u ∈ s.thens, u.isRecord = true) :
    RecordAloft s.log := fun es he => by
  obtain ⟨v, hv, hs⟩ := w.aloft es he
  have := hr v.next (by simp [thens, hv])
  cases hn : v.next <;> rw [hn] at this hs <;> simp [Then.isRecord] at this <;> exact hs

theorem Turns.came (tu : Turns s h) {t : Nat} (h1 : IsOperation s.log t) (h2 : s.Underway h t)
    (h3 : .effect (.run t) ∉ s.log) (h4 : ∀ c, .effect (.startCall t c) ∉ s.log) :
    TurnCame s.log t := by
  refine ⟨h3, h4, fun a ha r hr => ?_⟩
  rcases tu.order t h1 h2 a ha ⟨r, hr⟩ with h | ⟨h5, h6, -⟩
  · exact .inl h.1
  · have := hr.1.symm.trans h5.1
    exact .inr ⟨by simpa using this, h6⟩

/-- The calls of a dispatch in progress ended, or it started none. -/
theorem Within.dispatched (w : Within i s h) (tu : Turns s h) (tr : Tracked s h) {t max : Nat}
    (ho : s.op = .dispatch t max) (hd : s.dropped = false) (hc : s.calls = []) :
    (CallsEnded s.log t ∨ TurnCame s.log t) ∧ RecordAloft s.log := by
  refine ⟨?_, w.recordAloft (w.sound.records_only (w.sound.phase_of (by simp [ho]))
    (by simp [ho, ending]) hc)⟩
  by_cases hs : ∃ c, .effect (.startCall t c) ∈ s.log
  · exact .inl ⟨hs, fun c hm => by rw [tr.live, live_none hc] at hm; simp at hm⟩
  · have hu : s.op.ticket = some t := by simp [ho, Op.ticket]
    obtain ⟨q, hq⟩ := w.placed.op t hu
    have := (w.ledger.answers.owes (t := t) (by simp [owed, ho, hd])).1
    exact .inr (tu.came ⟨q, hq, this⟩ (.inl (.inr (.inl hu))) (w.ledger.ran.dispatch t max ho hd)
      fun c h => hs ⟨c, h⟩)

/-- Nothing shows that an operation began whose turn just comes. -/
theorem Within.came (w : Within i s none) (tu : Turns s none) (tu' : Turns s' h') {p : Pending}
    {rest : List Pending} (hp : s.pending = p :: rest) (hf : p.dropped = false)
    (ho : s.op = .none) (hl : s'.log = s.log) (hu : s'.Underway h' p.op) :
    TurnCame s.log p.op ∧ RecordAloft s.log := by
  have hm : p ∈ s.pending := by simp [hp]
  have hq : IsOperation s.log p.op := ⟨_, w.placed.pending p hm,
    (w.ledger.answers.owes (t := p.op) (by simp [owed, hp, hf])).1⟩
  have hn : ¬ s.Underway none p.op := fun h => by
    have := tu.ahead _ hq h _ (List.mem_map_of_mem hm); omega
  refine ⟨hl ▸ tu'.came (hl ▸ hq) hu (fun h => hn (.inr ⟨_, hl ▸ h, by simp [Event.Begins]⟩))
    fun c h => hn (.inr ⟨_, hl ▸ h, by simp [Event.Begins]⟩), w.recordAloft ?_⟩
  refine w.sound.records_only ?_ (by simp [ho, ending]) (w.sound.no_calls (by simp [ho]))
  have := w.sound.phase
  cases h : s.phase <;> rw [h] at this <;> simp only [InPhase] at this
  case running => exact .inl rfl
  case finishing => exact .inr rfl
  all_goals simp [this.1.pending] at hm

theorem Puts.reasoned {A : List Event → Prop} {t : Nat} {r : Reply} (u : s.Puts i h t r)
    (w : Within i s h) (k : Decides i s h)
    (more : i.goesOn = true → Turns s h ∧ Tracked s h)
    (hA : (∀ y, s.op ≠ .reporting y) → A []) :
    NoBegin (brought s.log) t ∨ AskedFor (brought s.log) t fun q => Reasoned A s.log t q r := by
  have held : ∀ x, h = some x → i.reports = true → NoBegin (brought s.log) x.op ∨
      AskedFor (brought s.log) x.op (s.Due i x) := fun x hx hr => by
    rcases k.held x hx with h | ⟨q, rfl⟩ | h | h
    · exact .inl h
    · simp [Input.reports, Input.goesOn] at hr
    · rcases h with rfl | rfl <;> cases hr
    · exact .inr h
  cases u with
  | own hx ht hr ho hc =>
    subst ht
    refine (held _ hx hr).imp id fun ⟨q, hq, d⟩ => ⟨q, hq, ?_⟩
    cases hw : q.isWrite
    · rcases hc with ⟨h1, h2, h3⟩ | hc
      · exact d.reasoned (fun _ => hA (by simp [ho])) hw
          (.own (w.placing.stop ▸ h1) (w.accepted_none hr ho h2) rfl) fun _ => .inl h3
      · obtain ⟨q', h1, h2⟩ := (Option.any_eq_true _ _).mp hc
        rw [w.request hx hq h1, hw] at h2; cases h2
    · exact .inl ⟨hw, rfl⟩
  | interrupt hx ht hr hs hc =>
    subst ht
    refine (held _ hx hr).imp id fun ⟨q, hq, d⟩ => ⟨q, hq, ?_⟩
    obtain ⟨a, ha⟩ : ∃ a, Accepted s.log a := by
      rcases hc with ⟨-, h1, -⟩ | ⟨y, h1⟩
      · obtain ⟨x, h1⟩ := Option.isSome_iff_exists.mp h1
        exact ⟨_, w.known.accepts w.ledger (.inl (by rw [h1]; rfl))⟩
      · exact ⟨y, w.known.accepts w.ledger (.inr (w.sound.reports h1))⟩
    refine d.reasoned (fun h => hA (by simp [h])) ?_ (.interrupt (w.placing.stop ▸ hs) (.inl ha))
      (by simp)
    rcases d.2 with ⟨-, -, h1, -⟩ | ⟨-, h2, -, -, ⟨-, h1, -⟩ | ⟨h1, -⟩⟩
    · exact h1
    · exact h1
    · rcases hc with ⟨-, -, h3⟩ | ⟨y, h3⟩
      · rw [h1] at h3; cases q <;> simp [Request.isAside, Request.isWrite] at h3 ⊢
      · rw [h2] at h3; cases h3
  | @stop max cause hg ho hc hd hs =>
    obtain ⟨q, h1, h2⟩ := k.op t (by simp [ho, Op.ticket]) (by simp [ho]) hd
    obtain ⟨tu, tr⟩ := more hg
    obtain ⟨h3, h4⟩ := w.dispatched tu tr ho hd hc
    exact .inr ⟨q, h1, .inr ⟨h2, s.log, [], by simp,
      .inr ⟨h3.imp id fun h => ⟨h, by simp⟩, h4, hA (by simp [ho])⟩,
      .stop (w.placing.stop ▸ hs)⟩⟩

theorem Answers.replied (k : Answers s h) {t : Nat} (ht : t ∈ replies s.log) :
    ∃ j, brought s.log t = some j := by
  have := k.all t
  rw [List.count_append] at this
  have := List.count_pos_iff.mpr ht
  exact brought_admitted (List.count_pos_iff.mp (by omega))

theorem Decides.log_act (k : Decides i s h) (w : Within i s h) (w' : Within i s' h')
    (hi : i ≠ .deliver → ∃ past rest, s.log = past ++ .input i :: rest ∧ ∀ e ∈ rest, e.isEffect)
    (a : Act i n m s h s' h') : ∀ past t r rest, s'.log = past ++ .effect (.reply t r) :: rest →
      NoBegin (brought past) t ∨ AskedFor (brought past) t fun q => Verdict past t q r := by
  obtain ⟨es, hl, hc⟩ := a.speaks w.placed
  intro past t r rest hs
  rw [hl] at hs
  rcases split_append hs with ⟨more, h1, -⟩ | ⟨mid, rfl, h1⟩
  · exact k.log past t r more h1
  have hr : .effect (.reply t r) ∈ es := h1 ▸ by simp
  have hc := hc.resolve_right (by
    rintro (⟨_, rfl, -⟩ | ⟨_, _, rfl, -⟩ | ⟨_, _, rfl, -⟩) <;> simp at hr)
  have hm : ∀ e ∈ mid, e.isEffect ∧ e.isMute = true := fun e he =>
    have := hc e (h1 ▸ List.mem_append_left _ he); ⟨this.1, this.2.1⟩
  have hf : s'.failed = true → Failed s.log := fun h => by
    have := w'.failure h
    rwa [hl, failed_effects fun e he => (hc e he).1] at this
  have hb : brought (s.log ++ mid) = brought s.log :=
    funext fun _ => brought_effects (fun e he => (hm e he).1) _
  rw [hb]
  have sp := (hc _ hr).2.2 t r rfl
  suffices NoBegin (brought s.log) t ∨ AskedFor (brought s.log) t fun q => Verdict s.log t q r from
    this.imp id fun ⟨q, h2, h3⟩ => ⟨q, h2, Verdict.append h3 hm⟩
  obtain ⟨j, hj⟩ : ∃ j, brought s.log t = some j := by
    obtain ⟨j, hj⟩ := w'.ledger.answers.replied (t := t) (by
      rw [hl, replies_append]
      exact List.mem_append_right _ (List.mem_filterMap.mpr ⟨_, hr, rfl⟩))
    exact ⟨j, by rwa [hl, brought_effects fun e he => (hc e he).1] at hj⟩
  by_cases hn : NoBegin (brought s.log) t
  · exact .inl hn
  obtain ⟨q, rfl⟩ : ∃ q, j = .begin t q := Classical.byContradiction fun h =>
    hn ⟨j, hj, fun q hq => h ⟨q, hq⟩⟩
  have logged : i ≠ .deliver → .input i ∈ s.log := fun h => by
    obtain ⟨_, _, h, -⟩ := hi h; rw [h]; simp
  rcases sp with h2 | ⟨h2, rfl⟩ | ⟨rfl, h2⟩ | ⟨x, hx, rfl, h2⟩ | ⟨rfl, v, hv, h2⟩
  · exact .inl h2
  · have h3 := logged (by simp)
    exact .inr ⟨q, hj, h2.elim (fun h => .inl ⟨h, .inr h3⟩) fun h => .inr (.inl ⟨h, .inr h3⟩)⟩
  · exact .inr ⟨q, hj, .inr (.inr (.inl ⟨rfl, hf h2⟩))⟩
  · refine .inr ⟨q, hj, ?_⟩
    rcases k.held x hx with h3 | ⟨q', rfl⟩ | h3 | ⟨q', h3, d⟩
    · exact absurd h3 hn
    · rcases h2 with h2 | ⟨-, h2, -⟩
      · obtain rfl : q' = q := by
          have := (w.placed.own x.op rfl).symm.trans hj
          simpa using this
        exact .inr (.inl ⟨h2.begun q' rfl, .inl (hi (by simp))⟩)
      · simp [Input.reports, Input.goesOn] at h2
    · rcases h2 with h2 | ⟨-, h2, -⟩
      · rcases h3 with rfl | rfl
        · exact .inl ⟨h2.dropped rfl, .inl (logged (by simp))⟩
        · exact .inl ⟨h2.dropped rfl, .inr (logged (by simp))⟩
      · rcases h3 with rfl | rfl <;> cases h2
    · obtain rfl : q' = q := by simpa using h3.symm.trans hj
      rcases h2 with h2 | ⟨rfl, h4, h5, h6, h7⟩
      · exact d.verdict w k hj (h2.judged (d.2.symm.imp (·.1) (·.1))) h2.through
      · obtain ⟨a, h7⟩ := Option.isSome_iff_exists.mp h7
        have hq : q'.isWrite = false := by
          rcases d.2 with ⟨-, -, h1, -⟩ | ⟨-, -, h1, -⟩
          · exact h1
          · rw [h7] at h1; cases h1
        have nf : ¬ Failed s.log := fun h => by
          rcases k.fallen h with h | h | h
          · cases i <;> simp [Input.fails, Input.reports, Input.goesOn] at h h4
          · simp [h5] at h
          · exact d.1 h
        exact .inr (.inr (.inr ⟨nf, .inl (d.reasoned (fun _ => concludes_nil _) hq
          (.interrupt (w.placing.stop ▸ h6)
            (.inr ((w.ledger.linked.held ⟨h6, h5⟩ x hx).1 a h7))) (by simp))⟩))
  · have nf : ¬ Failed s.log := fun h => by
      rcases k.fallen h with h | h | h
      · cases h
      · have := k.lost h v hv
        rw [this] at h2
        rcases h2 with (⟨⟨_, h2⟩, -⟩ | ⟨⟨_, h2⟩, -⟩) | ⟨h2, -⟩ <;> cases h2
      · have := w.sound.phase
        rw [h] at this
        simpa [thens, hv] using this.2.2.1
    have fin : ∀ {A : List Event → Prop}, (∀ l, A l → Concludes t l) →
        (AskedFor (brought s.log) t fun q => Reasoned A s.log t q r) →
        AskedFor (brought s.log) t fun q => Verdict s.log t q r := fun hA ⟨q, h3, h4⟩ =>
      ⟨q, h3, .inr (.inr (.inr ⟨nf, .inl (by
        have := h4.append (es := []) (B := Concludes t) fun l h => by
          rw [List.append_nil]; exact hA l h
        rwa [List.append_nil] at this)⟩))⟩
    rcases h2 with h2 | ⟨h2, rfl⟩
    · exact (k.writing v.next (by simp [hv]) t r h2).imp id (fin fun _ h => .inr h)
    · exact .inr (fin (fun _ h => h.elim) (k.sampled t (by simp [thens, hv, h2])))

end State
end Machine
