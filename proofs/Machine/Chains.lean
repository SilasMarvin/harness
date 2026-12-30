import Machine.Answers
import Machine.Asks

/-!
# A chain that runs was asked for, and has not ended
-/

namespace Machine

open History

theorem asked_append {log : List Event} {op : Nat} {request : Request} (more : List Event)
    (h : asked log op = some request) : asked (log ++ more) op = some request := by
  simp only [asked] at h ⊢
  simp [List.findSome?_append, h]

theorem asked_new {log : List Event} {op : Nat} {request : Request}
    (h : ∀ request, .input (.begin op request) ∉ log) :
    asked (log ++ [.input (.begin op request)]) op = some request := by
  have : asked log op = none := by
    simp only [asked, List.findSome?_eq_none_iff]
    intro e he
    split
    · rename_i other request
      split
      · rename_i ho; exact absurd (ho ▸ he) (h _)
      · rfl
    · rfl
  simp only [asked] at this ⊢
  simp [List.findSome?_append, this]

theorem Open.append {ask answer answer' : Event → Prop} {log more : List Event}
    (o : Open ask answer log) (h : ∀ e ∈ more, ¬ answer' e) (sub : ∀ e, answer' e → answer e) :
    Open ask answer' (log ++ more) := by
  obtain ⟨past, e, rest, rfl, h1, h2⟩ := o
  refine ⟨past, e, rest ++ more, by simp, h1, fun x hx => ?_⟩
  rcases List.mem_append.mp hx with hx | hx
  · exact fun ha => h2 x hx (sub x ha)
  · exact h x hx

/-- What was asked just now is open. -/
theorem Open.now {ask answer : Event → Prop} {log more : List Event} {e : Event} (he : e ∈ more)
    (ha : ask e) (h : ∀ e ∈ more, ¬ answer e) : Open ask answer (log ++ more) := by
  obtain ⟨a, b, rfl⟩ := List.append_of_mem he
  exact ⟨log ++ a, e, b, by simp, ha, fun x hx => h x (by simp [hx])⟩

theorem effect_ends {log : List Event} {op : Nat} {e : Event} (h : e.isEffect) :
    ¬ e.EndsChain log op := by
  cases e <;> simp_all [Event.isEffect, Event.EndsChain]

theorem ends_append {log more : List Event} {op : Nat} {request : Request} {e : Event}
    (h : asked log op = some request) : e.EndsChain (log ++ more) op ↔ e.EndsChain log op := by
  unfold Event.EndsChain
  rw [asked_append more h, h]

namespace State

variable {i : Input} {n m : Nat} {s s' : State} {h h' : Option Held}

/-- What the operations are that wait or run. -/
structure Kinds (s : State) (h : Option Held) : Prop where
  held : ∀ x, h = some x → ∀ r, x.request = some r → asked s.log x.op = some r
  pending : ∀ p ∈ s.pending, asked s.log p.op = some p.request
  context : ∀ op cut, s.op = .context op cut → asked s.log op = some .context
  call : ∀ op cut, s.op = .call op cut → asked s.log op = some .call ∨ asked s.log op = some .step
  samples : ∀ x ∈ s.samples, x.ended = false → asked s.log x.op = some .sample

theorem Kinds.act (k : Kinds s h) (a : Act i n m s h s' h') : Kinds s' h' := by
  obtain ⟨es, hl, -⟩ := a.returns
  have up : ∀ {op r}, asked s.log op = some r → asked s'.log op = some r := fun h =>
    hl ▸ asked_append es h
  have h1 : ∀ x, h = some x → ∀ r, x.request = some r → asked s'.log x.op = some r :=
    fun x a r b => up (k.held x a r b)
  have h2 : ∀ p ∈ s.pending, asked s'.log p.op = some p.request := fun p hp => up (k.pending p hp)
  have h3 : ∀ op cut, s.op = .context op cut → asked s'.log op = some .context :=
    fun op cut h => up (k.context op cut h)
  have h4 : ∀ op cut, s.op = .call op cut →
      asked s'.log op = some .call ∨ asked s'.log op = some .step :=
    fun op cut h => (k.call op cut h).imp up up
  have h5 : ∀ x ∈ s.samples, x.ended = false → asked s'.log x.op = some .sample :=
    fun x hx he => up (k.samples x hx he)
  clear up hl k
  refine ⟨?_, ?_, ?_, ?_, ?_⟩ <;> generalize s'.log = log at *
  · clear h3 h4 h5
    acts a
    case next p _ _ _ _ _ => intro x hx r hr; cases hx; cases hr; exact h2 p (by simp [*])
    case dropWaiting => intro x hx r hr; split at hx <;> cases hx; exact absurd hr (by simp)
    all_goals first
      | exact h1
      | (intro x hx; simp at hx; done)
      | (intro x hx r hr; cases hx; exact absurd hr (by simp))
  · clear h3 h4 h5
    acts a
    case ask => simpa [or_imp, forall_and] using ⟨h2, h1 _ rfl _ rfl⟩
    case returned =>
      intro p hp
      obtain ⟨q, hq, -, rfl⟩ := mem_dropAll hp
      exact h2 q hq
    case dropWaiting op _ _ _ =>
      intro p hp
      obtain ⟨p, hp', rfl⟩ := List.mem_map.mp (List.mem_filter.mp hp).1
      unfold Pending.drop
      split <;> exact h2 p hp'
    all_goals first
      | exact h2
      | (intro p hp; exact h2 p (by simp [*]))
  · clear h2 h4 h5
    acts a <;> grind
  · clear h2 h3 h5
    acts a <;> grind
  · clear h2 h3 h4
    acts a <;> grind

/-- The chain of the operation `op` runs. -/
def Chains (s : State) (op : Nat) : Prop :=
  (∃ cut, s.op = .context op cut) ∨ (∃ cut, s.op = .call op cut) ∨
    ∃ x ∈ s.samples, x.op = op ∧ x.ended = false

theorem _root_.Machine.Act.chains (a : Act i n m s h s' h') :
    ∃ es, s'.log = s.log ++ es ∧ (∀ e ∈ es, e.isEffect) ∧
      ∀ op, s'.Chains op → s.Chains op ∨ .effect (.run op) ∈ es := by
  obtain ⟨es, hl, he⟩ := a.returns
  refine ⟨es, hl, he, ?_⟩
  unfold Chains
  acts a
  all_goals first
    | (intro op h; exact .inl h)
    | (replace hl := List.append_cancel_left hl; subst hl; intro op; simp; grind)
    | (clear hl; grind)

theorem _root_.Machine.Acts.chains (a : Acts i n m s h s' h') :
    ∃ es, s'.log = s.log ++ es ∧ (∀ e ∈ es, e.isEffect) ∧
      ∀ op, s'.Chains op → s.Chains op ∨ .effect (.run op) ∈ es := by
  induction a with
  | refl => exact ⟨[], by simp, by simp, fun _ h => .inl h⟩
  | snoc _ a ih =>
    obtain ⟨es, h1, h2, h3⟩ := ih
    obtain ⟨es', h4, h5, h6⟩ := a.chains
    refine ⟨es ++ es', by simp [h4, h1], by grind, fun op h => ?_⟩
    rcases h6 op h with h | h
    · exact (h3 op h).imp id fun h => List.mem_append_left _ h
    · exact .inr (List.mem_append_right _ h)
  | weaken _ _ _ ih => exact ih

theorem take_acts (k : Good s) (fresh : ¬ s.Stale i) :
    ∃ n m, Acts i n m (s.arrive i) i.held ((s.arrive i).take i) none := by
  rcases k.walk fresh with ⟨-, a⟩ | ⟨u, h, n, m, a, -, -, hi, b⟩
  · exact ⟨_, _, a⟩
  · exact ⟨_, _, a.one.trans b⟩

/-! ### An ended chain runs no more -/

/-- No chain runs in a state whose operation is of another kind and that has no samples. -/
theorem chains_none (h1 : ∀ op cut, s.op ≠ .context op cut) (h2 : ∀ op cut, s.op ≠ .call op cut)
    (h3 : ∀ x ∈ s.samples, x.ended = true) (op : Nat) : ¬ s.Chains op := by
  rintro (⟨cut, h⟩ | ⟨cut, h⟩ | ⟨x, hx, -, he⟩)
  · exact h1 _ _ h
  · exact h2 _ _ h
  · simp [h3 x hx] at he

/-- An operation of another kind is no chain with this ticket. -/
theorem Kinds.not_chains (k : Kinds s h) {op : Nat}
    (h1 : asked s.log op = some .context → ∀ cut, s.op ≠ .context op cut)
    (h2 : asked s.log op = some .call ∨ asked s.log op = some .step → ∀ cut, s.op ≠ .call op cut)
    (h3 : asked s.log op = some .sample → ∀ x ∈ s.samples, x.op = op → x.ended = true) :
    ¬ s.Chains op := by
  rintro (⟨cut, h⟩ | ⟨cut, h⟩ | ⟨x, hx, rfl, he⟩)
  · exact h1 (k.context _ _ h) _ h
  · exact h2 (k.call _ _ h) _ h
  · simp [h3 (k.samples x hx he) x hx rfl] at he

theorem Sound.no_samples (k : Sound s) (h : s.op ≠ .none ∧ ∀ x, s.op ≠ .reporting x) :
    s.samples = [] := Classical.byContradiction fun hs => by
  rcases k.samples hs with ho | ⟨x, ho⟩
  · exact h.1 ho
  · exact h.2 x ho

theorem endChain_ends {op : Nat} {text : Bool} {next : State} (hs : s.samples = [])
    (h : ∀ op, ¬ next.Chains op) (x : Nat) : ¬ (s.endChain op text next).Chains x := by
  have ended : ∀ r, ¬ (s.endOp op r).Chains x := fun r =>
    chains_none (by simp [endOp]) (by simp [endOp]) (by simp [endOp, hs]) x
  unfold endChain
  split
  · exact ended _
  split
  · exact ended _
  split
  · rename_i hi
    obtain ⟨y, hy⟩ := Option.isSome_iff_exists.mp hi
    rw [report_some hy]
    exact chains_none (by simp) (by simp) (by simp [hs]) x
  · exact h x

theorem contextEnded_ends (k : Sound s) (w : Kinds s none) {op : Nat} {how : ContextEnd}
    (h : asked s.log op = some .context) : ¬ (s.contextEnded op how).Chains op := by
  have same : (∀ cut, s.op ≠ .context op cut) → ¬ s.Chains op := fun h1 =>
    w.not_chains (fun _ => h1) (by simp [h]) (by simp [h])
  unfold contextEnded
  split
  · rename_i running cut ho
    split
    · have hs := k.no_samples (by simp [ho])
      have ended : ∀ r x, ¬ (s.endOp op r).Chains x := fun r =>
        chains_none (by simp [endOp]) (by simp [endOp]) (by simp [endOp, hs])
      refine endChain_ends hs (fun x => ?_) op
      split
      · exact ended _ x
      · unfold checkpoint
        split
        · exact ended _ x
        · exact chains_none (by simp [writeLast, enqueue]) (by simp [writeLast, enqueue])
            (by simp [writeLast, enqueue, hs]) x
      · exact ended _ x
    · exact same (by simp [ho, *])
  · rename_i hn
    exact same fun cut => hn op cut

theorem sampleEnded_ends (w : Kinds s none) {op : Nat} {reply : Option Msg}
    (h : asked s.log op ≠ some .context) (hc : ∀ cut, s.op ≠ .call op cut)
    (hu : (s.samples.map (·.op)).Nodup) : ¬ (s.sampleEnded op reply).Chains op := by
  have ho : ∀ cut, s.op ≠ .context op cut := fun cut ho => h (w.context _ _ ho)
  unfold sampleEnded
  split
  · rename_i hn
    refine w.not_chains (fun _ => ho) (fun _ => hc) fun _ x hx hop => ?_
    simp only [isSampling, Bool.not_eq_true] at hn
    have : s.samples.find? (·.op = op) = some x := by
      obtain ⟨a, b, e⟩ := List.append_of_mem hx
      rw [e] at hu ⊢
      refine List.find?_eq_some_iff_append.mpr ⟨by simpa using hop, a, b, rfl, fun y hy => ?_⟩
      simp only [List.map_append, List.map_cons, List.nodup_append] at hu
      have := hu.2.2 y.op (List.mem_map_of_mem hy) x.op (by simp)
      simpa [← hop] using this
    simpa [this] using hn
  · have gone : ∀ t : State, (∀ cut, t.op ≠ .context op cut) → (∀ cut, t.op ≠ .call op cut) →
        (∀ x ∈ t.samples, x.op = op → x.ended = true) → ¬ t.Chains op := by
      rintro t h1 h2 h3 (⟨cut, h⟩ | ⟨cut, h⟩ | ⟨x, hx, hop, he⟩)
      · exact h1 _ h
      · exact h2 _ h
      · simp [h3 x hx hop] at he
    have key : ∀ t : State, t.op = s.op → (∀ x ∈ t.samples, x.op ≠ op) → ∀ by_ : Option Nat,
        ¬ (if t.failed then t.tell op (.error .journal)
          else match t.stop with
            | some cause => t.tell op (.error (.stopped cause))
            | none => match by_ with
              | some x => t.sampleInterrupted op x
              | none => match reply with
                | none => t.tell op (.error .failed)
                | some m => match St.new.next (.message m true) with
                  | .error rule => t.tell op (invalid rule)
                  | .ok _ =>
                    ({ t with samples := t.samples ++ [⟨op, false, none, true⟩] } : State).enqueue
                      [⟨.record, .given op⟩] (.sampled op)).Chains op := by
      intro t h1 h2 by_
      rw [← h1] at ho hc
      unfold sampleInterrupted
      repeat' split
      all_goals first
        | (obtain ⟨y, hy, -⟩ := Option.map_eq_some_iff.mp ‹t.interrupt.map (·.op) = some _›
           rw [report_some hy]
           exact gone _ (by simp) (by simp) fun x hx hop => absurd hop (h2 x hx))
        | exact gone _ ho hc fun x hx hop => absurd hop (h2 x hx)
        | exact gone _ ho hc (by simp only [enqueue]; grind)
    cases hf : (s.removeSample op).1 with
    | none =>
      rw [show s.removeSample op = (none, _) from Prod.ext hf rfl]
      refine gone _ ho hc fun x hx hop => ?_
      simp only [removeSample, List.mem_filter, decide_eq_true_eq] at hx
      exact absurd hop hx.2
    | some x =>
      rw [show s.removeSample op = (some x, _) from Prod.ext hf rfl]
      exact key { s with samples := s.samples.filter (·.op ≠ op) } rfl (by simp) x.by_

theorem modelEnded_ends (k : Sound s) (w : Kinds s none) (hu : (s.samples.map (·.op)).Nodup)
    {op : Nat} {reply : Option Msg} {text : Bool}
    (h : asked s.log op = some .call ∨ asked s.log op = some .step ∨
      asked s.log op = some .sample) :
    ¬ (s.modelEnded op reply text).Chains op := by
  have hn : asked s.log op ≠ some .context := by rcases h with h | h | h <;> simp [h]
  unfold modelEnded
  split
  · rename_i running cut ho
    split
    · have hs := k.no_samples (by simp [ho])
      have ended : ∀ r x, ¬ (s.endOp op r).Chains x := fun r =>
        chains_none (by simp [endOp]) (by simp [endOp]) (by simp [endOp, hs])
      refine endChain_ends hs (fun x => ?_) op
      unfold replied
      repeat' split
      all_goals first
        | exact ended _ x
        | exact chains_none (by simp [writeLast, enqueue]) (by simp [writeLast, enqueue])
            (by simp [writeLast, enqueue, hs]) x
    · exact sampleEnded_ends w hn (by simp [ho, *]) hu
  · rename_i hc
    exact sampleEnded_ends w hn (fun cut => hc op cut) hu

theorem owed_op {t : Nat} (h1 : t ∈ opOwed s.dropped s.op) (all : (s.owed none).count t ≤ 1) :
    t ∉ pendingOwed s.pending ∧ t ∉ s.waits.map Wait.op := by
  have h1 := List.count_pos_iff.mpr h1
  simp only [owed, List.count_append] at all
  exact ⟨fun h => by have := List.count_pos_iff.mpr h; omega,
    fun h => by have := List.count_pos_iff.mpr h; omega⟩

theorem wake_chains {op : Nat} : s.wakeIfNoneWaits.Chains op ↔ s.Chains op := by
  unfold wakeIfNoneWaits; split <;> rfl

theorem dropOp_ends (k : Sound s) {op : Nat} (all : (s.owed none).count op ≤ 1) :
    ¬ (s.dropOp op).Chains op := by
  by_cases hx : ∃ x ∈ s.samples, x.op = op
  · have ho : s.op = .none ∨ ∃ x, s.op = .reporting x := k.samples (by
      obtain ⟨x, hx, -⟩ := hx; exact List.ne_nil_of_mem hx)
    have h : (s.dropWaiting op) = (true, { s with samples := s.samples.filter (·.op ≠ op) }) := by
      have : s.samples.any (·.op = op) = true := by simpa using hx
      simp [dropWaiting, removeSample, found_isSome, this]
    simp only [dropOp, h, ite_true, wake_chains]
    rintro (⟨cut, h⟩ | ⟨cut, h⟩ | ⟨x, hx, hop, he⟩)
    · rcases ho with ho | ⟨_, ho⟩ <;> simp [tell, say, ho] at h
    · rcases ho with ho | ⟨_, ho⟩ <;> simp [tell, say, ho] at h
    · simp [tell, say] at hx; exact hx.2 hop
  have h1 : ∀ x ∈ s.samples, x.op ≠ op := by simpa using hx
  have chain : ∀ t : State, t.samples = s.samples → (∀ cut, t.op ≠ .context op cut) →
      (∀ cut, t.op ≠ .call op cut) → ¬ t.Chains op := by
    rintro t h2 h3 h4 (⟨cut, h⟩ | ⟨cut, h⟩ | ⟨x, hx, hop, -⟩)
    · exact h3 _ h
    · exact h4 _ h
    · exact h1 x (h2 ▸ hx) hop
  by_cases ht : op ∈ s.telling
  · obtain ⟨_, ho⟩ := k.telling (List.ne_nil_of_mem ht)
    have h : (s.dropWaiting op) = (true, { s with telling := St.without s.telling op }) := by
      have : s.samples.any (·.op = op) = false := by simpa using h1
      have hs : s.samples.filter (·.op ≠ op) = s.samples :=
        List.filter_eq_self.mpr (by simpa using h1)
      simp only [dropWaiting, removeSample, found_isSome, this, hs]
      simp [ht]
    simp only [dropOp, h, ite_true, wake_chains]
    exact chain _ rfl (by simp [tell, say, ho]) (by simp [tell, say, ho])
  have undropped : ∀ cut, s.op = .context op cut ∨ s.op = .call op cut → s.dropped = false :=
    fun cut ho => Bool.eq_false_iff.mpr fun h => by
      rcases k.dropped h with ⟨_, _, h⟩ | ⟨_, h⟩ <;> rcases ho with ho | ho <;> simp [ho] at h
  have running : ∀ cut, s.op = .context op cut ∨ s.op = .call op cut →
      (s.waits.any (·.op = op) || s.pending.any (fun p => p.op = op ∧ ¬ p.dropped)) = false := by
    intro cut ho
    have hd := undropped cut ho
    have := owed_op (t := op) (by rw [hd]; rcases ho with ho | ho <;> simp [ho]) all
    refine Bool.eq_false_iff.mpr fun h => ?_
    rcases Nat.add_pos_iff_pos_or_pos.mp ((count_waiting s op).mp h) with h | h
    · exact this.2 (List.count_pos_iff.mp h)
    · exact this.1 (List.count_pos_iff.mp h)
  simp only [dropOp, dropWaiting_eq h1 ht]
  split
  · rename_i hf
    rw [wake_chains]
    refine chain _ rfl (fun cut ho => ?_) (fun cut ho => ?_)
    · rw [running cut (.inl ho)] at hf; simp at hf
    · rw [running cut (.inr ho)] at hf; simp at hf
  split
  · rename_i hr
    have rested : ∀ cut, ¬ (s.op = .context op cut ∨ s.op = .call op cut) := fun cut ho => by
      have := k.unroused (by rcases ho with ho | ho <;> simp [ho, Op.ticket]) (undropped cut ho)
      simp [this] at hr
    rw [wake_chains]
    exact chain _ rfl (fun cut ho => rested cut (.inl ho)) fun cut ho => rested cut (.inr ho)
  · repeat' split
    all_goals first
      | (refine chain _ rfl ?_ ?_ <;> simp [endOp]; done)
      | (refine chain _ rfl ?_ ?_ <;> simp only [tell, say, abandon] <;> grind)
      | (rw [abortCalls_eq]
         refine chain _ rfl ?_ ?_ <;> simp only [tell, say] <;> grind)

theorem returned_ends (k : Sound s) (op : Nat) : ¬ s.returned.Chains op := by
  by_cases hp : s.phase = .running
  · rw [returned_eq k hp]
    have h1 : ∀ op cut, s.leave.op ≠ .context op cut := by
      unfold leave; cases s.op <;> simp
    have h2 : ∀ op cut, s.leave.op ≠ .call op cut := by
      unfold leave; cases s.op <;> simp
    repeat' split
    all_goals
      try rw [abortCalls_eq]
      exact chains_none h1 h2 (by simp [leave, forgetInterrupts, forgetInterrupt, say, sayAll]) op
  · rw [returned, ite_eq_left hp]
    have := k.phase
    have idle : s.Idle → ¬ s.Chains op := fun h =>
      chains_none (by simp [h.op]) (by simp [h.op]) (by simp [h.samples]) op
    cases h : s.phase <;> rw [h] at this <;> simp only [InPhase] at this
    case running => exact absurd h hp
    case finishing =>
      obtain ⟨-, -, -, hs, -, -, -, -, ho⟩ := this
      have : (∀ op cut, s.op ≠ .context op cut) ∧ ∀ op cut, s.op ≠ .call op cut := by
        rcases ho with ho | ⟨_, ho⟩ | ho
        · simp [ho]
        · simp [ho]
        · rcases k.dropped ho with ⟨_, _, h⟩ | ⟨_, h⟩ <;> simp [h]
      exact chains_none this.1 this.2 (by simp [hs]) op
    all_goals exact idle this.1

/-- An input that ends a chain leaves it ended. -/
theorem take_ends (k : Sound s) (w : Kinds s none) (all : ∀ t, (s.owed none).count t ≤ 1)
    {op : Nat} (h : (Event.input i).EndsChain s.log op) : ¬ (s.take i).Chains op := by
  have hu : (s.samples.map (·.op)).Nodup := List.nodup_iff_count.mpr fun t => by
    have := all t
    simp only [owed, List.count_append] at this
    change List.count t (s.samples.map Sample.op) ≤ 1
    omega
  cases i <;> simp only [Event.EndsChain] at h
  case drop => subst h; exact dropOp_ends k (all _)
  case contextEnded => obtain ⟨rfl, h⟩ := h; exact contextEnded_ends k w h
  case modelEnded => obtain ⟨rfl, h⟩ := h; exact modelEnded_ends k w hu h
  case returned => exact returned_ends k op

/-- What holds between two steps of the chains that run. -/
structure Chained (s : State) : Prop where
  kinds : Kinds s none
  dated : ∀ op request, .input (.begin op request) ∈ s.log → op ≤ s.ticket
  chains : ∀ op, s.Chains op → Open (· = .effect (.run op)) (·.EndsChain s.log op) s.log

theorem Chained.new (keepParked : Bool) : Chained (.new keepParked) := by
  refine ⟨by constructor <;> simp [State.new], by simp [State.new], ?_⟩
  exact fun op h => absurd h (chains_none (by simp [State.new]) (by simp [State.new])
    (by simp [State.new]) op)

theorem Chains.asked (w : Kinds s h) {op : Nat} (c : s.Chains op) :
    ∃ r, asked s.log op = some r := by
  rcases c with ⟨cut, h⟩ | ⟨cut, h⟩ | ⟨x, hx, rfl, he⟩
  · exact ⟨_, w.context _ _ h⟩
  · exact (w.call _ _ h).elim (⟨_, ·⟩) (⟨_, ·⟩)
  · exact ⟨_, w.samples x hx he⟩

theorem Kinds.arrive (k : Kinds s none)
    (dated : ∀ op request, .input (.begin op request) ∈ s.log → op ≤ s.ticket)
    (hs : ¬ s.Stale i) : Kinds (s.arrive i) i.held := by
  have up : ∀ {op r}, asked s.log op = some r → asked (s.arrive i).log op = some r :=
    fun h => asked_append _ h
  refine ⟨?_, fun p hp => up (k.pending p hp), fun op cut h => up (k.context op cut h),
    fun op cut h => (k.call op cut h).imp up up, fun x hx he => up (k.samples x hx he)⟩
  intro x hx r hr
  cases i <;> cases hx <;> cases hr
  rename_i op request
  exact asked_new fun request' h =>
    hs ⟨op, rfl, dated op request' h⟩

theorem Kinds.take (k : Kinds s none) (g : Good s) (c : i.Counted)
    (dated : ∀ op request, .input (.begin op request) ∈ s.log → op ≤ s.ticket)
    (hs : ¬ s.Stale i) : Kinds ((s.arrive i).take i) none := by
  have ka := k.arrive (i := i) dated hs
  refine g.take_ind (P := Kinds) c hs (fun _ => ka) ?_ fun _ _ p a => p.act a
  intro d w n m t h hi _ a _
  subst hi
  exact ka.act a

theorem Chained.step (k : Chained s) (a : Answers s none) (g : Good s) (c : i.Counted) :
    Chained (s.step i) := by
  have ha : Answers (s.step i) none := a.step g c
  have unique : ∀ {t : State}, Answers t none → ∀ x, (t.owed none).count x ≤ 1 := by
    intro t a x
    have h1 := a.all x
    have h2 := List.nodup_iff_count.mp (admitted_distinct t.log).1 x
    rw [List.count_append] at h1
    omega
  rcases step_eq s i with ⟨⟨op, ht, hop⟩, h⟩ | ⟨hs, h⟩ <;> rw [h]
  · have hl : (({ s with log := s.log ++ [.input i] } : State).say (.refused .usedTicket)).log =
        s.log ++ [.input i, .effect (.refused .usedTicket)] := by simp [say]
    have kk : Kinds (({ s with log := s.log ++ [.input i] } : State).say
        (.refused .usedTicket)) none := by
      refine ⟨by simp, ?_, ?_, ?_, ?_⟩ <;> rw [hl]
      · exact fun p hp => asked_append _ (k.kinds.pending p hp)
      · exact fun op cut h => asked_append _ (k.kinds.context op cut h)
      · exact fun op cut h => (k.kinds.call op cut h).imp (asked_append _) (asked_append _)
      · exact fun x hx he => asked_append _ (k.kinds.samples x hx he)
    refine ⟨kk, ?_, ?_⟩
    · intro op' request hm
      rw [hl] at hm
      simp only [List.mem_append, List.mem_cons, Event.input.injEq, reduceCtorEq, List.not_mem_nil,
        or_false] at hm
      rcases hm with hm | rfl
      · exact k.dated op' request hm
      · cases ht; exact hop
    · intro x hx
      rw [hl]
      have hx : s.Chains x := hx
      obtain ⟨r, hr⟩ := Chains.asked k.kinds hx
      refine (k.chains x hx).append (fun e he => ?_) fun e he => (ends_append hr).mp he
      have : e = .input i ∨ e = .effect (.refused .usedTicket) := by simpa using he
      rcases this with rfl | rfl
      · cases i <;> simp [Input.ticket] at ht <;> simp [Event.EndsChain]
      · exact effect_ends rfl
  · have kt := k.kinds.take g c k.dated hs
    have ks : Kinds ((s.arrive i).take i).settle none :=
      (g.take c hs).settle_held kt fun _ p a => p.act a
    obtain ⟨n1, m1, a1⟩ := take_acts g hs
    obtain ⟨es1, h1, e1, c1⟩ := a1.chains
    obtain ⟨es2, h2, e2, c2⟩ := (walk_settle (g.take c hs)).chains
    have hl : (((s.arrive i).take i).settle).log = s.log ++ .input i :: (es1 ++ es2) := by
      rw [h2, h1]; simp [State.arrive]
    refine ⟨ks, ?_, fun x hx => ?_⟩
    · intro op request hm
      have ht : (((s.arrive i).take i).settle).ticket = i.ticket.getD s.ticket := by
        have : ∀ {t u : State} {n m h h'}, Acts i n m t h u h' → u.ticket = t.ticket := by
          intro t u n m h h' a
          induction a with
          | refl => rfl
          | snoc _ a ih => exact a.ticket.trans ih
          | weaken _ _ _ ih => exact ih
        have h3 : ∀ {t u : State} {n m h h'}, Acts .deliver n m t h u h' → u.ticket = t.ticket := by
          intro t u n m h h' a
          induction a with
          | refl => rfl
          | snoc _ a ih => exact a.ticket.trans ih
          | weaken _ _ _ ih => exact ih
        exact (h3 (walk_settle (g.take c hs))).trans (this a1)
      rw [ht]
      rw [hl] at hm
      rcases List.mem_append.mp hm with hm | hm
      · have := k.dated op request hm
        cases h : i.ticket with
        | none => exact this
        | some op' =>
          have : ¬ op' ≤ s.ticket := fun hc => hs ⟨op', h, hc⟩
          simp only [Option.getD_some]; omega
      · rcases List.mem_cons.mp hm with hm | hm
        · cases hm; exact Nat.le_refl _
        · have : ∀ e ∈ es1 ++ es2, e.isEffect := by grind
          exact absurd (this _ hm) (by simp [Event.isEffect])
    · have effects : ∀ e ∈ es1 ++ es2, e.isEffect := by grind
      by_cases hr : .effect (.run x) ∈ es1 ++ es2
      · rw [hl, List.append_cons]
        exact Open.now hr rfl fun e he => effect_ends (effects e he)
      have hx1 := (c2 x hx).resolve_right fun h => hr (by simp [h])
      have hx2 : s.Chains x := (c1 x hx1).resolve_right fun h => hr (by simp [h])
      obtain ⟨r, hr⟩ := Chains.asked k.kinds hx2
      rw [hl]
      refine (k.chains x hx2).append (fun e he => ?_) fun e he => (ends_append hr).mp he
      rcases List.mem_cons.mp he with rfl | he
      · intro hend
        have ka := k.kinds.arrive (i := i) k.dated hs
        exact take_ends (g.sound.arrive _ _ : Sound (s.arrive i))
          ⟨by simp, ka.pending, ka.context, ka.call, ka.samples⟩ (fun t => unique a t)
          ((ends_append (more := [.input i]) hr).mpr ((ends_append hr).mp hend)) hx1
      · exact effect_ends (effects e he)

end State
end Machine
