import Machine.Chains
import Machine.Settled

/-!
# What the state waits for, the driver was asked for
-/

namespace Machine

open History

/-- What only an input answers stays open through effects. -/
theorem Open.effects {ask answer : Event → Prop} {log es : List Event} (o : Open ask answer log)
    (he : ∀ e ∈ es, e.isEffect) (h : ∀ e, answer e → e.isEffect = false) :
    Open ask answer (log ++ es) :=
  o.append (fun e hm ha => absurd (he e hm) (by simp [h e ha]))
    fun _ => id

theorem Open.mono {ask ask' answer : Event → Prop} {log : List Event} (o : Open ask answer log)
    (h : ∀ e, ask e → ask' e) : Open ask' answer log := by
  obtain ⟨past, e, rest, h1, h2, h3⟩ := o
  exact ⟨past, e, rest, h1, h e h2, h3⟩

namespace State

variable {i : Input} {n m : Nat} {s s' : State} {h h' : Option Held}

/-- What each action has from the state before it, or from `Q`, a sequence has too. -/
theorem _root_.Machine.Acts.back {W : State → Prop} {Q : Prop}
    (act : ∀ {n m : Nat} {t t' : State} {h h' : Option Held}, Act i n m t h t' h' → W t' →
      W t ∨ Q) (a : Acts i n m s h s' h') : W s' → W s ∨ Q := by
  induction a with
  | refl => exact .inl
  | snoc _ a ih => exact fun h => (act a h).elim ih .inr
  | weaken _ _ _ ih => exact ih

/-- And a step. -/
theorem step_back {W : State → Prop} {Q : Prop} (g : Good s) (c : i.Counted)
    (same : ∀ log ticket, W { s with log := log, ticket := ticket } → W s)
    (act : ∀ {n m : Nat} {t t' : State} {h h' : Option Held}, Act i n m t h t' h' → W t' →
      W t ∨ Q)
    (settling : ∀ {n m : Nat} {t t' : State} {h h' : Option Held}, Act .deliver n m t h t' h' →
      W t' → W t) (hw : W (s.step i)) : W s ∨ Q := by
  rcases step_eq s i with ⟨-, h⟩ | ⟨fresh, h⟩ <;> rw [h] at hw
  · exact .inl (same _ s.ticket hw)
  · obtain ⟨n, m, a⟩ := take_acts g fresh
    have h1 := ((walk_settle (g.take c fresh)).back (Q := False)
      (fun a h => .inl (settling a h)) hw).resolve_right id
    exact (a.back act h1).imp (same _ _) id

/-! ### Who waits -/

theorem waits_step (g : Good s) (c : i.Counted) {op : Nat}
    (h : ∃ w ∈ (s.step i).waits, w.op = op) :
    (∃ w ∈ s.waits, w.op = op) ∨ ∃ how, i = .receive op how := by
  refine step_back (W := fun t => ∃ w ∈ t.waits, w.op = op) g c (fun _ _ h => h) ?_ ?_ h
  · intro n m t t' h h' a
    acts a <;> grind
  · intro n m t t' h h' a
    acts a <;> grind

def Interrupted (s : State) (op : Nat) : Prop :=
  (∃ x, s.interrupt = some x ∧ x.op = op) ∨ ∃ x ∈ s.marks, x.interrupt.op = op

theorem interrupted_step (g : Good s) (c : i.Counted) {op : Nat} (h : (s.step i).Interrupted op) :
    s.Interrupted op ∨ i.Interrupts op := by
  refine step_back (W := (Interrupted · op)) g c (fun _ _ h => h) ?_ ?_ h
  · intro n m t t' h h' a
    unfold Interrupted Input.Interrupts
    acts a <;> grind
  · intro n m t t' h h' a
    unfold Interrupted
    acts a <;> grind

/-! ### The start -/

def Starting (s : State) (op : Nat) : Prop :=
  .spawned op ∈ s.thens ∨ .resumed op ∈ s.thens ∨ ∃ r, s.resume = some r ∧ r.op = op

theorem starting_step (g : Good s) (c : i.Counted) {op : Nat} (h : (s.step i).Starting op) :
    s.Starting op ∨ i.Starts op := by
  have key : ∀ {j : Input} {n m : Nat} {t t' : State} {h h' : Option Held}, Act j n m t h t' h' →
      t'.Starting op → t.Starting op ∨ j.Starts op := by
    intro j n m t t' h h' a
    unfold Starting Input.Starts
    acts a
    case resume hi _ _ _ hp =>
      have := planned_op hp
      grind
    all_goals grind
  exact step_back (W := (Starting · op)) g c (fun _ _ h => h) key
    (fun a h => (key a h).resolve_right id) h

/-- The log after a step, for what the step left as it was. -/
theorem Open.step {ask answer : Event → Prop} (o : Open ask answer s.log) (g : Good s)
    (c : i.Counted) (hi : ¬ answer (.input i)) (h : ∀ e, answer e → e.isEffect = false) :
    Open ask answer (s.step i).log := by
  obtain ⟨es, hl, he⟩ := step_log g c
  rw [hl]
  refine o.append (fun e hm ha => ?_) fun _ => id
  rcases List.mem_cons.mp hm with rfl | hm
  · exact hi ha
  · exact absurd (he e hm) (by simp [h e ha])

theorem input_step (g : Good s) (c : i.Counted) {e : Event} (h : e ∈ s.log ∨ e = .input i) :
    e ∈ (s.step i).log := by
  obtain ⟨es, hl, -⟩ := step_log g c
  rw [hl]
  rcases h with h | rfl <;> simp [*]

/-- The state after a step, by the input. -/
theorem step_fresh (h : i.ticket = none) : s.step i = ((s.arrive i).take i).settle := by
  rcases step_eq s i with ⟨⟨op, ht, -⟩, -⟩ | ⟨-, h⟩
  · simp [h] at ht
  · exact h

/-- The policy runs once the write of a start is durable. -/
theorem running_step (g : Good s) (c : i.Counted) (h : (s.step i).phase = .running) :
    s.phase = .running ∧ i ≠ .returned ∨ i = .written .durable ∧ ∃ op after next, s.writing =
      some ⟨after, next⟩ ∧ (next = .spawned op ∨ next = .resumed op) ∧
        ((s.arrive i).take i).log.getLast? = some (.effect (.reply op (.ok .completed))) := by
  have settling : ∀ {n m : Nat} {t t' : State} {h h' : Option Held}, Act .deliver n m t h t' h' →
      t'.phase = .running → t.phase = .running := by
    intro n m t t' h h' a
    acts a <;> simp_all
  by_cases hi : i = .written .durable
  · subst hi
    rw [step_fresh rfl] at h
    have fresh := s.fresh_of (i := .written .durable) rfl
    have h1 := ((walk_settle (g.take c fresh)).back (Q := False) (W := fun t => t.phase = .running)
      (fun a h => .inl (settling a h)) h).resolve_right id
    simp only [take, durable] at h1 ⊢
    cases hw : s.writing with
    | none =>
      have hw : (s.arrive (.written .durable)).writing = none := hw
      simp only [hw] at h1
      exact .inl ⟨h1, by simp⟩
    | some w =>
      have hw' : (s.arrive (.written .durable)).writing = some w := hw
      obtain ⟨after, next⟩ := w
      simp only [hw'] at h1 ⊢
      cases next
      case spawned op => exact .inr ⟨trivial, op, _, _, rfl, by simp, by simp [run, tell, say]⟩
      case resumed op => exact .inr ⟨trivial, op, _, _, rfl, by simp, by simp [run, tell, say]⟩
      case finished => simp [over, say] at h1
      all_goals
        refine .inl ⟨?_, by simp⟩
        simp only [endSample_eq, wroteForCall, forgetCalls, tellSome] at h1
        repeat' split at h1
        all_goals exact h1
  · by_cases hr : i = .returned
    · subst hr
      rw [step_fresh rfl] at h
      have fresh := s.fresh_of (i := .returned) rfl
      have h1 := ((walk_settle (g.take c fresh)).back (Q := False)
        (W := fun t => t.phase = .running) (fun a h => .inl (settling a h)) h).resolve_right id
      refine absurd h1 ?_
      by_cases hp : (s.arrive .returned).phase = .running
      · simp only [take]
        rw [returned_eq (s := s.arrive .returned) (g.sound.arrive _ _) hp]
        repeat' split
        all_goals simp [leave, forgetInterrupts, forgetInterrupt, say, sayAll, abortCalls_eq]
      · simpa only [take, returned, ite_eq_left hp] using hp
    · refine (step_back (W := fun t => t.phase = .running) (Q := False) g c (fun _ _ h => h) ?_
        settling h).elim (fun h => .inl ⟨h, hr⟩) False.elim
      intro n m t t' h h' a
      acts a <;> simp_all

/-! ### The end -/

/-- The agent ends, and its children have not closed. -/
def Leaving (s : State) : Prop := s.phase = .finishing ∧ s.childrenClosed = false

theorem leaving_step (g : Good s) (c : i.Counted) (h : (s.step i).Leaving) :
    s.Leaving ∧ i ≠ .childrenClosed ∨
      i = .returned ∧ ∃ cause,
        ((s.arrive i).take i).log.getLast? = some (.effect (.closeChildren cause)) := by
  have settling : ∀ {n m : Nat} {t t' : State} {h h' : Option Held}, Act .deliver n m t h t' h' →
      t'.Leaving → t.Leaving := by
    intro n m t t' h h' a
    unfold Leaving
    acts a <;> simp_all
  by_cases hr : i = .returned
  · subst hr
    by_cases hp : (s.arrive .returned).phase = .running
    · refine .inr ⟨rfl, ?_⟩
      simp only [take]
      rw [returned_eq (s := s.arrive .returned) (g.sound.arrive _ _) hp]
      exact ⟨_, by simp only [say, List.getLast?_concat]; rfl⟩
    · rw [step_fresh rfl] at h
      have fresh := s.fresh_of (i := .returned) rfl
      have h1 := ((walk_settle (g.take c fresh)).back (Q := False) (W := Leaving)
        (fun a h => .inl (settling a h)) h).resolve_right id
      simp only [take, returned, ite_eq_left hp] at h1
      exact .inl ⟨h1, by simp⟩
  · by_cases hc : i = .childrenClosed
    · subst hc
      rw [step_fresh rfl] at h
      have fresh := s.fresh_of (i := .childrenClosed) rfl
      have h1 := ((walk_settle (g.take c fresh)).back (Q := False) (W := Leaving)
        (fun a h => .inl (settling a h)) h).resolve_right id
      simp only [take] at h1
      split at h1
      · simp [Leaving] at h1
      · exact absurd h1.1 ‹_›
    · refine (step_back (W := Leaving) (Q := False) g c (fun _ _ h => h) ?_
        settling h).elim (fun h => .inl ⟨h, hc⟩) False.elim
      intro n m t t' h h' a
      unfold Leaving
      acts a <;> simp_all

/-! ### Recoveries -/

def Recovers (s : State) (call : Nat) : Prop := ∃ r, s.resume = some r ∧ call ∈ r.recovering

/-- The recovery of `call` was asked for and has not ended. -/
def Recovery (log : List Event) (call : Nat) : Prop := Open (· = .effect (.recover call))
  (fun e => e = .input (.recovered call) ∨ e = .effect .stopRecovery) log

theorem Recovery.act {call : Nat} (k : s.Recovers call → Recovery s.log call)
    (a : Act i n m s h s' h') : s'.Recovers call → Recovery s'.log call := by
  have key : ∃ es, s'.log = s.log ++ es ∧ (s'.Recovers call →
      (∀ e ∈ es, e.isEffect ∧ e ≠ .effect .stopRecovery) ∧
        (s.Recovers call ∨ .effect (.recover call) ∈ es)) := by
    unfold Recovers
    acts a
    case resume => exact ⟨_, rfl, by simp [Event.isEffect]; exact .inr⟩
    case recovered =>
      refine ⟨[], by simp, ?_⟩
      rintro ⟨r, hr, hc⟩
      cases hr
      exact ⟨by simp, .inl ⟨_, ‹_›, (List.mem_filter.mp hc).1⟩⟩
    all_goals first
      | (refine ⟨[], (List.append_nil _).symm, ?_⟩; grind)
      | (refine ⟨_, by (try simp only [List.append_assoc]); rfl, ?_⟩; grind [Event.isEffect])
  obtain ⟨es, hl, he⟩ := key
  intro h
  obtain ⟨he, h⟩ := he h
  have ha : ∀ e ∈ es, ¬ (e = .input (.recovered call) ∨ e = .effect .stopRecovery) := by
    rintro e hm (rfl | rfl)
    · exact absurd (he _ hm).1 (by simp [Event.isEffect])
    · exact (he _ hm).2 rfl
  rw [hl]
  rcases h with h | h
  · exact (k h).append ha fun _ => id
  · exact Open.now h rfl ha

theorem recovery_step (g : Good s) (c : i.Counted) {call : Nat}
    (k : s.Recovers call → Recovery s.log call) :
    (s.step i).Recovers call → Recovery (s.step i).log call := by
  by_cases hi : i = .recovered call
  · subst hi
    rw [step_fresh rfl]
    have fresh := s.fresh_of (i := .recovered call) rfl
    intro h
    have h1 := ((walk_settle (g.take c fresh)).back (Q := False)
      (W := (Recovers · call)) (fun a h => by
      refine .inl ?_
      revert h
      unfold Recovers
      acts a
      case recovered => rintro ⟨r, hr, hc⟩; cases hr; exact ⟨_, ‹_›, (List.mem_filter.mp hc).1⟩
      all_goals grind) h).resolve_right id
    obtain ⟨r, hr, hc⟩ := h1
    simp only [take, recovered] at hr
    split at hr
    · simp [*] at hr
    · cases hr; simp [St.without] at hc
  · refine g.step_ind (P := fun t => t.Recovers call → Recovery t.log call) c ?_ ?_
      fun _ _ p a => Recovery.act p a
    · intro ticket _ h
      exact (k h).append (by simp [hi]) fun _ => id
    · intro d w n m t h hd _ a _
      subst hd
      exact Recovery.act (s := s.arrive (.written d))
        (fun h => (k h).append (by simp) fun _ => id) a

/-! ### What the step leaves in the log and the queue -/

/-- An agent that is over said so, and a sample that ended waits for its record. -/
structure Said (s : State) : Prop where
  over : s.phase = .over → ∃ journaled, .effect (.over journaled) ∈ s.log
  samples : ∀ x ∈ s.samples, x.ended = true → .sampled x.op ∈ s.thens

theorem Said.act (k : Said s) (a : Act i n m s h s' h') : Said s' := by
  constructor
  · have h1 := k.over
    acts a <;> grind
  · have h1 := k.samples
    clear k
    acts a <;> grind

theorem Said.step (k : Said s) (g : Good s) (c : i.Counted) : Said (s.step i) := by
  have ka : ∀ ticket, Said { s with log := s.log ++ [.input i], ticket := ticket } := fun _ =>
    ⟨fun h => (k.over h).imp fun _ h => by simp [h], k.samples⟩
  refine g.step_ind c (fun ticket _ => ka ticket) ?_ fun _ _ p a => p.act a
  intro d w n m t h hd _ a _
  subst hd
  exact Said.act (s := s.arrive (.written d)) (ka _) a

theorem Said.new (keepParked : Bool) : Said (.new keepParked) := by
  constructor <;> simp [State.new]

/-! ### Nobody waits after the end of the work -/

/-- Once the agent is stopped or a write failed, or the agent ends, nobody waits for input and there
is no interrupt. -/
def Quieted (s : State) : Prop :=
  s.stop.isSome ∨ s.failed = true ∨ s.phase = .finishing ∨ s.phase = .closing ∨ s.phase = .over →
    s.waits = [] ∧ s.interrupt = none ∧ s.marks = []

theorem interruptible (h : s.canBeInterrupted = true) : ¬ (s.stop.isSome ∨ s.failed = true ∨
    s.phase = .finishing ∨ s.phase = .closing ∨ s.phase = .over) := by
  unfold canBeInterrupted at h
  cases hp : s.phase <;> simp_all

theorem Quieted.act (k : Quieted s) (d : Drained s) (q : Queued s) (hs : Sound s)
    (a : Act i n m s h s' h') (h1 : i.fails = false)
    (h2 : ∀ cause, i ≠ .stop cause) (h3 : i ≠ .returned) : Quieted s' := by
  have legal := fun {items next rest r} => d.legal (items := items) (next := next) (rest := rest)
    (r := r) q
  have last : ∀ after, s.writing = some ⟨after, .finished⟩ → s.waits = [] := fun after hw =>
    (hs.idle_of (t := .finished) (by simp [thens, hw]) (.inr rfl)).waits
  unfold Quieted at k ⊢
  acts a
  case refusedStart => rw [‹i = .written .refused›] at h1; simp [Input.fails] at h1
  case markHit hm _ _ _ _ => intro h; simp [(k h).2.2] at hm
  case finished => exact fun _ => ⟨last _ ‹_›, trivial, trivial⟩
  case lost.journal hj _ _ => rcases hj with hj | hj <;> simp [hj, Input.fails] at h1
  case spawnLost.journal hj _ _ => rcases hj with hj | hj <;> simp [hj, Input.fails] at h1
  case resumeLost.journal hj _ _ => rcases hj with hj | hj <;> simp [hj, Input.fails] at h1
  case finishLost.journal hj _ _ => rcases hj with hj | hj <;> simp [hj, Input.fails] at h1
  all_goals first
    | exact k
    | exact (legal ‹_› ‹_› ‹_›).elim
    | exact absurd ‹_› (h2 _)
    | exact absurd ‹_› h3
    | exact fun h => absurd h (interruptible ‹_›)
    | grind

/-- So it is if there is nobody at all. -/
theorem Quieted.empty (h1 : s.waits = []) (h2 : s.interrupt = none) (h3 : s.marks = []) :
    Quieted s := fun _ => ⟨h1, h2, h3⟩

theorem Quieted.loseRest : Quieted s.loseRest := by
  unfold State.loseRest
  simp only [endWaits_eq]
  split
  all_goals exact .empty rfl rfl rfl

theorem over_waits (k : Sound s) (h : s.phase = .over) : s.waits = [] := by
  have := k.phase
  rw [h] at this
  exact this.1.waits

theorem Quieted.failed (k : Quieted s) (refused : Bool) (hs : Sound (s.writeFailed refused)) :
    Quieted (s.writeFailed refused) := by
  have ended : ∀ (t : State) (j : Bool), Sound (t.over j) → Quieted (t.over j) := fun t j hs =>
    .empty (over_waits hs rfl) rfl rfl
  unfold writeFailed at hs ⊢
  split at hs
  · exact k
  · rename_i w hw
    simp only [hw]
    split at hs
    · exact ended _ _ hs
    · exact ended _ _ hs
    · unfold lose at hs ⊢
      split at hs
      · exact ended _ _ hs
      · exact ended _ _ hs
      · exact .loseRest
      · exact .loseRest

theorem Quieted.stopped (k : Quieted s) (cause : Cause) : Quieted (s.stopped cause) := by
  unfold State.stopped
  split
  · exact k
  · simp only [endWaits_eq]
    split
    all_goals exact .empty rfl rfl rfl

theorem Quieted.returned (k : Quieted s) (hs : Sound s) : Quieted s.returned := by
  by_cases hp : s.phase = .running
  · rw [returned_eq hs hp]
    repeat' split
    all_goals exact .empty (by first | rfl | (rw [abortCalls_eq]; rfl)) rfl rfl
  · rw [State.returned, ite_eq_left hp]
    exact k

theorem Quieted.step (k : Quieted s) (o : Ordered s) (g : Good s) (c : i.Counted) :
    Quieted (s.step i) := by
  have ka : Quieted (s.arrive i) := k
  have settled : ¬ s.Stale i → Quieted ((s.arrive i).take i) →
      Quieted ((s.arrive i).take i).settle := by
    intro fresh h
    refine ((g.take c fresh).settle_ind (P := fun t => Drained t ∧ Quieted t)
      ⟨o.drained.take g c fresh, h⟩
      fun g p a => ⟨p.1.act g.queued g.sound a rfl, p.2.act p.1 g.queued g.sound a rfl
        (by simp) (by simp)⟩).2
  rcases step_eq s i with ⟨-, h⟩ | ⟨fresh, h⟩ <;> rw [h]
  · exact k
  refine settled fresh ?_
  have gt := (g.take c fresh).sound
  by_cases h1 : i.fails = true
  · unfold Input.fails at h1
    split at h1 <;> simp only [Bool.false_eq_true] at h1
    · exact ka.failed false gt
    · exact ka.failed true gt
  by_cases h2 : ∃ cause, i = .stop cause
  · obtain ⟨cause, rfl⟩ := h2
    exact ka.stopped cause
  by_cases h3 : i = .returned
  · subst h3
    exact ka.returned (g.sound.arrive _ _)
  have h1 : i.fails = false := by simpa using h1
  have h2 : ∀ cause, i ≠ .stop cause := by simpa using h2
  refine (g.take_ind (P := fun t _ => Drained t ∧ Quieted t) c fresh (fun _ => ⟨o.drained, k⟩) ?_
    fun g _ p a => ⟨p.1.act g.queued g.sound a h1,
      p.2.act p.1 g.queued g.sound a h1 h2 h3⟩).2
  intro d w n m t h hd _ a _
  subst hd
  exact ⟨Drained.act (s := s.arrive (.written d)) o.drained (g.queued.arrive _ _)
    (g.sound.arrive _ _) a h1, Quieted.act (s := s.arrive (.written d)) k o.drained
    (g.queued.arrive _ _) (g.sound.arrive _ _) a h1 h2 h3⟩

theorem Quieted.new (keepParked : Bool) : Quieted (.new keepParked) := by
  simp [Quieted, State.new]

end State
end Machine
