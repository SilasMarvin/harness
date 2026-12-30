import Machine.Cleared
import Machine.Endings
import Machine.Hears

/-!
# Why the agent ends as it does
-/

namespace Machine

open History

theorem Answered.append {log es : List Event} {entries : List Entry} {how : Written}
    (k : Answered log entries how) : Answered (log ++ es) entries how := by
  obtain ⟨past, rest, rfl, h⟩ := k
  exact ⟨past, rest ++ es, by simp, h⟩

theorem AllClosed.append {log : List Event} (es : List Event) (k : AllClosed log) :
    AllClosed (log ++ es) := by
  obtain ⟨before, mid, cause, after, rfl, h1, h2⟩ := k
  exact ⟨before, mid, cause, after ++ es, by simp, h1, List.mem_append_left _ h2⟩

theorem SpawnFailed.append {log : List Event} (es : List Event) (k : SpawnFailed log) :
    SpawnFailed (log ++ es) := k.imp fun _ h => ⟨h.1.append, h.2⟩

/-- The policy returned, and the children were asked to close after that. -/
def AskedClose (log : List Event) : Prop := ∃ before mid cause after,
  log = before ++ .input .returned :: mid ++ .effect (.closeChildren cause) :: after ∧
    PolicyRuns before

theorem AskedClose.append {log : List Event} (es : List Event) (k : AskedClose log) :
    AskedClose (log ++ es) := by
  obtain ⟨before, mid, cause, after, rfl, h⟩ := k
  exact ⟨before, mid, cause, after ++ es, by simp, h⟩

theorem AskedClose.all {log : List Event} (k : AskedClose log) :
    AllClosed (log ++ [.input .childrenClosed]) := by
  obtain ⟨before, mid, cause, after, rfl, h⟩ := k
  exact ⟨before, mid, cause, after ++ [.input .childrenClosed], by simp, h, by simp⟩

namespace State

variable {i : Input} {n m : Nat} {s s' t : State} {h h' : Option Held}

/-- What the end of the agent rests on, between two actions. -/
structure Nearing (i : Input) (s : State) : Prop where
  early : s.phase = .new ∨ s.phase = .starting ∨ s.phase = .running → s.childrenClosed = false
  opens : s.phase = .finishing → s.childrenClosed = false → i = .childrenClosed → AllClosed s.log
  closed : s.phase = .finishing → s.childrenClosed = true → AllClosed s.log
  closing : s.phase = .closing → AllClosed s.log ∨ SpawnFailed s.log
  flight : ∀ d w, i = .written d → s.writing = some w →
    ∃ es, Answered s.log es d ∧ Shape w.next es
  new : s.phase = .new → ∀ items, .effect (.write items) ∉ s.log
  resume : ∀ r, s.resume = some r → ∃ journal seed, .input (.resume r.op journal seed) ∈ s.log
  unwritten : s.resume.isSome → ∀ items, .effect (.write items) ∉ s.log
  stop : ∀ cause, s.stop = some cause → .input (.stop cause) ∈ s.log
  overs : ∀ past journaled rest, s.log = past ++ .effect (.over journaled) :: rest →
    Overs past journaled

theorem Nearing.early_act (k : Nearing i s) (g : Sound s) (a : Act i n m s h s' h') :
    s'.phase = .new ∨ s'.phase = .starting ∨ s'.phase = .running → s'.childrenClosed = false := by
  have := k.early
  have hp := g.phase
  clear k
  acts a
  case started after op next _ hn _ hw =>
    intro _
    have hm : next ∈ s.thens := by simp [thens, hw]
    have hs : next.isStart = true := by rcases hn with rfl | rfl <;> rfl
    cases h : s.phase <;> rw [h] at hp this <;> simp only [InPhase] at hp
    case finishing => have := hp.2.1 _ hm; simp [hs] at this
    case closing =>
      rcases hp.2.2 with h1 | ⟨-, h1⟩
      · rw [show s.thens = [next] by simp [thens, hw, g.alone hw (.inl hs)]] at h1
        rcases hn with rfl | rfl <;> simp [Closes] at h1
      · rcases hn with rfl | rfl <;> simpa [Then.isRecord] using h1 _ hm
    case over => simp [hp.2.2.1] at hm
    all_goals exact this (by simp)
  all_goals first
    | exact this
    | grind

/-- How the agent comes to its end. -/
theorem _root_.Machine.Act.nearing (a : Act i n m s h s' h') :
    (s'.phase = .finishing → s'.childrenClosed = s.childrenClosed ∧
      (s.phase = .finishing ∨ s.phase = .running) ∨
        i = .childrenClosed ∧ s.phase = .finishing) ∧
    (s'.phase = .closing → s.phase = .closing ∨ s.phase = .finishing ∧ s.childrenClosed = true ∨
      ∃ op t, Lost i s (.spawned op) t ∧ i ≠ .written .refused) := by
  constructor
  · acts a <;> grind
  · cases a
    case spawnLost hi l => exact fun _ => .inr (.inr ⟨_, _, l, hi⟩)
    all_goals (try cases ‹Lost _ _ _ _›) <;> (try forms) <;> grind

theorem _root_.Machine.Act.resuming (a : Act i n m s h s' h') : ∀ r, s'.resume = some r →
    (∃ r', s.resume = some r' ∧ r'.op = r.op) ∨
      s.phase = .new ∧ ∃ journal seed, i = .resume r.op journal seed := by
  acts a
  case resume hi _ _ _ hp =>
    have := planned_op hp
    grind
  all_goals grind

theorem _root_.Machine.Act.noting (a : Act i n m s h s' h') :
    s'.stop = s.stop ∨ ∃ cause, i = .stop cause ∧ s'.stop = some cause := by
  acts a <;> grind

/-- What an action hands the journal waited in the queue, and nothing is being resumed. -/
theorem _root_.Machine.Act.writing (a : Act i n m s h s' h') {es : List Event}
    (hl : s'.log = s.log ++ es) {items : List Item} (hw : .effect (.write items) ∈ es) :
    i = .deliver ∧ es = [.effect (.write items)] ∧ s'.phase = s.phase ∧ s'.resume = s.resume ∧
      ∃ w ∈ s.queue, w.items = items := by
  acts a
  all_goals
    simp only [List.append_assoc, List.append_cancel_left_eq, List.self_eq_append_right] at hl
    subst hl
    first
    | (simp at hw; done)
    | grind

/-- Why an action says that the agent is over. -/
theorem _root_.Machine.Act.overs (a : Act i n m s h s' h') {es : List Event}
    (hl : s'.log = s.log ++ es) {journaled : Bool} (ho : .effect (.over journaled) ∈ es) :
    journaled = true ∧ i = .written .durable ∧
      (∃ w, s.writing = some w ∧ w.next = .finished) ∨
    journaled = false ∧
      ((∃ r cause, s.resume = some r ∧ s.stop = some cause) ∨
      (∃ op, i = .written .refused ∧ ∃ w, s.writing = some w ∧ w.next = .spawned op) ∨
      (∃ op t, Lost i s (.resumed op) t) ∨
      (∃ op, i = .written .refused ∧ ∃ w, s.writing = some w ∧ w.next = .resumed op) ∨
      ∃ t, Lost i s .finished t) := by
  cases a
  case resumeLost l =>
    refine .inr ⟨?_, .inr (.inr (.inl ⟨_, _, l⟩))⟩
    cases l <;> forms <;>
      (simp only [List.append_assoc, List.append_cancel_left_eq] at hl; subst hl; simpa using ho)
  case finishLost l =>
    refine .inr ⟨?_, .inr (.inr (.inr (.inr ⟨_, l⟩)))⟩
    cases l <;> forms <;>
      (simp only [List.append_assoc, List.append_cancel_left_eq] at hl; subst hl; simpa using ho)
  all_goals
    (try cases ‹Lost _ _ _ _›) <;> (try forms)
    all_goals
      simp only [List.append_assoc, List.append_cancel_left_eq, List.self_eq_append_right] at hl
      subst hl
      first
      | (simp at ho; done)
      | grind

/-- A write is lost only if the journal fails it. -/
theorem Nearing.lost (k : Nearing i s) (q : Queued s) (d : i.fails = false → Drained s)
    {next : Then} (l : Lost i s next t) :
    ∃ es how, i = .written how ∧ how ≠ .durable ∧ Answered s.log es how ∧ Shape next es := by
  cases l with
  | journal hi _ hw =>
    rcases hi with rfl | rfl
    all_goals
      obtain ⟨es, h1, h2⟩ := k.flight _ _ rfl hw
      exact ⟨es, _, rfl, by simp, h1, h2⟩
  | illegal hi hw hq ha => exact ((d (by rw [hi]; rfl)).legal q hw hq ha).elim

theorem _root_.Machine.Shape.spawn {op : Nat} {es : List Entry} (k : Shape (.spawned op) es) :
    .spawned false ∈ es := by obtain ⟨_, rfl, -⟩ := k; simp

theorem _root_.Machine.Shape.resume {op : Nat} {es : List Entry} (k : Shape (.resumed op) es) :
    .spawned true ∈ es := by obtain ⟨_, rfl, -⟩ := k; simp

theorem _root_.Machine.Shape.finish {es : List Entry} (k : Shape .finished es) :
    ∃ cause, .finished cause ∈ es := by obtain ⟨_, cause, rfl, -⟩ := k; exact ⟨cause, by simp⟩

theorem Nearing.act (k : Nearing i s) (g : Sound s) (q : Queued s)
    (d : i.fails = false → Drained s) (hi : i ≠ .deliver → .input i ∈ s.log)
    (a : Act i n m s h s' h') : Nearing i s' := by
  obtain ⟨es, hl, he⟩ := a.returns
  have hm : ∀ {e}, e ∈ s.log → e ∈ s'.log := fun h => hl ▸ List.mem_append_left _ h
  have hs : s.resume.isSome → s.queue = [] := fun h => by
    have h1 := g.phase
    rw [(g.recovering h).1] at h1
    rcases h1.2.2.2.2 with ⟨-, h2⟩ | ⟨h2, -⟩
    · simpa [thens] using (List.append_eq_nil_iff.mp h2).2
    · simp [h2] at h
  have hn : s.phase = .new → s.queue = [] := fun h => by
    have h1 := g.phase
    rw [h] at h1
    simpa [thens] using (List.append_eq_nil_iff.mp h1.2.1).2
  have fresh : s.phase = .new ∨ s.resume.isSome → ∀ items, .effect (.write items) ∉ s'.log := by
    intro h items hw
    rw [hl] at hw
    rcases List.mem_append.mp hw with hw | hw
    · exact h.elim (fun h => k.new h _ hw) fun h => k.unwritten h _ hw
    · obtain ⟨-, -, -, -, w, h1, -⟩ := a.writing hl hw
      rw [h.elim hn hs] at h1
      cases h1
  refine ⟨k.early_act g a, fun h1 h2 h3 => hl ▸ AllClosed.append es ?_,
    fun h1 h2 => hl ▸ AllClosed.append es ?_, fun h1 => ?_, fun d' w h1 h2 => ?_,
    fun h1 => ?_, fun r hr => ?_, fun hr => ?_, fun cause h1 => ?_, fun past j rest h1 => ?_⟩
  · rcases a.nearing.1 h1 with ⟨h4, h5 | h5⟩ | ⟨-, h5⟩
    · exact k.opens h5 (h4 ▸ h2) h3
    · subst h3; exact absurd h5 (by revert h1; acts a <;> grind)
    · cases h4 : s.childrenClosed
      · exact k.opens h5 h4 h3
      · exact k.closed h5 h4
  · rcases a.nearing.1 h1 with ⟨h4, h5 | h5⟩ | ⟨h3, h5⟩
    · exact k.closed h5 (h4 ▸ h2)
    · rw [h4, k.early (.inr (.inr h5))] at h2; cases h2
    · cases h4 : s.childrenClosed
      · exact k.opens h5 h4 h3
      · exact k.closed h5 h4
  · rw [hl]
    rcases a.nearing.2 h1 with h2 | ⟨h2, h3⟩ | ⟨op, t, l, hr⟩
    · exact (k.closing h2).imp (.append es) (.append es)
    · exact .inl ((k.closed h2 h3).append es)
    · obtain ⟨entries, how, rfl, h2, h3, h4⟩ := k.lost q d l
      cases how <;> simp at h2 hr
      exact .inr (SpawnFailed.append es ⟨entries, h3, h4.spawn⟩)
  · subst h1
    by_cases hw : s'.writing = s.writing
    · obtain ⟨es', h3, h4⟩ := k.flight d' w rfl (hw ▸ h2)
      exact ⟨es', hl ▸ h3.append, h4⟩
    · rcases a.moves hw g.new_writing with ⟨v, rest, after, -, h3, -, -, -, -, -, h4, -⟩ |
        ⟨-, h3, -⟩
      · have := (a.writing h4 (List.mem_singleton.mpr rfl)).1
        cases this
      · simp [h3] at h2
  · exact fresh (.inl (Classical.byContradiction fun h => a.begun h h1))
  · rcases a.resuming r hr with ⟨r', h1, h2⟩ | ⟨-, journal, seed, h1⟩
    · obtain ⟨journal, seed, h3⟩ := k.resume r' h1
      exact ⟨journal, seed, h2 ▸ hm h3⟩
    · exact ⟨journal, seed, hm (h1 ▸ hi (by simp [h1]))⟩
  · obtain ⟨r, hr⟩ := Option.isSome_iff_exists.mp hr
    rcases a.resuming r hr with ⟨r', h1, -⟩ | ⟨h1, -⟩
    · exact fresh (.inr (by simp [h1]))
    · exact fresh (.inl h1)
  · rcases a.noting with h2 | ⟨cause', h2, h3⟩
    · exact hm (k.stop cause (h2 ▸ h1))
    · obtain rfl := Option.some.inj (h3.symm.trans h1)
      exact hm (h2 ▸ hi (by simp [h2]))
  · rw [hl] at h1
    rcases split_append h1 with ⟨more, h2, -⟩ | ⟨mid, rfl, h2⟩
    · exact k.overs past j more h2
    have hw : ∀ items, .effect (.write items) ∉ es := fun items hw => by
      have := (a.writing hl hw).2.1
      rw [h2] at this
      have h3 : Event.effect (.over j) ∈ [Event.effect (.write items)] := this ▸ by simp
      simp at h3
    rcases a.overs hl (journaled := j) (h2 ▸ by simp) with ⟨rfl, rfl, w, h3, h4⟩ |
      ⟨rfl, ⟨r, cause, h3, h4⟩ | ⟨op, rfl, w, h3, h4⟩ | ⟨op, t, l⟩ | ⟨op, rfl, w, h3, h4⟩ | ⟨t, l⟩⟩
    · obtain ⟨entries, h5, h6⟩ := k.flight _ _ rfl h3
      rw [h4] at h6
      obtain ⟨cause, h7⟩ := h6.finish
      exact .inl ⟨rfl, entries, cause, h5.append, h7⟩
    · obtain ⟨journal, seed, h5⟩ := k.resume r h3
      refine .inr ⟨rfl, .stopped (List.mem_append_left _ h5)
        (List.mem_append_left _ (k.stop _ h4)) fun items h6 => ?_⟩
      rcases List.mem_append.mp h6 with h6 | h6
      · exact k.unwritten (by simp [h3]) _ h6
      · exact hw items (h2 ▸ List.mem_append_left _ h6)
    · obtain ⟨entries, h5, h6⟩ := k.flight _ _ rfl h3
      rw [h4] at h6
      exact .inr ⟨rfl, .refused h5.append h6.spawn⟩
    · obtain ⟨entries, how, -, h3, h4, h5⟩ := k.lost q d l
      exact .inr ⟨rfl, .lost h4.append h3 h5.resume⟩
    · obtain ⟨entries, h5, h6⟩ := k.flight _ _ rfl h3
      rw [h4] at h6
      exact .inr ⟨rfl, .lost h5.append (by simp) h6.resume⟩
    · obtain ⟨entries, how, -, h3, h4, h5⟩ := k.lost q d l
      obtain ⟨cause, h6⟩ := h5.finish
      exact .inr ⟨rfl, .failed h4.append h3 h6⟩

/-- All has ended when the kernel writes `Finished`. -/
def FinishesLast (log : List Event) : Prop :=
  EachWrite (fun past items => ∀ cause, .finished cause ∈ items.map (·.entry) → AllEnded past) log

theorem FinishesLast.act (k : FinishesLast s.log) (e : Nearing i s) (g : Sound s) (q : Queued s)
    (runs : i = .deliver → ∀ op, ChainRuns s.log op → s.Chains op)
    (live : i = .deliver → running s.log = s.live)
    (a : Act i n m s h s' h') : FinishesLast s'.log := by
  obtain ⟨es, hl, he⟩ := a.returns
  intro past items rest h1 cause hc
  rw [hl] at h1
  rcases split_append h1 with ⟨more, h2, -⟩ | ⟨mid, rfl, h2⟩
  · exact k past items more h2 cause hc
  obtain ⟨hi, h3, -, -, w, h4, rfl⟩ := a.writing hl (items := items) (h2 ▸ by simp)
  obtain ⟨rfl, -⟩ : mid = [] ∧ rest = [] := by
    have := h2.symm.trans h3
    rcases List.append_eq_singleton_iff.mp this with ⟨rfl, h⟩ | ⟨-, h⟩
    · simpa using h
    · cases h
  have hn : w.next = .finished := (q.shaped w h4).finished hc
  have hp := (g.finishing (by
    simp only [thens]
    exact List.mem_append_right _ (List.mem_map.mpr ⟨w, h4, hn⟩))).1
  have idle := g.phase
  rw [hp] at idle
  have idle := idle.1
  rw [List.append_nil]
  exact ⟨e.closing hp, fun op h => chains_none (by simp [idle.op]) (by simp [idle.op])
    (by simp [idle.samples]) op (runs hi op h), by rw [live hi, live_none idle.calls]⟩

/-! ### From one step to the next -/

/-- What holds between two steps. -/
structure Ended (s : State) : Prop where
  owing : Owing s
  hears : Hears s
  ending : Nearing .deliver s
  leaving : s.Leaving → AskedClose s.log
  finishes : FinishesLast s.log

theorem Ended.new (keepParked : Bool) : Ended (.new keepParked) := by
  refine ⟨.new _, .new _, ?_, by simp [Leaving, State.new], ?_⟩
  · constructor <;> simp [State.new]
  · intro past items rest h; simp [State.new] at h

theorem Ended.arrive (k : Ended s) : ∀ ticket,
    Nearing i { s with log := s.log ++ [.input i], ticket := ticket } := by
  intro ticket
  obtain ⟨e, -, h1, h2, -, h3, h4, h5, h6, h7⟩ := k.ending
  refine ⟨e, fun h8 h9 hi => hi ▸ (k.leaving ⟨h8, h9⟩).all, fun h8 h9 => (h1 h8 h9).append _,
    fun h => (h2 h).imp (.append _) (.append _), fun d w hi hw => ?_, fun h => by simpa using h3 h,
    fun r hr => ?_, fun h => by simpa using h5 h, fun c h => List.mem_append_left _ (h6 c h),
    fun past j rest h => ?_⟩
  · subst hi
    obtain ⟨es, h8, h9⟩ := k.owing.ordered.disciplined.aloft w hw
    exact ⟨es, ⟨s.log, [], rfl, h8⟩, h9⟩
  · obtain ⟨journal, seed, h⟩ := h4 r hr
    exact ⟨journal, seed, List.mem_append_left _ h⟩
  · rcases split_append h with ⟨more, h8, -⟩ | ⟨mid, -, h8⟩
    · exact h7 past j more h8
    · rcases List.append_eq_singleton_iff.mp h8.symm with ⟨-, h⟩ | ⟨-, h⟩ <;> simp at h

theorem Nearing.turn (k : Nearing i s) : Nearing .deliver s :=
  { k with opens := by simp, flight := by simp }

/-- Children are asked to close only as the policy returns. -/
theorem Ended.leaves (k : Ended s) (g : Good s) (c : i.Counted) (h : (s.step i).Leaving) :
    AskedClose (s.step i).log := by
  rcases leaving_step g c h with ⟨h, -⟩ | ⟨rfl, cause, h⟩
  · obtain ⟨es, hl, -⟩ := step_log g c
    rw [hl]
    exact (k.leaving h).append _
  · obtain ⟨es, hl, he, hm⟩ := step_last g c h rfl rfl
    have hp : s.phase = .running := Classical.byContradiction fun hp => by
      have hp : ¬ (s.arrive .returned).phase = .running := hp
      simp only [take, returned, ite_eq_left hp] at h
      simp [State.arrive] at h
    obtain ⟨mid, after, rfl⟩ := List.append_of_mem hm
    exact ⟨s.log, mid, cause, after, by simp [hl], k.owing.runs hp⟩

theorem Nearing.say (k : Nearing .deliver s) {e : Effect} (h1 : ∀ items, e ≠ .write items)
    (h2 : ∀ journaled, e ≠ .over journaled) : Nearing .deliver (s.say e) := by
  have hn : (∀ items, .effect (.write items) ∉ s.log) → ∀ items,
      .effect (.write items) ∉ s.log ++ [.effect e] := fun h items hm => by
    rcases List.mem_append.mp hm with hm | hm
    · exact h items hm
    · have := List.mem_singleton.mp hm; exact h1 items (by simp_all)
  refine ⟨k.early, by simp, fun h8 h9 => (k.closed h8 h9).append _,
    fun h => (k.closing h).imp (.append _) (.append _), by simp, fun h => hn (k.new h),
    fun r hr => ?_, fun h => hn (k.unwritten h), fun c h => List.mem_append_left _ (k.stop c h),
    fun past j rest h => ?_⟩
  · obtain ⟨journal, seed, h⟩ := k.resume r hr
    exact ⟨journal, seed, List.mem_append_left _ h⟩
  · rcases split_append h with ⟨more, h8, -⟩ | ⟨mid, -, h8⟩
    · exact k.overs past j more h8
    · rcases List.append_eq_singleton_iff.mp h8.symm with ⟨-, h⟩ | ⟨-, h⟩
      · exact absurd (Event.effect.inj (List.cons.inj h).1).symm (h2 j)
      · cases h

theorem FinishesLast.append {log : List Event} (k : FinishesLast log) {es : List Event}
    (h : ∀ items, .effect (.write items) ∉ es) : FinishesLast (log ++ es) := by
  intro past items rest e
  rcases split_append e with ⟨more, h1, -⟩ | ⟨mid, -, h1⟩
  · exact k past items more h1
  · exact absurd (h1 ▸ by simp) (h items)

/-- What holds between two actions while the input `i` is taken, which came to `s`. -/
structure Taking (s : State) (i : Input) (t : State) (h : Option Held) : Prop where
  ending : Nearing i t
  finishes : FinishesLast t.log
  drained : i.fails = false → Drained t
  since : Since s i i t h
  tracked : i = .deliver → Tracked t h
  arrived : .input i ∈ t.log

theorem Ended.step (k : Ended s) (g : Good s) (c : i.Counted) : Ended (s.step i) := by
  suffices h : Nearing .deliver (s.step i) ∧ FinishesLast (s.step i).log from
    ⟨k.owing.step g c, k.hears.step g k.owing.chained c, h.1, k.leaves g c, h.2⟩
  rcases step_eq s i with ⟨⟨op, ht, -⟩, h⟩ | ⟨hs, h⟩ <;> rw [h]
  · exact ⟨(k.arrive (i := i) s.ticket).turn.say (by simp) (by simp), by
      simpa [say] using k.finishes.append (es := [.input i, .effect (.refused .usedTicket)])
        (by simp)⟩
  have ch := k.owing.chained
  have go : ∀ {n m : Nat} {t t' : State} {h h' : Option Held}, Sound t → Queued t →
      Taking s i t h → Act i n m t h t' h' → Taking s i t' h' := fun ks q p a => by
    obtain ⟨e, l, d, w, r, hi⟩ := p
    refine ⟨e.act ks q d (fun _ => hi) a, l.act e ks q (fun _ => w.runs k.hears)
      (fun h => (r h).live) a, fun hf => (d hf).act q ks a hf, w.act ks ch.kinds (.inl rfl) a,
      fun h => (r h).act ks q (fun h' => absurd h h') (by rw [h]; rfl) a, ?_⟩
    obtain ⟨es, hl, -⟩ := a.returns
    exact hl ▸ List.mem_append_left _ hi
  have ka : Taking s i (s.arrive i) i.held := by
    refine ⟨k.arrive _, k.finishes.append (es := [.input i]) (by simp),
      fun _ => k.owing.ordered.drained, ⟨ch.kinds.arrive ch.dated hs,
        k.hears.sampled.arrive g hs, [], rfl, by simp, fun op => ⟨fun h _ => h, by simp⟩⟩,
      fun h => ?_, by simp [State.arrive]⟩
    exact k.owing.tracked.input i _ (by rw [h]; rfl) (held_brought i s.log _)
  have take := g.take_ind (P := Taking s i) c hs (fun _ => ka)
    (fun hi _ a _ => by
      subst hi
      exact go (g.sound.arrive _ _) (g.queued.arrive _ _) ka a)
    fun f _ p a => go f.sound f.queued p a
  refine ((g.take c hs).settle_held (P := fun t h => Nearing .deliver t ∧ FinishesLast t.log ∧
    Drained t ∧ Since s i .deliver t h ∧ Tracked t h) ⟨take.ending.turn, take.finishes,
      k.owing.ordered.drained.take g c hs, k.hears.take g ch c hs, k.owing.tracked.take g c hs⟩
        ?_).imp id (·.1)
  intro n m t t' h h' f ⟨e, l, d, w, r⟩ a
  exact ⟨e.act f.sound f.queued (fun _ => d) (by simp) a,
    l.act e f.sound f.queued (fun _ => w.runs k.hears) (fun _ => r.live) a,
    d.act f.queued f.sound a rfl, w.act f.sound ch.kinds (.inr rfl) a,
    r.act f.sound f.queued (by simp) rfl a⟩

end State
end Machine
