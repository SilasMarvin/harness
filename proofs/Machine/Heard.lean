import Machine.Aborts
import Machine.Limit

/-!
# What runs is told to stop once, with the cause that is recorded
-/

namespace Machine

open History

/-- An event that tells something to stop is right to do so after `past`: that runs, and was not
told before. The cause is the one of the stop, if one is recorded. -/
def Event.Right (past : List Event) : Event → Prop
  | .effect (.abort op cause) => ChainRuns past op ∧ op ∉ aborted past ∧
      cause = (recorded past).getD .cancelled
  | .effect (.abortCall dispatch call cause) => (dispatch, call) ∈ running past ∧
      (dispatch, call) ∉ abortedCalls past ∧ cause = (recorded past).getD .cancelled
  | _ => True

def AllRight (log : List Event) : Prop := ∀ past e rest, log = past ++ e :: rest → e.Right past

theorem AllRight.append {log es : List Event} (k : AllRight log)
    (h : ∀ mid e rest, es = mid ++ e :: rest → e.Right (log ++ mid)) : AllRight (log ++ es) := by
  intro past e rest hl
  rcases State.split_append hl with ⟨more, h1, -⟩ | ⟨mid, rfl, h2⟩
  · exact k past e more h1
  · exact h mid e rest h2

/-- An event that tells something to stop. -/
def Event.tells : Event → Bool
  | .effect (.abort _ _) | .effect (.abortCall _ _ _) => true
  | _ => false

theorem right_other {past : List Event} {e : Event} (h : e.tells = false) : e.Right past := by
  unfold Event.tells at h
  split at h <;> simp_all [Event.Right]

theorem AllRight.other {log es : List Event} (k : AllRight log)
    (h : ∀ e ∈ es, e.tells = false) : AllRight (log ++ es) :=
  k.append fun _ e _ he => right_other (h e (by simp [he]))

theorem aborted_append (a b : List Event) : aborted (a ++ b) = aborted a ++ aborted b := by
  simp [aborted]

theorem abortedCalls_append (a b : List Event) :
    abortedCalls (a ++ b) = abortedCalls a ++ abortedCalls b := by simp [abortedCalls]

theorem aborted_other {es : List Event} (h : ∀ e ∈ es, e.tells = false) :
    aborted es = [] ∧ abortedCalls es = [] := by
  constructor <;>
  · simp only [aborted, abortedCalls, List.filterMap_eq_nil_iff]
    intro e he
    have := h e he
    unfold Event.tells at this
    split at this <;> simp_all

theorem idle_tells {e : Event} (h : e.idle = true) : e.tells = false := by
  unfold Event.idle at h
  unfold Event.tells
  split at h <;> simp_all

theorem idle_effect {e : Event} (h : e.idle = true) : e.isEffect = true ∧ e.isStart = false := by
  unfold Event.idle at h
  split at h <;> simp_all [Event.isEffect, Event.isStart]

/-- Effects ask for no operation, and end no chain. -/
theorem asked_effects {log es : List Event} (h : ∀ e ∈ es, e.isEffect = true) (op : Nat) :
    asked (log ++ es) op = asked log op := by
  have : asked es op = none := by
    simp only [asked, List.findSome?_eq_none_iff]
    intro e he
    have := h e he
    cases e <;> simp_all [Event.isEffect]
  unfold asked at this ⊢
  rw [List.findSome?_append, this, Option.or_none]

theorem ChainRuns.effects {log es : List Event} {op : Nat} (k : ChainRuns log op)
    (h : ∀ e ∈ es, e.isEffect = true) : ChainRuns (log ++ es) op := by
  refine Open.append k (fun e he => effect_ends (h e he)) fun e he => ?_
  unfold Event.EndsChain at he ⊢
  rwa [asked_effects h] at he

/-- Chains that run are told to stop one after the other. -/
theorem right_chains {log : List Event} {cause : Cause}
    (hc : cause = (recorded log).getD .cancelled) (ops : List Nat) (hd : ops.Nodup)
    (h : ∀ op ∈ ops, ChainRuns log op ∧ op ∉ aborted log) :
    ∀ mid e rest, ops.map (fun op => Event.effect (.abort op cause)) = mid ++ e :: rest →
      e.Right (log ++ mid) := by
  intro mid e rest hm
  obtain ⟨before, after, rfl, h1, h2⟩ := List.map_eq_append_iff.mp hm
  obtain ⟨op, more, rfl, rfl, -⟩ := List.map_eq_cons_iff.mp h2
  subst h1
  obtain ⟨h3, h4⟩ := h op (by simp)
  have he : ∀ e ∈ before.map (fun op => Event.effect (.abort op cause)), e.isEffect = true ∧
      e.isStopped = false := by simp [Event.isEffect, Event.isStopped]
  refine ⟨h3.effects fun e h => (he e h).1, ?_, ?_⟩
  · rw [aborted_append, List.mem_append, not_or]
    refine ⟨h4, fun hm => ?_⟩
    simp only [aborted, List.filterMap_map, Function.comp_def, List.filterMap_some] at hm
    exact (List.nodup_append.mp hd).2.2 op hm op (by simp) rfl
  · rw [recorded_append, recorded_none fun e h => (he e h).2, Option.or_none]
    exact hc

theorem right_calls {log : List Event} {cause : Cause}
    (hc : cause = (recorded log).getD .cancelled) (d : Nat) (ids : List Nat) (hd : ids.Nodup)
    (h : ∀ id ∈ ids, (d, id) ∈ running log ∧ (d, id) ∉ abortedCalls log) :
    ∀ mid e rest, ids.map (fun id => Event.effect (.abortCall d id cause)) = mid ++ e :: rest →
      e.Right (log ++ mid) := by
  intro mid e rest hm
  obtain ⟨before, after, rfl, h1, h2⟩ := List.map_eq_append_iff.mp hm
  obtain ⟨id, more, rfl, rfl, -⟩ := List.map_eq_cons_iff.mp h2
  subst h1
  obtain ⟨h3, h4⟩ := h id (by simp)
  have he : ∀ e ∈ before.map (fun id => Event.effect (.abortCall d id cause)),
      (e.isEffect = true ∧ e.isStart = false) ∧ e.isStopped = false := by
    simp [Event.isEffect, Event.isStart, Event.isStopped]
  refine ⟨by rw [running_effects fun e h => (he e h).1]; exact h3, ?_, ?_⟩
  · rw [abortedCalls_append, List.mem_append, not_or]
    refine ⟨h4, fun hm => ?_⟩
    simp only [abortedCalls, List.filterMap_map, Function.comp_def] at hm
    obtain ⟨id', hm, h5⟩ := List.mem_filterMap.mp hm
    cases h5
    exact (List.nodup_append.mp hd).2.2 _ hm _ (by simp) rfl
  · rw [recorded_append, recorded_none fun e h => (he e h).2, Option.or_none]
    exact hc

theorem running_started {log : List Event} : ∀ x ∈ running log, x.2 ∈ started x.1 log := by
  suffices ∀ l : List Event, ∀ x ∈ running l.reverse, x.2 ∈ started x.1 l.reverse by
    simpa using this log.reverse
  intro l
  induction l with
  | nil => simp [running]
  | cons e es ih =>
    intro x hx
    rw [List.reverse_cons, started_append, List.mem_append]
    rw [List.reverse_cons, running_append] at hx
    split at hx
    · rcases List.mem_append.mp hx with hx | hx
      · exact .inl (ih x hx)
      · cases List.mem_singleton.mp hx; exact .inr (by simp [started])
    · exact .inl (ih x (List.mem_filter.mp hx).1)
    · exact .inl (ih x hx)

theorem ChainRuns.ran {log : List Event} {op : Nat} (k : ChainRuns log op) :
    .effect (.run op) ∈ log := by
  obtain ⟨past, e, rest, rfl, rfl, -⟩ := k; simp

namespace State

variable {i : Input} {n m : Nat} {s t s' : State} {h h' : Option Held}

/-- An action tells nothing to stop that was told before, and none tells what an input that ends
the work told. -/
theorem _root_.Machine.Act.untold (a : Act i n m s h s' h') (w : Told s) (hi : i.halts = false) :
    ∃ es, s'.log = s.log ++ es ∧ ∀ e ∈ es, e.tells = false := by
  have h1 : ∀ cause, s.Halts cause → s.Halting := by
    rintro cause (h | ⟨-, h | h⟩)
    · exact .inl (by simp [h])
    · exact .inr (.inl h)
    · exact .inr (.inr (.inl h))
  have h2 : s.Halting → (match s.op with
      | .context op false | .call op false => [Event.effect (.abort op .cancelled)]
      | _ => []) = [] := fun h => by
    have := (w.chains h).op
    split
    · exact absurd ‹_› (this _).1
    · exact absurd ‹_› (this _).2
    · rfl
  have h3 : s.Halting → s.samples.filter (fun x => !x.cut && !x.ended) = [] := fun h =>
    List.filter_eq_nil_iff.mpr fun x hx => by
      have := (w.chains h).samples x hx
      cases hc : x.cut <;> cases he : x.ended <;> simp_all
  have h4 : s.Halting ∨ s.dropped = true → s.calls.filter (fun c => !c.cut && !c.ended) = [] :=
    fun h => List.filter_eq_nil_iff.mpr fun x hx => by
      have := w.calls h x hx
      cases hc : x.cut <;> cases he : x.ended <;> simp_all
  acts a
  case markHit hr _ _ _ _ _ => obtain ⟨_, rfl⟩ := hr; simp [Input.halts] at hi
  case interrupt => rcases ‹_ ∨ _› with ⟨h, -⟩ | ⟨_, h, -⟩ <;> simp [h, Input.halts] at hi
  case abortOp hc =>
    have := (w.chains (h1 _ hc)).op
    refine ⟨_, rfl, ?_⟩
    split
    · exact absurd ‹_› (this _).1
    · exact absurd ‹_› (this _).2
    · simp
  case abortSamples hc => exact ⟨[], by simp [h3 (h1 _ hc)], by simp⟩
  case abortCalls hc =>
    refine ⟨[], ?_, by simp⟩
    rw [h4 (hc.imp (h1 _) (·.2))]
    split <;> simp
  all_goals first
    | exact ⟨[], (List.append_nil _).symm, by simp⟩
    | (refine ⟨_, by (try simp only [List.append_assoc]); rfl, ?_⟩
       simp [Event.tells]; done)
    | (refine ⟨_, by (try simp only [List.append_assoc]); rfl, ?_⟩
       grind [Event.tells])

/-- What was told to stop so far, and what may still be told: none of it was. -/
structure Once (s : State) (h : Option Held) : Prop where
  right : AllRight s.log
  chains : ∀ op ∈ aborted s.log, .effect (.run op) ∈ s.log
  calls : ∀ x ∈ abortedCalls s.log, x.2 ∈ started x.1 s.log
  op : ∀ op, s.op = .context op false ∨ s.op = .call op false → op ∉ aborted s.log
  samples : ∀ x ∈ s.samples, x.ended = false → x.cut = false → x.op ∉ aborted s.log
  live : ∀ d max, s.op = .dispatch d max → ∀ c ∈ s.calls, c.ended = false → c.cut = false →
    (d, c.id) ∉ abortedCalls s.log
  /-- What ran is older than what is asked for, and is not what waits. -/
  dated : ∀ op, .effect (.run op) ∈ s.log → op ≤ s.ticket
  pending : ∀ p ∈ s.pending, .effect (.run p.op) ∉ s.log
  held : ∀ x, h = some x → x.request.isSome → .effect (.run x.op) ∉ s.log ∧ x.op ≤ s.ticket ∧
    ∀ p ∈ s.pending, p.op ≠ x.op

/-- A chain that an action starts was in hand. -/
theorem _root_.Machine.Act.runs (a : Act i n m s h s' h') {op : Nat}
    (hr : .effect (.run op) ∈ s'.log) : .effect (.run op) ∈ s.log ∨
      ∃ x, h = some x ∧ x.request.isSome ∧ x.op = op ∧ h' = none ∧ s'.pending = s.pending := by
  acts a <;> grind

/-- A call that goes on after an action and was not told to stop went on before, or starts. -/
theorem _root_.Machine.Act.goesOn (a : Act i n m s h s' h') (g : Sound s) {d max : Nat}
    (ho : s'.op = .dispatch d max) {c : Call} (hc : c ∈ s'.calls) (he : c.ended = false)
    (hu : c.cut = false) : (s.op = .dispatch d max ∧ ∃ b ∈ s.calls, b.id = c.id ∧
      b.ended = false ∧ b.cut = false) ∨ s'.log = s.log ++ [.effect (.startCall d c.id)] := by
  have nc : s.op = .none ∨ (∃ op, s.op = .writing op) → s.calls = [] := fun h =>
    g.no_calls (by rcases h with h | ⟨_, h⟩ <;> simp [h])
  acts a
  case startOne ho' _ _ _ _ =>
    rcases List.mem_append.mp hc with hc | hc
    · exact .inl ⟨ho, c, hc, rfl, he, hu⟩
    · cases List.mem_singleton.mp hc
      obtain ⟨rfl, -⟩ := by simpa using ho'.symm.trans ho
      exact .inr rfl
  case landedUnheard =>
    have := g.done _ _ _ (by rw [thens, ‹s.writing = _›]; simp; exact .inl ⟨rfl, rfl, rfl⟩)
    simp [nc (.inr ⟨_, this⟩)] at hc
  all_goals try (exact .inl ⟨ho, c, hc, rfl, he, hu⟩)
  all_goals try grind [mem_lessWrite]

theorem Once.act (k : Once s h) (w : Told s) (g : Sound s) (p : Apart s)
    (a : Act i n m s h s' h') (hi : i.halts = false)
    (hn : ∀ d, (started d s'.log).Nodup) : Once s' h' := by
  obtain ⟨es, hl, he⟩ := a.untold w hi
  have h1 : aborted s'.log = aborted s.log := by
    rw [hl, aborted_append, (aborted_other he).1, List.append_nil]
  have h2 : abortedCalls s'.log = abortedCalls s.log := by
    rw [hl, abortedCalls_append, (aborted_other he).2, List.append_nil]
  have fresh : ∀ x, h = some x → x.request.isSome → x.op ∉ aborted s.log := fun x hx hr hm =>
    (k.held x hx hr).1 (k.chains _ hm)
  have new : ∀ d id, s'.log = s.log ++ [.effect (.startCall d id)] →
      (d, id) ∉ abortedCalls s.log := by
    intro d id e hm
    have h3 := hn d
    rw [e, started_append] at h3
    exact (List.nodup_append.mp h3).2.2 id (k.calls _ hm) id (by simp [started]) rfl
  obtain ⟨d1, d2, d3⟩ := a.dates (B := fun op => .effect (.run op) ∈ s.log)
    (B' := fun op => .effect (.run op) ∈ s'.log) (fun _ => a.runs) p.pendingDistinct k.dated
      k.pending k.held fun q hq => (p.pending q hq).1
  have k1 := k.op
  have k2 := k.samples
  refine ⟨hl ▸ k.right.other he, ?_, ?_, ?_, ?_, ?_, d1, d2, d3⟩
  · rw [h1, hl]; exact fun op hm => List.mem_append_left _ (k.chains op hm)
  · rw [h2, hl]
    exact fun x hx => by rw [started_append]; exact List.mem_append_left _ (k.calls x hx)
  · rw [h1]; clear h1 h2 hl he hn k2 new
    acts a <;> grind
  · rw [h1]; clear h1 h2 hl he hn k1 new
    acts a <;> grind
  · intro d max ho c hc he' hu
    rw [h2]
    rcases a.goesOn g ho hc he' hu with ⟨ho, b, hb, h3, h4, h5⟩ | h
    · exact h3 ▸ k.live d max ho b hb h4 h5
    · exact new d c.id h

/-- What an input that ends the work may tell to stop does run, and the log says so. -/
structure Traced (s : State) : Prop where
  chains : ∀ op, s.Chains op → ChainRuns s.log op
  live : ∀ d max, s.op = .dispatch d max → ∀ c ∈ s.calls, c.ended = false →
    (d, c.id) ∈ running s.log
  alone : s.samples ≠ [] → Restful s
  samplesDistinct : (s.samples.map (·.op)).Nodup
  callsDistinct : (s.calls.map (·.id)).Nodup

theorem Fades.chains (f : Fades s t) {op : Nat} (h : t.Chains op) : s.Chains op := by
  unfold Chains at h ⊢
  rcases h with ⟨cut, h⟩ | ⟨cut, h⟩ | ⟨x, hx, h⟩
  · rcases f.op with h' | h'
    · exact .inl ⟨cut, h' ▸ h⟩
    · exact absurd h (h'.1 _ _).1
  · rcases f.op with h' | h'
    · exact .inr (.inl ⟨cut, h' ▸ h⟩)
    · exact absurd h (h'.1 _ _).2
  · exact .inr (.inr ⟨x, f.samples.subset hx, h⟩)

theorem Fades.live (f : Fades s t) {d max : Nat} (ho : t.op = .dispatch d max) {c : Call}
    (hc : c ∈ t.calls) : s.op = .dispatch d max := by
  rcases f.op with h' | h'
  · exact h' ▸ ho
  · simp [h'.2 d max ho] at hc

theorem Traced.fades (k : Traced s) (f : Fades s t) : Traced t := by
  obtain ⟨es, hl, he⟩ := f.log
  refine ⟨fun op h => ?_, fun d max ho c hc h1 => ?_, fun hs => ?_,
    (f.samples.map _).nodup k.samplesDistinct, ?_⟩
  · rw [hl]; exact (k.chains op (f.chains h)).effects fun e h => (idle_effect (he e h)).1
  · rw [hl, running_effects fun e h => idle_effect (he e h)]
    obtain ⟨b, hb, h2, -, h3⟩ := f.call hc
    exact h2 ▸ k.live d max (f.live ho hc) b hb (h3.trans h1)
  · rcases f.op with h | h
    · have hr := k.alone fun h => hs (List.sublist_nil.mp (h ▸ f.samples))
      refine ⟨fun op cut => h ▸ hr.1 op cut, fun op max ho => ?_⟩
      have hc := hr.2 op max (h ▸ ho)
      have := f.calls
      rw [hc] at this
      simpa using this
    · exact h
  · have h := f.calls.map Prod.fst
    simp only [List.map_map] at h
    exact h.nodup k.callsDistinct

theorem Once.fades (k : Once s none) (f : Fades s t) : Once t none := by
  obtain ⟨es, hl, he⟩ := f.log
  have h1 : aborted t.log = aborted s.log := by
    rw [hl, aborted_append, (aborted_other fun e h => idle_tells (he e h)).1, List.append_nil]
  have h2 : abortedCalls t.log = abortedCalls s.log := by
    rw [hl, abortedCalls_append, (aborted_other fun e h => idle_tells (he e h)).2,
      List.append_nil]
  have h3 : ∀ op, .effect (.run op) ∈ t.log → .effect (.run op) ∈ s.log := fun op h => by
    rw [hl] at h
    exact (List.mem_append.mp h).resolve_right fun h => by simpa [Event.idle] using he _ h
  refine ⟨hl ▸ k.right.other fun e h => idle_tells (he e h), ?_, ?_, ?_, ?_, ?_, ?_, ?_, by simp⟩
  · rw [h1, hl]; exact fun op hm => List.mem_append_left _ (k.chains op hm)
  · rw [h2, hl]
    exact fun x hx => by rw [started_append]; exact List.mem_append_left _ (k.calls x hx)
  · rw [h1]
    rcases f.op with h | h
    · rw [h]; exact k.op
    · rintro op (h' | h')
      · exact absurd h' (h.1 op _).1
      · exact absurd h' (h.1 op _).2
  · rw [h1]; exact fun x hx => k.samples x (f.samples.subset hx)
  · intro d max ho c hc h4 h5
    obtain ⟨b, hb, h6, h7, h8⟩ := f.call hc
    rw [h2, ← h6]
    exact k.live d max (f.live ho hc) b hb (h8.trans h4) (h7.trans h5)
  · exact fun op h => f.ticket ▸ k.dated op (h3 op h)
  · intro p hp h
    obtain ⟨q, hq, h4⟩ := f.pending p hp
    exact k.pending q hq (h4 ▸ h3 _ h)

/-- What `abort` adds to the log: that of the chains, or that of the calls. -/
theorem abort_log (k : Traced s) (cause : Cause) :
    (∃ ops : List Nat, (s.abort cause).log =
      s.log ++ ops.map (fun op => Event.effect (.abort op cause)) ∧
      ops.Nodup ∧ ∀ op ∈ ops, (s.op = .context op false ∨ s.op = .call op false) ∨
        ∃ x ∈ s.samples, x.op = op ∧ x.ended = false ∧ x.cut = false) ∨
    ∃ d max, ∃ ids : List Nat, s.op = .dispatch d max ∧ (s.abort cause).log =
      s.log ++ ids.map (fun id => Event.effect (.abortCall d id cause)) ∧ ids.Nodup ∧
        ∀ id ∈ ids, ∃ c ∈ s.calls, c.id = id ∧ c.ended = false ∧ c.cut = false := by
  have samples : (s.samples.filter fun x => !x.cut && !x.ended).map (fun x =>
      Event.effect (.abort x.op cause)) = ((s.samples.filter fun x => !x.cut && !x.ended).map
        (·.op)).map fun op => Event.effect (.abort op cause) := by simp
  have distinct : ((s.samples.filter fun x => !x.cut && !x.ended).map (·.op)).Nodup :=
    (List.filter_sublist.map _).nodup k.samplesDistinct
  have mem : ∀ op ∈ (s.samples.filter fun x => !x.cut && !x.ended).map (·.op),
      ∃ x ∈ s.samples, x.op = op ∧ x.ended = false ∧ x.cut = false := by
    intro op h
    obtain ⟨x, hx, rfl⟩ := List.mem_map.mp h
    have := List.mem_filter.mp hx
    exact ⟨x, this.1, rfl, by simp_all⟩
  have none : ¬ Restful s → s.samples = [] := fun h => Classical.byContradiction fun h' =>
    h (k.alone h')
  have rest : (∀ op, s.op ≠ .context op false ∧ s.op ≠ .call op false) →
      (∀ op max, s.op = .dispatch op max → s.calls = []) → ∃ ops : List Nat, (s.abort cause).log =
        s.log ++ ops.map (fun op => Event.effect (.abort op cause)) ∧ ops.Nodup ∧ ∀ op ∈ ops,
          (s.op = .context op false ∨ s.op = .call op false) ∨
            ∃ x ∈ s.samples, x.op = op ∧ x.ended = false ∧ x.cut = false := by
    intro h1 h2
    refine ⟨_, ?_, distinct, fun op h => .inr (mem op h)⟩
    simp only [abort, abortCalls_eq, abortSamples, abortOp, sayAll]
    cases ho : s.op <;> (try cases ‹Bool›) <;> simp_all
  have one : ∀ op, s.op = .context op false ∨ s.op = .call op false → ∃ ops : List Nat,
      (s.abort cause).log = s.log ++ ops.map (fun op => Event.effect (.abort op cause)) ∧
        ops.Nodup ∧ ∀ op ∈ ops, (s.op = .context op false ∨ s.op = .call op false) ∨
          ∃ x ∈ s.samples, x.op = op ∧ x.ended = false ∧ x.cut = false := by
    intro op ho
    have hs := none fun h => by rcases ho with ho | ho <;> simp [Restful, ho] at h
    refine ⟨[op], ?_, by simp, by simpa using .inl ho⟩
    simp only [abort, abortCalls_eq, abortSamples, abortOp, sayAll]
    rcases ho with ho | ho <;> simp [ho, hs]
  cases ho : s.op with
  | dispatch d max =>
    by_cases hs : s.samples = []
    · right
      refine ⟨d, max, (s.calls.filter fun c => !c.cut && !c.ended).map (·.id), rfl, ?_,
        (List.filter_sublist.map _).nodup k.callsDistinct, fun id h => ?_⟩
      · rw [abort_calls ho hs, abortCalls_eq, ho]; simp
      · obtain ⟨c, hc, rfl⟩ := List.mem_map.mp h
        have := List.mem_filter.mp hc
        exact ⟨c, this.1, rfl, by simp_all⟩
    · left; rw [← ho]; exact rest (by simp [ho]) (k.alone hs).2
  | context op cut =>
    left; rw [← ho]
    cases cut
    · exact one op (.inl ho)
    · exact rest (by simp [ho]) (by simp [ho])
  | call op cut =>
    left; rw [← ho]
    cases cut
    · exact one op (.inr ho)
    · exact rest (by simp [ho]) (by simp [ho])
  | none => left; rw [← ho]; exact rest (by simp [ho]) (by simp [ho])
  | writing op => left; rw [← ho]; exact rest (by simp [ho]) (by simp [ho])
  | reporting op => left; rw [← ho]; exact rest (by simp [ho]) (by simp [ho])

theorem abort_same_calls (cause : Cause) :
    (s.abort cause).calls.map (fun c => (c.id, c.ended)) = s.calls.map (fun c => (c.id, c.ended)) ∧
      (s.abort cause).samples.map (fun x => (x.op, x.ended)) =
        s.samples.map (fun x => (x.op, x.ended)) := by
  simp only [abort, abortCalls_eq, abortSamples, abortOp, sayAll]
  constructor
  · cases s.op <;> simp
  · rw [List.map_map]
    refine List.map_congr_left fun x _ => ?_
    simp only [Function.comp]
    split <;> rfl

theorem abort_op (cause : Cause) :
    (∀ op, (s.abort cause).op ≠ .context op false ∧ (s.abort cause).op ≠ .call op false) ∧
      (∀ op cut, (s.abort cause).op = .context op cut → ∃ cut, s.op = .context op cut) ∧
      (∀ op cut, (s.abort cause).op = .call op cut → ∃ cut, s.op = .call op cut) ∧
      ∀ op max, (s.abort cause).op = .dispatch op max ↔ s.op = .dispatch op max := by
  simp only [abort, abortCalls_eq, abortSamples, abortOp, sayAll]
  cases s.op <;> simp

theorem abort_effects (cause : Cause) : ∃ es, (s.abort cause).log = s.log ++ es ∧
    ∀ e ∈ es, (e.isEffect = true ∧ e.isStart = false) ∧ ∀ op, e ≠ .effect (.run op) := by
  simp only [abort, abortCalls_eq, abortSamples, abortOp, sayAll, List.append_assoc]
  refine ⟨_, rfl, ?_⟩
  cases s.op <;> (try cases ‹Bool›) <;> simp [Event.isEffect, Event.isStart]
  grind

theorem abort_rest (cause : Cause) : (s.abort cause).pending = s.pending ∧
    (s.abort cause).ticket = s.ticket := by
  simp only [abort, abortCalls_eq, abortSamples, abortOp, sayAll, and_self]

theorem Traced.abort (k : Traced s) (cause : Cause) : Traced (s.abort cause) := by
  obtain ⟨es, hl, he⟩ := abort_effects (s := s) cause
  obtain ⟨h1, h2⟩ := abort_same_calls (s := s) cause
  obtain ⟨-, h3, h4, h5⟩ := abort_op (s := s) cause
  have calls : ∀ c ∈ (s.abort cause).calls, ∃ b ∈ s.calls, b.id = c.id ∧ b.ended = c.ended := by
    intro c hc
    have := List.mem_map_of_mem (f := fun c : Call => (c.id, c.ended)) hc
    rw [h1] at this
    simpa using this
  refine ⟨fun op h => ?_, fun d max ho c hc he' => ?_, fun hs => ?_, ?_, ?_⟩
  · rw [hl]
    refine (k.chains op ?_).effects fun e h => (he e h).1.1
    rcases h with ⟨cut, h⟩ | ⟨cut, h⟩ | ⟨x, hx, h⟩
    · exact .inl (h3 _ _ h)
    · exact .inr (.inl (h4 _ _ h))
    · have := List.mem_map_of_mem (f := fun x : Sample => (x.op, x.ended)) hx
      rw [h2] at this
      obtain ⟨y, hy, h'⟩ := List.mem_map.mp this
      simp only [Prod.mk.injEq] at h'
      exact .inr (.inr ⟨y, hy, h'.1.trans h.1, h'.2.trans h.2⟩)
  · rw [hl, running_effects fun e h => (he e h).1]
    obtain ⟨b, hb, h6, h7⟩ := calls c hc
    exact h6 ▸ k.live d max ((h5 _ _).mp ho) b hb (h7.trans he')
  · have hr := k.alone fun h => hs (by rw [h] at h2; simpa using h2)
    refine ⟨fun op cut => ⟨fun h => ?_, fun h => ?_⟩, fun op max ho => ?_⟩
    · obtain ⟨_, h⟩ := h3 _ _ h; exact (hr.1 _ _).1 h
    · obtain ⟨_, h⟩ := h4 _ _ h; exact (hr.1 _ _).2 h
    · rw [hr.2 op max ((h5 _ _).mp ho)] at h1; simpa using h1
  · have := congrArg (List.map Prod.fst) h2
    simp only [List.map_map] at this
    exact this ▸ k.samplesDistinct
  · have := congrArg (List.map Prod.fst) h1
    simp only [List.map_map] at this
    exact this ▸ k.callsDistinct

theorem Once.abort (k : Once s none) (r : Traced s) {cause : Cause}
    (hc : cause = (recorded s.log).getD .cancelled ∨ Cleared s) : Once (s.abort cause) none := by
  obtain ⟨h1, -, -, h2⟩ := abort_op (s := s) cause
  have cut1 : ∀ x ∈ (s.abort cause).samples, x.ended = false → x.cut = true := by
    intro x hx he
    simp only [State.abort, abortCalls_eq, abortSamples, abortOp, sayAll, List.mem_map] at hx
    obtain ⟨y, -, rfl⟩ := hx
    by_cases hc : y.cut <;> by_cases h : y.ended <;> simp_all
  have cut2 : ∀ d max, (s.abort cause).op = .dispatch d max → ∀ c ∈ (s.abort cause).calls,
      c.ended = false → c.cut = true := by
    intro d max ho c hc he
    have ho := (h2 _ _).mp ho
    simp only [State.abort, abortCalls_eq, abortSamples, abortOp, sayAll, ho, List.mem_map] at hc
    obtain ⟨b, -, rfl⟩ := hc
    by_cases h : b.cut <;> simp_all
  obtain ⟨es, hl, he⟩ := abort_effects (s := s) cause
  have ran : ∀ op, .effect (.run op) ∈ (s.abort cause).log → .effect (.run op) ∈ s.log :=
    fun op h => by
      rw [hl] at h
      exact (List.mem_append.mp h).resolve_right fun h => (he _ h).2 op rfl
  -- What it says is right, and is of what ran.
  have said : AllRight (s.abort cause).log ∧
      (∀ op ∈ aborted (s.abort cause).log, .effect (.run op) ∈ (s.abort cause).log) ∧
      ∀ x ∈ abortedCalls (s.abort cause).log, x.2 ∈ started x.1 (s.abort cause).log := by
    have old : ∀ op ∈ aborted s.log, .effect (.run op) ∈ (s.abort cause).log := fun op h => by
      rw [hl]; exact List.mem_append_left _ (k.chains op h)
    have old' : ∀ x ∈ abortedCalls s.log, x.2 ∈ started x.1 (s.abort cause).log := fun x h => by
      rw [hl, started_append]; exact List.mem_append_left _ (k.calls x h)
    rcases abort_log r cause with ⟨ops, h3, h4, h5⟩ | ⟨d, max, ids, ho, h3, h4, h5⟩
    · have run : ∀ op ∈ ops, ChainRuns s.log op ∧ op ∉ aborted s.log := by
        intro op h
        rcases h5 op h with ho | ⟨x, hx, rfl, h6, h7⟩
        · exact ⟨r.chains op (ho.elim (fun h => .inl ⟨_, h⟩) fun h => .inr (.inl ⟨_, h⟩)),
            k.op op ho⟩
        · exact ⟨r.chains _ (.inr (.inr ⟨x, hx, rfl, h6⟩)), k.samples x hx h6 h7⟩
      refine ⟨?_, fun op h => ?_, fun x h => ?_⟩
      · rw [h3]
        refine k.right.append ?_
        cases ops with
        | nil => simp
        | cons op ops =>
          refine right_chains (hc.resolve_right fun c => ?_) _ h4 run
          rcases h5 op (by simp) with ho | ⟨x, hx, rfl, h6, h7⟩
          · rcases ho with ho | ho
            · exact (c.1.op op).1 ho
            · exact (c.1.op op).2 ho
          · simp [c.1.samples x hx h6] at h7
      · rw [h3, aborted_append, List.mem_append] at h
        rcases h with h | h
        · exact old op h
        · simp only [aborted, List.filterMap_map, Function.comp_def, List.filterMap_some] at h
          rw [h3]; exact List.mem_append_left _ (run op h).1.ran
      · rw [h3, abortedCalls_append, List.mem_append] at h
        refine h.elim (old' x) fun h => ?_
        simp [abortedCalls, List.filterMap_map, Function.comp_def] at h
    · have live : ∀ id ∈ ids, (d, id) ∈ running s.log ∧ (d, id) ∉ abortedCalls s.log := by
        intro id h
        obtain ⟨c, hc, rfl, h6, h7⟩ := h5 id h
        exact ⟨r.live d max ho c hc h6, k.live d max ho c hc h6 h7⟩
      refine ⟨?_, fun op h => ?_, fun x h => ?_⟩
      · rw [h3]
        refine k.right.append ?_
        cases ids with
        | nil => simp
        | cons id ids =>
          refine right_calls (hc.resolve_right fun c => ?_) d _ h4 live
          obtain ⟨b, hb, -, h6, h7⟩ := h5 id (by simp)
          simp [c.2 b hb h6] at h7
      · rw [h3, aborted_append, List.mem_append] at h
        refine h.elim (old op) fun h => ?_
        simp [aborted, List.filterMap_map, Function.comp_def] at h
      · rw [h3, abortedCalls_append, List.mem_append] at h
        rcases h with h | h
        · exact old' x h
        · simp only [abortedCalls, List.filterMap_map, Function.comp_def] at h
          obtain ⟨id, h7, h6⟩ := List.mem_filterMap.mp h
          cases h6
          rw [h3, started_append]
          exact List.mem_append_left _ (running_started _ (live id h7).1)
  obtain ⟨h3, h4⟩ := abort_rest (s := s) cause
  refine ⟨said.1, said.2.1, said.2.2, ?_, ?_, ?_, ?_, ?_, by simp⟩
  · rintro op (h | h)
    · exact absurd h (h1 op).1
    · exact absurd h (h1 op).2
  · intro x hx he hu; simp [cut1 x hx he] at hu
  · intro d max ho c hc he hu; simp [cut2 d max ho c hc he] at hu
  · exact fun op h => h4 ▸ k.dated op (ran op h)
  · exact fun p hp h => k.pending p (h3 ▸ hp) (ran _ h)

theorem Downs.once (d : Downs s t) (k : Once s none) (r : Traced s) :
    Once t none ∧ Traced t := by
  induction d with
  | refl => exact ⟨k, r⟩
  | fade _ f ih => exact ⟨ih.1.fades f, ih.2.fades f⟩
  | abort cause _ h ih => exact ⟨ih.1.abort ih.2 h, ih.2.abort cause⟩

end State
end Machine
