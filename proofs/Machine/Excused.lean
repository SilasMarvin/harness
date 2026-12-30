import Machine.Placed
import Machine.Starts

/-!
# Why an accepted interrupt is not reported
-/

namespace Machine

open History

/-- The policy returned, or something ended the agent. -/
def Halted (log : List Event) : Prop :=
  .input .returned ∈ log ∨ recorded log ≠ none ∨ Failed log

theorem Halted.append {log : List Event} (k : Halted log) (es : List Event) :
    Halted (log ++ es) := by
  rcases k with k | k | ⟨items, how, ⟨past, rest, rfl, h⟩, hd⟩
  · exact .inl (List.mem_append_left _ k)
  · right; left
    rw [recorded_append]
    cases h : recorded log <;> simp_all
  · exact .inr (.inr ⟨items, how, ⟨past, rest ++ es, by simp, h⟩, hd⟩)

namespace State

variable {i j : Input} {n m : Nat} {s s' t u : State} {h h' : Option Held}

/-- The agent ends, or ended. -/
def Ends (s : State) : Prop := s.phase = .finishing ∨ s.phase = .closing ∨ s.phase = .over

/-- What the log says of how far the agent is. -/
structure Placing (i : Input) (s : State) : Prop where
  stop : s.stop = recorded s.log
  ends : s.Ends → Halted s.log
  returned : i = .returned → .input .returned ∈ s.log
  shut : .input .closeInbox ∈ s.log → s.inboxClosed = true ∨ i = .closeInbox
  early : s.phase = .new ∨ s.phase = .starting → ∀ op, .effect (.reply op (.ok .completed)) ∉ s.log

theorem _root_.Machine.Act.ends (a : Act i n m s h s' h') (g : Sound s) (he : s'.Ends) :
    s.Ends ∨ i = .returned ∨ s.stop.isSome ∨ s'.failed = true ∨
      (i.fails = true ∧ s.writing.isSome) := by
  have h1 := fun h => (g.finishing h).1
  simp only [thens] at h1
  unfold Ends at *
  acts a <;> try grind [Input.fails]

theorem _root_.Machine.Act.early (a : Act i n m s h s' h') (g : Sound s)
    (hp : s'.phase = .new ∨ s'.phase = .starting) :
    (s.phase = .new ∨ s.phase = .starting) ∧ ∀ op, .effect (.reply op (.ok .completed)) ∈ s'.log →
      .effect (.reply op (.ok .completed)) ∈ s.log := by
  have h1 : s.phase = .new ∨ s.phase = .starting → s.op = .none ∧ s.samples = [] ∧
      ∀ t ∈ s.thens, t.isStart = true := by
    have := g.phase
    rintro (h | h) <;> rw [h] at this
    · exact ⟨this.1.op, this.1.samples, by simp [this.2.1]⟩
    · refine ⟨this.1.op, this.1.samples, ?_⟩
      rcases this.2.2.2.2 with ⟨-, h1⟩ | ⟨-, t, h1, h2⟩
      · simp [h1]
      · simp [h1, h2]
  have h2 : ∀ w, s.writing = some w → s.phase = .new ∨ s.phase = .starting →
      w.next.isStart = true := fun w hw hp => (h1 hp).2.2 _ (by simp [thens, hw])
  replace h1 := fun hp => And.intro (h1 hp).1 (h1 hp).2.1
  acts a
  case tell ho => have := ho.completed; grind
  all_goals try grind [Then.isStart]

/-- An agent that ends had a reason to before. -/
theorem Placing.halts (k : Placing i s) (g : Sound s) (hd : s'.failed = true → Failed s.log)
    (hf : i.fails = true → s.writing.isSome → Failed s.log) (a : Act i n m s h s' h')
    (he : s'.Ends) : Halted s.log := by
  rcases a.ends g he with h | h | h | h | ⟨h1, h2⟩
  · exact k.ends h
  · exact .inl (k.returned h)
  · refine .inr (.inl ?_)
    rw [← k.stop]; rintro h'; simp [h'] at h
  · exact .inr (.inr (hd h))
  · exact .inr (.inr (hf h1 h2))

theorem Placing.act (k : Placing i s) (g : Sound s) (hd : s'.failed = true → Failed s.log)
    (hf : i.fails = true → s.writing.isSome → Failed s.log) (a : Act i n m s h s' h') :
    Placing i s' := by
  obtain ⟨es, hl, he⟩ := a.returns
  have hi : ∀ j, .input j ∈ s'.log → .input j ∈ s.log := fun j h => by
    rw [hl] at h
    refine (List.mem_append.mp h).resolve_right fun h => ?_
    simpa [Event.isEffect] using he _ h
  have stop : s'.stop = recorded s'.log := by
    rcases a.stopping with ⟨h1, es, h2, h3⟩ | ⟨c, -, -, h1, -, h2, h3⟩
    · rw [h1, h2, recorded_append, recorded_none fun e he => (h3 e he).2, Option.or_none]
      exact k.stop
    · rw [h2, h3, recorded_append, ← k.stop, h1]; rfl
  refine ⟨stop, fun h => hl ▸ (k.halts g hd hf a h).append es, fun h => ?_, fun h => ?_,
    fun h op hop => ?_⟩
  · rw [hl]; exact List.mem_append_left _ (k.returned h)
  · refine (k.shut (hi _ h)).imp (fun ho => ?_) id
    clear hi hl he stop h
    acts a <;> try grind
  · obtain ⟨h1, h2⟩ := a.early g h
    exact k.early h1 op (h2 op hop)

theorem Placing.arrive (k : Placing .deliver s) (i : Input) (ticket : Nat) :
    Placing i { s with log := s.log ++ [.input i], ticket := ticket } := by
  refine ⟨?_, fun h => (k.ends h).append _, fun h => by simp [h], fun h => ?_, fun h op ho => ?_⟩
  · rw [recorded_append, ← k.stop]; simp [recorded]
  · rcases List.mem_append.mp h with h | h
    · exact .inl ((k.shut h).resolve_right (by simp))
    · simp only [List.mem_singleton, Event.input.injEq] at h
      exact .inr h.symm
  · exact k.early h op (by simpa using ho)

theorem Placing.new (keepParked : Bool) : Placing .deliver (.new keepParked) := by
  constructor <;> simp [State.new, recorded, Ends]

theorem _root_.Machine.book_unanswered {log : List Event} (h : (book log).flight = none)
    (i : Input) : (book (log ++ [.input i])).flight = none := by
  rw [book_snoc]
  unfold Book.after
  split <;> first | rfl | exact h | simp_all

/-- What holds from one action to the next, with the ticket in hand. -/
structure Within (i : Input) (s : State) (h : Option Held) : Prop where
  sound : Sound s
  queued : Queued s
  apart : Apart s
  ledger : Ledger i s h
  placed : Placed (brought s.log) i s h
  placing : Placing i s
  known : Vouched s
  failure : s.failed = true → Failed s.log
  fails : i.fails = true → s.writing.isSome → Failed s.log
  idle : s.writing = none → (book s.log).flight = none
  drained : i.fails = false → Drained s
  quiet : (∃ op how, i = .receive op how) → Quieted s
  writes : EachWrite Orderly s.log
  aloft : Aloft s

theorem Within.act (k : Within i s h) (hi : i.isInterrupt = false) (g' : Fair s')
    (o : Disciplined s') (a : Act i n m s h s' h') : Within i s' h' := by
  obtain ⟨es, hl, he⟩ := a.returns
  have hd := o.failure
  have hd' : s'.failed = true → Failed s.log := fun h => by
    have := hd h; rwa [hl, failed_effects he] at this
  refine ⟨g'.sound, g'.queued, g'.apart, k.ledger.act k.sound k.apart hi a,
    k.placed.next k.sound hi a, k.placing.act k.sound hd' k.fails a,
    k.known.act k.ledger.answers k.ledger.posted k.ledger.numbered a hi, hd, fun h1 h2 => ?_,
    o.idle,
    fun h => (k.drained h).act k.queued k.sound a h, ?_, o.writes, o.known⟩
  · rw [hl, failed_effects he]
    refine k.fails h1 ?_
    cases hw : s.writing with
    | some _ => rfl
    | none => rw [a.writes hw (by rintro h; simp [h] at h2)] at h1; simp [Input.fails] at h1
  · rintro ⟨op, how, rfl⟩
    exact (k.quiet ⟨op, how, rfl⟩).act (k.drained rfl) k.queued k.sound a rfl (by simp) (by simp)

theorem _root_.Machine.failed_append {log : List Event} (k : Failed log) (es : List Event) :
    Failed (log ++ es) := by
  obtain ⟨items, how, ⟨past, rest, rfl, h⟩, hd⟩ := k
  exact ⟨items, how, ⟨past, rest ++ es, by simp, h⟩, hd⟩

/-- What holds between two steps. -/
structure Outside (s : State) : Prop where
  ledger : Ledger .deliver s none
  placed : Placed (brought s.log) .deliver s none
  placing : Placing .deliver s
  known : Vouched s
  ordered : Ordered s
  quieted : Quieted s

theorem Outside.new (keepParked : Bool) : Outside (.new keepParked) :=
  ⟨.new _, .new _, .new _, fun a h => by simp [State.new, thens] at h, .new _, .new _⟩

theorem Outside.arrive (k : Outside s) (g : Good s) (hs : ¬ s.Stale i)
    (hi : i.isInterrupt = false) : Within i (s.arrive i) i.held := by
  refine ⟨g.sound.arrive _ _, g.queued.arrive _ _, g.apart.arrive _ (Stale.grows hs),
    k.ledger.arrive g hs hi, k.placed.arrive k.ledger.posted hs, k.placing.arrive i _,
    fun a h => (k.known a h).input i,
    fun h => failed_append (k.ordered.disciplined.failure h) _, fun h1 h2 => ?_,
    fun hw => book_unanswered (k.ordered.disciplined.idle hw) i, fun _ => k.ordered.drained,
    fun _ => k.quieted, EachWrite.append k.ordered.disciplined.writes (by simp),
    k.ordered.disciplined.known.arrive i _⟩
  obtain ⟨w, hw⟩ := Option.isSome_iff_exists.mp h2
  obtain ⟨es, h3, -⟩ := k.ordered.disciplined.aloft w hw
  unfold Input.fails at h1
  split at h1 <;> simp only [Bool.false_eq_true] at h1
  · exact ⟨es, .failed, ⟨s.log, [], rfl, h3⟩, by simp⟩
  · exact ⟨es, .refused, ⟨s.log, [], rfl, h3⟩, by simp⟩

/-- Once the input has been taken, none is in the way. -/
theorem Within.turn (k : Within i s none) (o : Drained s) (p : Posted .deliver s none)
    (hc : .input .closeInbox ∈ s.log → s.inboxClosed = true) : Within .deliver s none :=
  ⟨k.sound, k.queued, k.apart, ⟨k.ledger.answers, k.ledger.numbered, p,
    { k.ledger.ran with brings := by simp [Input.ticket], held := by simp },
    { k.ledger.linked with held := by simp }, k.ledger.spread⟩, k.placed.input rfl,
    { k.placing with returned := by simp, shut := fun h => .inl (hc h) }, k.known, k.failure,
    by simp [Input.fails], k.idle, fun _ => o, by simp, k.writes, k.aloft⟩

theorem Within.outside (k : Within .deliver s none) (o : Ordered s) (q : Quieted s) :
    Outside s := ⟨k.ledger, k.placed, k.placing, k.known, o, q⟩

/-- To prove `P` of the state once an input is taken, prove that each action keeps it. -/
theorem Outside.take_ind {P : State → Option Held → Prop} (k : Outside s) (g : Good s)
    (c : i.Counted) (hs : ¬ s.Stale i) (hi : i.isInterrupt = false)
    (arrive : P (s.arrive i) i.held)
    (act : ∀ {n m : Nat} {t t' : State} {h h' : Option Held}, Within i t h → Within i t' h' →
      ((∀ d, i ≠ .written d) → Fair t) → P t h → Act i n m t h t' h' → P t' h') :
    Within i ((s.arrive i).take i) none ∧ P ((s.arrive i).take i) none := by
  have ka := k.arrive g hs hi
  have := g.take_ind (P := fun t h => Disciplined t ∧ Within i t h ∧ P t h) c hs
    (fun hw => ⟨k.ordered.disciplined.input i _ hw, ka, arrive⟩) ?_ ?_
  · exact this.2
  · intro d w n m t h hd hw a ht
    subst hd
    have hd := k.ordered.disciplined.answer g hw a ht
    have ha := ka.act hi (g.first c hs a ht) hd a
    exact ⟨hd, ha, act ka ha (fun h => (h d rfl).elim) arrive a⟩
  · intro n m t t' h h' g hw p a
    have hd := p.1.act p.2.1.drained g hw a
    have ha := p.2.1.act hi (g.act a) hd a
    exact ⟨hd, ha, act p.2.1 ha (fun _ => g) p.2.2 a⟩

/-- The same of the state after the step. -/
theorem Within.settle_ind {P : State → Option Held → Prop} (k : Within .deliver s none)
    (g : Good s) (o : Ordered s) (p : P s none)
    (act : ∀ {n m : Nat} {t t' : State} {h h' : Option Held}, Within .deliver t h →
      Within .deliver t' h' → P t h → Act .deliver n m t h t' h' → P t' h') :
    Within .deliver s.settle none ∧ P s.settle none := by
  refine (g.settle_held (P := fun t h => Disciplined t ∧ Within .deliver t h ∧ P t h)
    ⟨o.disciplined, k, p⟩ fun g p a => ?_).2
  have hd := p.1.act p.2.1.drained g (by simp) a
  have ha := p.2.1.act rfl (g.act a) hd a
  exact ⟨hd, ha, act p.2.1 ha p.2.2 a⟩

/-- An interrupt that comes stops nothing for good. -/
theorem Placing.meet (k : Placing .deliver s) (hi : i.isInterrupt = true)
    (a : Met i (s.arrive i) u) : Placing .deliver u ∧ u.failed = s.failed := by
  have ka := k.arrive i ((s.arrive i).ticket)
  have hr : i ≠ .closeInbox := by rintro rfl; cases hi
  have key : u.stop = s.stop ∧ u.phase = s.phase ∧ u.inboxClosed = s.inboxClosed ∧
      u.failed = s.failed ∧ ∃ es, u.log = (s.arrive i).log ++ es ∧ ∀ e ∈ es, e.isEffect ∧
        e.isStopped = false ∧ ∀ op, e ≠ .effect (.reply op (.ok .completed)) := by
    cases a with
    | told _ hr =>
      refine ⟨rfl, rfl, rfl, rfl, _, rfl, ?_⟩
      rcases hr with rfl | ⟨_, rfl⟩ | rfl <;> simp [Event.isEffect, Event.isStopped, invalid]
    | noted => exact ⟨rfl, rfl, rfl, rfl, [], by simp, by simp⟩
    | accepted =>
      simp only [abort, abortSamples, abortOp, abortCalls_eq, sayAll, List.append_assoc]
      refine ⟨rfl, rfl, rfl, rfl, _, rfl, ?_⟩
      grind [Event.isEffect, Event.isStopped]
  obtain ⟨h1, h2, h3, h4, es, hl, he⟩ := key
  refine ⟨⟨?_, fun h => ?_, by simp, fun h => ?_, fun h op ho => ?_⟩, h4⟩
  · rw [h1, hl, recorded_append, recorded_none fun e h => (he e h).2.1, Option.or_none]
    exact ka.stop
  · rw [hl]
    exact (ka.ends (by unfold Ends at *; rwa [h2] at h)).append es
  · rw [hl] at h
    rcases List.mem_append.mp h with h | h
    · exact .inl (h3.trans ((ka.shut h).resolve_right hr))
    · have := (he _ h).1; simp [Event.isEffect] at this
  · rw [hl] at ho
    rcases List.mem_append.mp ho with ho | ho
    · exact ka.early (h2 ▸ h) op ho
    · exact (he _ ho).2.2 op rfl

theorem Outside.take (k : Outside s) (g : Good s) (c : i.Counted) (hs : ¬ s.Stale i) :
    Within .deliver ((s.arrive i).take i) none := by
  have o := k.ordered.drained.take g c hs
  have p := k.ledger.posted.take k.ledger.answers g c hs
  by_cases hi : i.isInterrupt = true
  · have gt := (g.take c hs).toFair
    obtain ⟨h1, h2⟩ := k.placing.meet hi (take_met (s.arrive i) hi)
    refine ⟨gt.sound, gt.queued, gt.apart, k.ledger.take g c hs,
      k.placed.take k.ledger.posted g c hs, h1, k.known.take k.ledger g c hs, fun h => ?_,
      by simp [Input.fails], (k.ordered.take g c hs).disciplined.idle, fun _ => o, by simp,
      (k.ordered.take g c hs).disciplined.writes, (k.ordered.take g c hs).disciplined.known⟩
    obtain ⟨n, m, a⟩ := take_acts g hs
    obtain ⟨es, hl, -⟩ := a.returns
    rw [hl]
    exact failed_append (failed_append (k.ordered.disciplined.failure (h2 ▸ h)) _) es
  · simp only [Bool.not_eq_true] at hi
    have w := (k.take_ind (P := fun _ _ => True) g c hs hi trivial fun _ _ _ _ _ => trivial).1
    refine w.turn o p fun h => ?_
    rcases w.placing.shut h with h | rfl
    · exact h
    · simp only [State.take, closeInbox]
      split
      · assumption
      · simp [endWaits_eq]

theorem Outside.step (k : Outside s) (g : Good s) (c : i.Counted) : Outside (s.step i) := by
  have o := k.ordered.step g c
  have q := k.quieted.step k.ordered g c
  rcases step_eq s i with ⟨⟨op, ht, hop⟩, h⟩ | ⟨hs, h⟩
  · refine ⟨k.ledger.step g c, k.placed.step k.ledger.posted g c, ?_,
      k.known.step k.ledger g c, o, q⟩
    rw [h]
    have hr : i ≠ .closeInbox := by rintro rfl; simp [Input.ticket] at ht
    have ka := k.placing.arrive i s.ticket
    refine ⟨?_, fun h => (ka.ends h).append _, by simp, fun h => ?_, fun h op ho => ?_⟩
    · rw [State.say, recorded_append, ← ka.stop]; simp [recorded]
    · refine .inl ((ka.shut ?_).resolve_right hr)
      exact (List.mem_append.mp h).resolve_right (by simp)
    · exact ka.early h op ((List.mem_append.mp ho).resolve_right (by simp))
  · rw [h] at o q ⊢
    have od : Ordered ((s.arrive i).take i) := k.ordered.take g c hs
    exact ((k.take g c hs).settle_ind (P := fun _ _ => True) (g.take c hs) od trivial
      fun _ _ _ _ => trivial).1.outside o q

end State
end Machine
