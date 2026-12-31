import Machine.Rests
import Machine.Tells

/-!
# What the log says of what runs
-/

namespace Machine

open History

theorem mem_aborted {log : List Event} {op : Nat} :
    op ∈ aborted log ↔ ∃ cause, .effect (.abort op cause) ∈ log := by
  simp only [aborted, List.mem_filterMap]
  constructor
  · rintro ⟨e, he, h⟩
    split at h <;> simp only [Option.some.injEq, reduceCtorEq] at h
    exact ⟨_, h ▸ he⟩
  · rintro ⟨cause, h⟩
    exact ⟨_, h, rfl⟩

theorem mem_abortedCalls {log : List Event} {d id : Nat} :
    (d, id) ∈ abortedCalls log ↔ ∃ cause, .effect (.abortCall d id cause) ∈ log := by
  simp only [abortedCalls, List.mem_filterMap]
  constructor
  · rintro ⟨e, he, h⟩
    split at h <;> simp only [Option.some.injEq, Prod.mk.injEq, reduceCtorEq] at h
    obtain ⟨rfl, rfl⟩ := h
    exact ⟨_, he⟩
  · rintro ⟨cause, h⟩
    exact ⟨_, h, rfl⟩

theorem ends_more {log : List Event} (more : List Event) {op : Nat} {e : Event}
    (h : e.EndsChain log op) : e.EndsChain (log ++ more) op := by
  unfold Event.EndsChain at h ⊢
  split at h
  · exact ⟨h.1, asked_append more h.2⟩
  · exact ⟨h.1, h.2.imp (asked_append more) (Or.imp (asked_append more) (asked_append more))⟩
  · exact h
  · trivial
  · exact h.elim

namespace State

variable {i : Input} {n m : Nat} {s t s' : State} {h h' : Option Held}

/-- What was marked as told was told. -/
structure Heard (s : State) : Prop where
  op : ∀ op, s.op = .context op true ∨ s.op = .call op true →
    ∃ cause, .effect (.abort op cause) ∈ s.log
  samples : ∀ x ∈ s.samples, x.ended = false → x.cut = true →
    ∃ cause, .effect (.abort x.op cause) ∈ s.log
  calls : ∀ d max, s.op = .dispatch d max → ∀ c ∈ s.calls, c.ended = false → c.cut = true →
    ∃ cause, .effect (.abortCall d c.id cause) ∈ s.log

theorem Heard.new (keepParked : Bool) : Heard (.new keepParked) := by
  constructor <;> simp [State.new]

theorem Heard.act (k : Heard s) (g : Sound s) (a : Act i n m s h s' h') : Heard s' := by
  have nc : s.op = .none ∨ (∃ op, s.op = .writing op) → s.calls = [] := fun h =>
    g.no_calls (by rcases h with h | ⟨_, h⟩ <;> simp [h])
  have landed : ∀ {after op r}, s.writing = some ⟨after, .done op r true⟩ → s.calls = [] :=
    fun h => nc (.inr ⟨_, g.done _ _ _ (by rw [thens, h]; simp; exact .inl ⟨rfl, rfl, rfl⟩)⟩)
  obtain ⟨k1, k2, k3⟩ := k
  constructor
  · clear k2 k3 nc landed
    acts a
    case' abortOp | interrupt | markHit => cases ho : s.op <;> (try cases ‹Bool›) <;> grind
    all_goals grind
  · clear k1 k3 nc landed
    acts a
    case' abortSamples | interrupt | markHit =>
      intro x hx he hc
      obtain ⟨y, hy, rfl⟩ := List.mem_map.mp hx
      cases h1 : y.cut <;> cases h2 : y.ended <;>
        simp only [h1, h2, Bool.not_false, Bool.not_true, Bool.and_self, Bool.and_false,
          Bool.false_and, Bool.false_eq_true, ite_true, ite_false, reduceCtorEq] at he hc ⊢
      · exact ⟨_, List.mem_append_right _ (List.mem_map.mpr ⟨_, List.mem_map.mpr ⟨y,
          List.mem_filter.mpr ⟨hy, by simp [h1, h2]⟩, rfl⟩, rfl⟩)⟩
      · obtain ⟨cause, h⟩ := k2 y hy h2 h1
        exact ⟨cause, by simp [h]⟩
    all_goals grind
  · clear k1 k2
    acts a
    case abortCalls =>
      intro d max ho c hc he hu
      simp only [show s.op = _ from ho] at hc ⊢
      obtain ⟨b, hb, rfl⟩ := List.mem_map.mp hc
      simp only at he hu ⊢
      cases h1 : b.cut with
      | false =>
        refine ⟨_, List.mem_append_right _ (List.mem_map.mpr ⟨b, List.mem_filter.mpr ⟨hb, ?_⟩,
          rfl⟩)⟩
        simp [h1, he]
      | true =>
        obtain ⟨cause, h⟩ := k3 d max ho b hb he h1
        exact ⟨cause, List.mem_append_left _ h⟩
    all_goals grind [mem_lessWrite]

/-- The sample whose record waits has ended, and no operation that waits has its ticket. -/
structure Sampled (s : State) (h : Option Held) : Prop where
  ended : ∀ op, .sampled op ∈ s.thens → ∀ x ∈ s.samples, x.op = op → x.ended = true
  pending : ∀ op, .sampled op ∈ s.thens → op ≤ s.ticket ∧ ∀ p ∈ s.pending, p.op ≠ op
  held : ∀ op, .sampled op ∈ s.thens → ∀ x, h = some x → x.request.isSome → x.op ≠ op

theorem Sampled.new (keepParked : Bool) : Sampled (.new keepParked) none := by
  constructor <;> simp [State.new, thens]

theorem Sampled.act (k : Sampled s h) (a : Act i n m s h s' h') : Sampled s' h' := by
  obtain ⟨k1, k2, k3⟩ := k
  constructor
  · clear k2
    acts a <;> grind [Unasked]
  · clear k1
    acts a
    case ask op _ _ _ _ =>
      intro o ho
      refine ⟨(k2 o ho).1, fun p hp => ?_⟩
      rcases List.mem_append.mp hp with hp | hp
      · exact (k2 o ho).2 p hp
      · cases List.mem_singleton.mp hp
        exact k3 o ho _ rfl rfl
    case returned =>
      intro o ho
      refine ⟨(k2 o ho).1, fun p hp => ?_⟩
      obtain ⟨q, hq, -, rfl⟩ := mem_dropAll hp
      exact (k2 o ho).2 q hq
    all_goals grind [Unasked, Pending.drop]
  · clear k1
    acts a <;> grind [Unasked, Pending.held]

/-- A chain that runs goes on through an action, unless the input ends it. -/
theorem _root_.Machine.Act.chaining (a : Act i n m s h s' h') (g : Sound s) (w : Kinds s h)
    (sa : Sampled s h) {op : Nat} (hr : s.Chains op) :
    s'.Chains op ∨ (Event.input i).EndsChain s.log op := by
  have idle : ∀ {t}, t ∈ s.thens → t.isStart = true ∨ t = .finished → False := fun h1 h2 => by
    have := g.idle_of h1 h2
    exact chains_none (by simp [this.op]) (by simp [this.op]) (by simp [this.samples]) op hr
  have ends : ∀ cut, s.op = .context op cut ∨ s.op = .call op cut → s.op.ticket = some op := by
    rintro cut (h | h) <;> simp [h, Op.ticket]
  have h1 := w.context
  have h2 := w.call
  have h3 := w.samples
  have h4 := g.landed
  have h5 := g.done
  have h6 := g.reported
  have h7 := sa.ended
  unfold Chains at hr ⊢
  unfold Event.EndsChain
  acts a
  case started hn _ hw =>
    exact (idle (t := _) (by simp only [thens, hw]; exact List.mem_cons_self ..)
      (.inl (by rcases hn with rfl | rfl <;> rfl))).elim
  case' abortOp | abortSamples | interrupt | markHit =>
    left
    rcases hr with ⟨cut, h⟩ | ⟨cut, h⟩ | ⟨x, hx, hop, he⟩
    · exact .inl (by simp [h])
    · exact .inr (.inl (by simp [h]))
    · exact .inr (.inr ⟨_, by first | exact List.mem_map_of_mem hx | exact hx,
        by first | exact hop | (split <;> exact hop), by first | exact he | (split <;> exact he)⟩)
  case lost.journal next _ _ _ _ _ _ => cases next <;> first | exact .inl hr | grind
  case lost.illegal next _ _ _ _ _ _ _ _ _ => cases next <;> first | exact .inl hr | grind
  case lostQueued v _ _ _ _ _ => cases hn : v.next <;> first | exact .inl hr | grind
  all_goals first
    | exact .inl hr
    | grind

/-- What an action starts runs. -/
theorem _root_.Machine.Act.starting (a : Act i n m s h s' h') : ∃ es, s'.log = s.log ++ es ∧
    ∀ op, .effect (.run op) ∈ es → i.goesOn = true ∧ s'.Chains op := by
  obtain ⟨es, hl, -⟩ := a.returns
  refine ⟨es, hl, fun op h => ?_⟩
  unfold Chains
  acts a
  all_goals
    try simp only [List.append_assoc] at hl
    first
      | (have hl := List.append_cancel_left hl; subst hl)
      | (have hl : es = [] := by simpa using hl
         subst hl)
    first
      | (simp only [List.mem_singleton, Event.effect.injEq, Effect.run.injEq] at h
         subst h
         exact ⟨‹_›, by simp⟩)
      | grind

theorem Sampled.arrive (k : Sampled s none) (g : Good s) (hs : ¬ s.Stale i) :
    Sampled (s.arrive i) i.held :=
  ⟨k.ended, fun op h => ⟨Nat.le_trans (k.pending op h).1 (Stale.grows hs), (k.pending op h).2⟩,
    fun op h x hx hr => by
      have := (g.brought hs x hx hr).1
      have := (k.pending op h).1
      omega⟩

/-- What holds between two steps of the chains that run, for the log to tell. -/
structure Hears (s : State) : Prop where
  heard : Heard s
  sampled : Sampled s none
  runs : ∀ op, ChainRuns s.log op → s.Chains op

theorem Hears.new (keepParked : Bool) : Hears (.new keepParked) := by
  refine ⟨.new _, .new _, ?_⟩
  rintro op ⟨past, e, rest, h, -⟩
  simp [State.new] at h

/-- The input `i` came to `s`, and `j` is what the actions since are for: what ran and did not end
with `i` runs, and so does what was started. -/
def Since (s : State) (i j : Input) (t : State) (h : Option Held) : Prop :=
  Kinds t h ∧ Sampled t h ∧ ∃ es, t.log = s.log ++ .input i :: es ∧ (∀ e ∈ es, e.isEffect) ∧
    ∀ op, (s.Chains op → ¬ (Event.input i).EndsChain s.log op → t.Chains op) ∧
      (.effect (.run op) ∈ es → j.goesOn = true ∧ t.Chains op)

theorem _root_.Machine.Input.goesOn_ends {log : List Event} {op : Nat} (hi : i.goesOn = true) :
    ¬ (Event.input i).EndsChain log op := by
  cases i <;> simp [Input.goesOn, Event.EndsChain] at hi ⊢

theorem Since.act {j : Input} {t t' : State} (k : Since s i j t h) (g : Sound t)
    (w : Kinds s none) (hj : j = i ∨ j.goesOn = true) (a : Act j n m t h t' h') :
    Since s i j t' h' := by
  obtain ⟨k1, k2, es, h1, h2, h3⟩ := k
  obtain ⟨es', h4, h5⟩ := a.starting
  obtain ⟨es'', h6, h7⟩ := a.returns
  obtain rfl := List.append_cancel_left (h4.symm.trans h6)
  refine ⟨k1.act a, k2.act a, es ++ es', by simp [h4, h1], fun e he =>
    (List.mem_append.mp he).elim (h2 e) (h7 e), fun op => ⟨fun hr hn => ?_, fun hm => ?_⟩⟩
  · refine (a.chaining g k1 k2 ((h3 op).1 hr hn)).resolve_right fun he => ?_
    rcases hj with rfl | hj
    · obtain ⟨r, ha⟩ := Chains.asked w hr
      exact hn ((ends_append ha).mp (h1 ▸ he))
    · exact Input.goesOn_ends hj he
  · rcases List.mem_append.mp hm with hm | hm
    · obtain ⟨hq, hc⟩ := (h3 op).2 hm
      exact ⟨hq, (a.chaining g k1 k2 hc).resolve_right (Input.goesOn_ends hq)⟩
    · exact h5 op hm

/-- A chain that runs after the input `i` ran before it, or was started since. -/
theorem Hears.before (k : Hears s) {op : Nat} {es : List Event}
    (h : ChainRuns (s.log ++ .input i :: es) op) :
    s.Chains op ∧ ¬ (Event.input i).EndsChain s.log op ∨ .effect (.run op) ∈ es := by
  obtain ⟨past, e, rest, hl, rfl, hr⟩ := h
  rcases split_append hl with ⟨more, h1, rfl⟩ | ⟨mid, rfl, h2⟩
  · left
    have hn : ∀ x ∈ more ++ .input i :: es, ¬ x.EndsChain s.log op := fun x hx he =>
      hr x hx (ends_more _ he)
    exact ⟨k.runs op ⟨past, _, more, h1, rfl, fun x hx => hn x (by simp [hx])⟩,
      hn _ (by simp)⟩
  · right
    have : .effect (.run op) ∈ Event.input i :: es := h2 ▸ by simp
    simpa using this

theorem Since.runs {j : Input} {t : State} {h : Option Held} (w : Since s i j t h) (k : Hears s) :
    ∀ op, ChainRuns t.log op → t.Chains op := by
  obtain ⟨-, -, es, h1, -, h3⟩ := w
  intro op hr
  rw [h1] at hr
  rcases k.before hr with ⟨h4, h5⟩ | h4
  · exact (h3 op).1 h4 h5
  · exact ((h3 op).2 h4).2

theorem Hears.take (k : Hears s) (g : Good s) (ch : Chained s) (c : i.Counted)
    (hs : ¬ s.Stale i) : Since s i .deliver ((s.arrive i).take i) none := by
  have ka : Since s i i (s.arrive i) i.held := ⟨ch.kinds.arrive ch.dated hs,
    k.sampled.arrive g hs, [], rfl, by simp, fun op => ⟨fun h _ => h, by simp⟩⟩
  have kt : Since s i i ((s.arrive i).take i) none := by
    refine g.take_ind (P := Since s i i) c hs (fun _ => ka) ?_ fun g _ p a =>
      p.act g.sound ch.kinds (.inl rfl) a
    intro d w n m t h hi _ a _
    subst hi
    exact ka.act (g.sound.arrive _ _) ch.kinds (.inl rfl) a
  obtain ⟨h1, h2, es, h3, h4, h5⟩ := kt
  exact ⟨h1, h2, es, h3, h4, fun op => ⟨(h5 op).1, fun h => ⟨rfl, ((h5 op).2 h).2⟩⟩⟩

theorem Hears.step (k : Hears s) (g : Good s) (ch : Chained s) (c : i.Counted) :
    Hears (s.step i) := by
  have heard : Heard (s.step i) := by
    refine g.step_ind c (P := Heard) (fun ticket _ => ?_) ?_ fun g _ p a => p.act g.sound a
    · exact ⟨fun op h => (k.heard.op op h).imp fun _ => List.mem_append_left _,
        fun x hx he hc => (k.heard.samples x hx he hc).imp fun _ => List.mem_append_left _,
        fun d max h c hm he hc => (k.heard.calls d max h c hm he hc).imp fun _ =>
          List.mem_append_left _⟩
    · intro d w n m t h _ _ a _
      refine Heard.act (s := s.arrive (.written d)) ?_ (g.sound.arrive _ _) a
      exact ⟨fun op h => (k.heard.op op h).imp fun _ => List.mem_append_left _,
        fun x hx he hc => (k.heard.samples x hx he hc).imp fun _ => List.mem_append_left _,
        fun d max h c hm he hc => (k.heard.calls d max h c hm he hc).imp fun _ =>
          List.mem_append_left _⟩
  rcases step_eq s i with ⟨⟨op, ht, -⟩, h⟩ | ⟨hs, h⟩
  · rw [h] at heard ⊢
    refine ⟨heard, ⟨k.sampled.ended, k.sampled.pending, by simp⟩, fun op hr => ?_⟩
    have hl : (({ s with log := s.log ++ [.input i] } : State).say (.refused .usedTicket)).log =
        s.log ++ .input i :: [.effect (.refused .usedTicket)] := by simp [say]
    rw [hl] at hr
    rcases k.before hr with h | h
    · exact h.1
    · simp at h
  · rw [h] at heard ⊢
    have ks := (g.take c hs).settle_held (P := Since s i .deliver) (k.take g ch c hs)
      fun g p a => p.act g.sound ch.kinds (.inr rfl) a
    exact ⟨heard, ks.2.1, ks.runs k⟩

end State
end Machine
