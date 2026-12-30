import Machine.Calls
import Machine.Chains

/-!
# How many calls run at a time, and in which order they start
-/

namespace Machine

open History

theorem started_append (d : Nat) (a b : List Event) :
    started d (a ++ b) = started d a ++ started d b := by simp [started]

theorem started_none {d : Nat} {es : List Event} (h : ∀ e ∈ es, e.isStart = false) :
    started d es = [] := by
  rw [started, List.filterMap_eq_nil_iff]
  intro e he
  have := h e he
  unfold Event.isStart at this
  split at this <;> simp_all

/-- No more calls run than the dispatch that started them allows. -/
def Within (log : List Event) : Prop := running log = [] ∨ ∃ dispatch max,
  asked log dispatch = some (.dispatch max) ∧ (∀ x ∈ running log, x.1 = dispatch) ∧
    (running log).length ≤ Nat.max 1 max

theorem Within.snoc {log : List Event} {e : Event} (k : Within log) (h : e.isStart = false) :
    Within (log ++ [e]) := by
  have sub : (running (log ++ [e])).Sublist (running log) := by
    rw [running_append]
    split
    · simp [Event.isStart] at h
    · exact List.filter_sublist
    · exact List.Sublist.refl _
  rcases k with k | ⟨d, max, h1, h2, h3⟩
  · rw [k] at sub; exact .inl (List.sublist_nil.mp sub)
  · exact .inr ⟨d, max, asked_append _ h1, fun x hx => h2 x (sub.subset hx),
      Nat.le_trans sub.length_le h3⟩

/-- And so it was at all times. -/
def EverWithin (log : List Event) : Prop := ∀ past rest, log = past ++ rest → Within past

theorem EverWithin.snoc {log : List Event} {e : Event} (k : EverWithin log)
    (h : Within (log ++ [e])) : EverWithin (log ++ [e]) := by
  intro past rest hl
  rcases List.eq_nil_or_concat rest with rfl | ⟨rest, x, rfl⟩
  · rw [List.append_nil] at hl; exact hl ▸ h
  · rw [List.concat_eq_append, ← List.append_assoc] at hl
    exact k past rest (List.append_inj_left' hl rfl)

theorem EverWithin.now {log : List Event} (k : EverWithin log) : Within log := k log [] (by simp)

theorem EverWithin.append {log es : List Event} (k : EverWithin log)
    (h : ∀ e ∈ es, e.isStart = false) : EverWithin (log ++ es) := by
  induction es generalizing log with
  | nil => simpa using k
  | cons e es ih =>
    rw [List.append_cons]
    exact ih (k.snoc (k.now.snoc (h e (by simp)))) fun x hx => h x (by simp [hx])

/-- `log` starts calls of `dispatch` for the first time where `calls` were open. -/
def FirstStart (base : List Entry) (dispatch : Nat) (log : List Event) (calls : List Nat) : Prop :=
  ∃ before call rest, log = before ++ .effect (.startCall dispatch call) :: rest ∧
    started dispatch before = [] ∧
      openCalls (origin base) (later base ++ durable before) = calls ∧ calls.Nodup

theorem FirstStart.append {base : List Entry} {dispatch : Nat} {log : List Event}
    {calls : List Nat} (k : FirstStart base dispatch log calls) (es : List Event) :
    FirstStart base dispatch (log ++ es) calls := by
  obtain ⟨before, call, rest, rfl, h⟩ := k
  exact ⟨before, call, rest ++ es, by simp, h⟩

namespace State

variable {i : Input} {n m : Nat} {s s' : State} {h h' : Option Held}

/-- The one action that starts a call, in full. -/
theorem _root_.Machine.Act.calls (a : Act i n m s h s' h') :
    (∃ es, s'.log = s.log ++ es ∧ ∀ e ∈ es, e.isEffect ∧ e.isStart = false) ∨
      ∃ op max id rest, s.op = .dispatch op max ∧ s.halted = false ∧
        s.history.opened = s.calls.map (·.id) ++ id :: rest ∧
        (s.calls.countP (!·.ended) < max ∨ s.calls.countP (!·.ended) = 0) ∧ h = none ∧ h' = none ∧
        s' = ({ s with calls := s.calls ++
          [⟨id, false, false, decide (id ∈ s.history.parked), false, 0⟩] } :
            State).say (.startCall op id) := by
  acts a
  case startOne ho hh hr _ hc => exact .inr ⟨_, _, _, _, ho, hh, hr, hc, by trivial⟩
  all_goals left
  all_goals first
    | exact ⟨[], (List.append_nil _).symm, by simp⟩
    | (refine ⟨_, by (try simp only [List.append_assoc]); rfl, ?_⟩
       simp [Event.isEffect, Event.isStart]; done)
    | (refine ⟨_, by (try simp only [List.append_assoc]); rfl, ?_⟩
       grind [Event.isEffect, Event.isStart])

/-- The open calls that have yet to start. -/
def unstarted (s : State) : List Nat := s.history.opened.drop s.calls.length

theorem unstarted_eq {calls : List Call} {opened rest : List Nat}
    (h : calls.map (·.id) ++ rest = opened) : opened.drop calls.length = rest := by
  subst h
  simp

/-- While a dispatch goes on, an action other than a start leaves the calls that are to start. -/
theorem _root_.Machine.Act.leaves (a : Act i n m s h s' h') (o : InOrder s) (q : Queued s)
    (k : Sound s) (hd : s.history.opened.Nodup)
    (hp : ∀ c ∈ s.history.parked, c ∈ s.history.opened) {op max max' : Nat}
    (ho : s.op = .dispatch op max) (ho' : s'.op = .dispatch op max') (hh : s'.halted = false)
    (hn : ∀ id, s'.log ≠ s.log ++ [.effect (.startCall op id)]) :
    s.halted = false ∧ s'.unstarted = s.unstarted ∧ (s.calls = [] → s'.calls = []) := by
  have k2 : s.phase = .running ∨ s.phase = .finishing ∧ s.dropped = true := by
    have := k.phase
    rcases k.phase_of (by simp [ho]) with hp | hp <;> rw [hp] at this <;>
      simp only [InPhase, ho] at this <;> simp_all
  have k3 : ∀ w : Writing, s.writing = some w → w.next.inDispatch = true := fun w hw =>
    k.in_dispatch (k.phase_of (by simp [ho])) (by simp [ho, ending]) _ (by simp [thens, hw])
  have k4 := k.recording
  have k5 := k.callEnded
  have k6 := o.first
  unfold unstarted
  acts a
  case called =>
    obtain ⟨-, h2⟩ := o.called q k hd hp ‹s.writing = some _› hh
    obtain ⟨rest, h1⟩ := (k6 hh).2
    exact ⟨hh, (unstarted_eq (h2 rest h1)).trans (unstarted_eq h1).symm,
      fun hc => by simp [hc, lessWrite]⟩
  case startOne hd _ _ _ _ =>
    cases ho.symm.trans hd
    exact absurd rfl (hn _)
  case callEnded =>
    have hs := ‹_ = none ∨ s.failed = true›
    obtain ⟨h1, h2⟩ := k6 hh
    have h3 : s.failed = false := by simp only [halted] at hh; grind
    have h4 := hs.resolve_right (by simp [h3])
    have h5 := h1 _ (by rw [‹s.calls = _›]; simp; exact .inr (.inl rfl))
    unfold callSource at h4
    split at h4 <;> simp [h5] at h4
  case callReturned id _ _ source call before after _ _ _ _ _ _ _ =>
    have hq : s.calls = before ++ call :: after := ‹_›
    have h3 : (before ++ { call with ended := true, writes := call.writes + 1 } :: after).filter
        (fun c => !c.ended || decide (c.writes > 0)) =
          before ++ { call with ended := true, writes := call.writes + 1 } :: after := by
      rw [List.filter_eq_self]
      simp only [List.mem_append, List.mem_cons]
      grind
    refine ⟨hh, ?_, by simp [hq]⟩
    simp only [h3, hq, List.length_append, List.length_cons]
  all_goals simp only [halted] at hh ⊢
  all_goals first
    | exact ⟨hh, rfl, id⟩
    | (have := k3 _ ‹_›
       rcases ‹_ ∨ _› with rfl | rfl <;> simp [Then.inDispatch] at this; done)
    | (have := k3 _ ‹_›
       simp [Then.inDispatch] at this; done)
    | (exfalso; simp_all [Then.isStart]; done)
    | (refine ⟨hh, ?_, ?_⟩ <;> simp [‹s.calls = _›]; done)
    | grind [isEngaged, canBeInterrupted, Then.inDispatch, Then.isRecord, Halts]

/-- The dispatch `op` is in progress, or it started a call. -/
def Began (s : State) (op : Nat) : Prop :=
  (∃ max, s.op = .dispatch op max ∧ s.dropped = false) ∨ started op s.log ≠ []

/-- What the log says of the calls that started, for a journal that continues `base`. -/
structure Listed (base : List Entry) (s : State) (h : Option Held) : Prop where
  within : EverWithin s.log
  /-- The calls of a dispatch start in the order they were open in. -/
  lists : ∀ d, started d s.log ≠ [] →
    ∃ calls, FirstStart base d s.log calls ∧ started d s.log <+: calls
  /-- Those that are to start come next. -/
  next : ∀ d max, s.op = .dispatch d max → s.halted = false →
    started d s.log = [] ∧ s.calls = [] ∨ FirstStart base d s.log (started d s.log ++ s.unstarted)
  asked : ∀ d max, s.op = .dispatch d max → s.halted = false →
    asked s.log d = some (.dispatch max)
  dated : ∀ d, s.Began d → d ≤ s.ticket
  pending : ∀ p ∈ s.pending, ¬ s.Began p.op
  held : ∀ x, h = some x → x.request.isSome →
    ¬ s.Began x.op ∧ x.op ≤ s.ticket ∧ ∀ p ∈ s.pending, p.op ≠ x.op
  new : s.phase = .new → ∀ d, started d s.log = []

/-- A dispatch that goes on after an action went on before it, or was asked for in the ticket in
hand. -/
theorem _root_.Machine.Act.goes (a : Act i n m s h s' h') {d max : Nat}
    (ho : s'.op = .dispatch d max) (hd : s'.dropped = false) :
    s.op = .dispatch d max ∧ s.dropped = false ∨
      ∃ x, h = some x ∧ x.request.isSome ∧ x.op = d ∧ h' = none ∧ s'.pending = s.pending := by
  acts a <;> grind

/-- An operation that waits did so before, or it is the one in hand. -/
theorem _root_.Machine.Act.waits (a : Act i n m s h s' h') : ∀ p ∈ s'.pending,
    (∃ q ∈ s.pending, q.op = p.op) ∨
      ∃ x, h = some x ∧ x.request.isSome ∧ x.op = p.op ∧ s'.op = s.op ∧
        s'.dropped = s.dropped := by
  acts a
  case dropWaiting =>
    intro p hp
    obtain ⟨q, hq, rfl⟩ := List.mem_map.mp (List.mem_filter.mp hp).1
    exact .inl ⟨q, hq, by unfold Pending.drop; split <;> rfl⟩
  case returned =>
    intro p hp
    obtain ⟨q, hq, -, rfl⟩ := mem_dropAll hp
    exact .inl ⟨q, hq, rfl⟩
  all_goals first
    | exact fun p hp => .inl ⟨p, hp, rfl⟩
    | grind [Pending.held]

/-- A request that is taken in hand was there before, or waited and does no more. -/
theorem _root_.Machine.Act.hands (a : Act i n m s h s' h') (g : (s.pending.map (·.op)).Nodup) :
    ∀ x, h' = some x → x.request.isSome → h = some x ∧ s'.pending = s.pending ∨
      ∃ q ∈ s.pending, q.op = x.op ∧ ∀ p ∈ s'.pending, p.op ≠ x.op := by
  acts a
  case next =>
    have hq := ‹s.pending = _›
    intro x hx _
    cases hx
    rw [hq] at g ⊢
    simp only [List.map_cons, List.nodup_cons, List.mem_map, not_exists, not_and] at g
    exact .inr ⟨_, List.mem_cons_self .., rfl, g.1⟩
  case dropWaiting =>
    intro x hx hr
    split at hx <;> cases hx
    simp at hr
  all_goals grind

/-- If only the operation in hand begins, under `B`, what begins later is newer and has not begun.
-/
theorem _root_.Machine.Act.dates (a : Act i n m s h s' h') {B B' : Nat → Prop}
    (key : ∀ d, B' d → B d ∨
      ∃ x, h = some x ∧ x.request.isSome ∧ x.op = d ∧ h' = none ∧ s'.pending = s.pending)
    (g : (s.pending.map (·.op)).Nodup) (dated : ∀ d, B d → d ≤ s.ticket)
    (pending : ∀ p ∈ s.pending, ¬ B p.op)
    (held : ∀ x, h = some x → x.request.isSome →
      ¬ B x.op ∧ x.op ≤ s.ticket ∧ ∀ p ∈ s.pending, p.op ≠ x.op)
    (waited : ∀ p ∈ s.pending, p.op ≤ s.ticket) :
    (∀ d, B' d → d ≤ s'.ticket) ∧ (∀ p ∈ s'.pending, ¬ B' p.op) ∧
      ∀ x, h' = some x → x.request.isSome →
        ¬ B' x.op ∧ x.op ≤ s'.ticket ∧ ∀ p ∈ s'.pending, p.op ≠ x.op := by
  rw [a.ticket]
  refine ⟨fun d hd => ?_, fun p hp hb => ?_, fun x hx hr => ?_⟩
  · rcases key d hd with h1 | ⟨x, h1, h2, rfl, -⟩
    · exact dated d h1
    · exact (held x h1 h2).2.1
  · rcases key _ hb with h1 | ⟨x, h1, h2, h3, -, h4⟩
    · rcases a.waits p hp with ⟨q, h5, h6⟩ | ⟨x, h5, h6, h7, -⟩
      · exact pending q h5 (h6 ▸ h1)
      · exact (held x h5 h6).1 (h7 ▸ h1)
    · exact (held x h1 h2).2.2 p (h4 ▸ hp) h3.symm
  · rcases a.hands g x hx hr with ⟨h1, h2⟩ | ⟨q, h1, h2, h3⟩
    · obtain ⟨h3, h4⟩ := held x h1 hr
      refine ⟨fun hb => ?_, h2 ▸ h4⟩
      rcases key _ hb with h5 | ⟨y, -, -, -, h5, -⟩
      · exact h3 h5
      · simp [hx] at h5
    refine ⟨fun hb => ?_, h2 ▸ waited q h1, h3⟩
    rcases key _ hb with h4 | ⟨y, -, -, -, h4, -⟩
    · exact pending q h1 (h2 ▸ h4)
    · simp [hx] at h4

theorem Began.act (a : Act i n m s h s' h') (g : (s.pending.map (·.op)).Nodup)
    (hs : ∀ d, started d s'.log = started d s.log)
    (dated : ∀ d, s.Began d → d ≤ s.ticket) (pending : ∀ p ∈ s.pending, ¬ s.Began p.op)
    (held : ∀ x, h = some x → x.request.isSome →
      ¬ s.Began x.op ∧ x.op ≤ s.ticket ∧ ∀ p ∈ s.pending, p.op ≠ x.op)
    (waited : ∀ p ∈ s.pending, p.op ≤ s.ticket) :
    (∀ d, s'.Began d → d ≤ s'.ticket) ∧ (∀ p ∈ s'.pending, ¬ s'.Began p.op) ∧
      ∀ x, h' = some x → x.request.isSome →
        ¬ s'.Began x.op ∧ x.op ≤ s'.ticket ∧ ∀ p ∈ s'.pending, p.op ≠ x.op := by
  refine a.dates ?_ g dated pending held waited
  rintro d (⟨max, ho, hd⟩ | hd)
  · exact (a.goes ho hd).imp (fun h => .inl ⟨max, h⟩) id
  · exact .inl (.inr (hs d ▸ hd))

/-- A dispatch goes on, or it has just begun. -/
theorem _root_.Machine.Act.dispatching (a : Act i n m s h s' h') (k : Sound s) {d max : Nat}
    (ho : s'.op = .dispatch d max) (hd : s'.dropped = false) : s.op = .dispatch d max ∨
      ∃ x, h = some x ∧ x.request = some (.dispatch max) ∧ x.op = d ∧ s'.calls = [] := by
  have k1 : s.op = .none → s.calls = [] := fun h => k.no_calls (by simp [h])
  acts a <;> grind [Free]

theorem halted_dropped (h : s.halted = false) : s.dropped = false := by
  simp only [halted, Bool.or_eq_false_iff] at h; exact h.1.1.2

theorem Listed.act {base : List Entry} (k : Listed base s h) (w : Kinds s h)
    (begins : ∀ op id, s'.log = s.log ++ [.effect (.startCall op id)] → running s.log = s.live ∧
      openCalls (origin base) (later base ++ Machine.durable s.log) = s.history.opened)
    (q : Queued s) (hs : Sound s) (o : InOrder s) (p : Apart s)
    (hd : s.history.opened.Nodup) (hp : ∀ c ∈ s.history.parked, c ∈ s.history.opened)
    (a : Act i n m s h s' h') : Listed base s' h' := by
  rcases a.calls with ⟨es, hl, he⟩ | ⟨op, max, id, rest, ho, hh, hr, hc, rfl, rfl, rfl⟩
  · have same : ∀ d, started d s'.log = started d s.log := fun d => by
      rw [hl, started_append, started_none fun e h => (he e h).2, List.append_nil]
    obtain ⟨h1, h2, h3⟩ := Began.act a p.pendingDistinct same k.dated k.pending k.held
      fun q hq => (p.pending q hq).1
    refine ⟨hl ▸ k.within.append fun e h => (he e h).2, ?_, ?_, ?_, h1, h2, h3,
      fun hn d => (same d).trans (k.new (a.renews hn) d)⟩
    · intro d hd
      rw [same] at hd ⊢
      obtain ⟨calls, h4, h5⟩ := k.lists d hd
      exact ⟨calls, hl ▸ h4.append es, h5⟩
    · intro d max ho hh
      rw [same]
      rcases a.dispatching hs ho (halted_dropped hh) with ho' | ⟨x, hx, h4, rfl, h5⟩
      · obtain ⟨h4, h5, h6⟩ := a.leaves o q hs hd hp ho' ho hh fun id e => by
          have := he (.effect (.startCall d id))
            (by rw [hl] at e; rw [List.append_cancel_left e]; simp)
          simp [Event.isStart] at this
        rw [h5]
        exact (k.next d max ho' h4).imp (fun h => ⟨h.1, h6 h.2⟩) fun h => hl ▸ h.append es
      · refine .inl ⟨?_, h5⟩
        have := (k.held x hx (by simp [h4])).1
        simp only [Began, not_or, Decidable.not_not] at this
        exact this.2
    · intro d max ho hh
      rcases a.dispatching hs ho (halted_dropped hh) with ho' | ⟨x, hx, h4, rfl, -⟩
      · have h4 : s.halted = false := (a.leaves o q hs hd hp ho' ho hh fun id e => by
          have := he (.effect (.startCall d id))
            (by rw [hl] at e; rw [List.append_cancel_left e]; simp)
          simp [Event.isStart] at this).1
        exact hl ▸ asked_append es (k.asked d max ho' h4)
      · exact hl ▸ asked_append es (w.held x hx _ h4)
  · obtain ⟨live, hj⟩ := begins op id rfl
    have hdr := halted_dropped hh
    have hs' : ∀ d, started d (s.log ++ [.effect (.startCall op id)]) =
        started d s.log ++ if op = d then [id] else [] := fun d => by
      by_cases hod : op = d <;> simp [started_append, started, hod]
    have ha := k.asked op max ho hh
    have hu : s.unstarted = id :: rest := unstarted_eq hr.symm
    have first : FirstStart base op (s.log ++ [.effect (.startCall op id)])
        (started op s.log ++ id :: rest) := by
      rcases k.next op max ho hh with ⟨h1, h2⟩ | h1
      · have h3 : s.history.opened = started op s.log ++ id :: rest := by rw [hr, h1, h2]; rfl
        exact ⟨s.log, id, [], rfl, h1, hj.trans h3, h3 ▸ hd⟩
      · exact hu ▸ h1.append _
    refine ⟨k.within.snoc (.inr ⟨op, max, asked_append _ ha, ?_, ?_⟩), ?_, ?_, ?_, ?_, ?_, by simp,
      fun hn => ?_⟩
    · rw [running_append]
      simp only [live, State.live, ho]
      intro x hx
      rcases List.mem_append.mp hx with hx | hx
      · obtain ⟨c, -, rfl⟩ := List.mem_map.mp hx; rfl
      · cases List.mem_singleton.mp hx; rfl
    · rw [running_append]
      simp only [live, State.live, ho, List.length_append, List.length_map, List.length_cons,
        List.length_nil]
      rw [List.countP_eq_length_filter] at hc
      have : 1 ≤ Nat.max 1 max := Nat.le_max_left 1 max
      have : max ≤ Nat.max 1 max := Nat.le_max_right 1 max
      omega
    · intro d hd
      simp only [say, hs'] at hd ⊢
      by_cases hod : op = d
      · subst hod
        exact ⟨_, first, by simp⟩
      · simp only [hod, ite_false, List.append_nil] at hd ⊢
        obtain ⟨calls, h4, h5⟩ := k.lists d hd
        exact ⟨calls, h4.append _, h5⟩
    · intro d max' ho' _
      have ho' : s.op = .dispatch d max' := ho'
      cases ho.symm.trans ho'
      refine .inr ?_
      have : unstarted (({ s with calls := s.calls ++
          [⟨id, false, false, decide (id ∈ s.history.parked), false, 0⟩] } :
            State).say (.startCall op id)) = rest := unstarted_eq (by simp [say, hr])
      rw [this]
      simp only [say, hs', ite_true]
      simpa using first
    · intro d max' ho' _
      have ho' : s.op = .dispatch d max' := ho'
      cases ho.symm.trans ho'
      exact asked_append _ ha
    · rintro d (hd | hd)
      · exact k.dated d (.inl hd)
      · simp only [say, hs'] at hd
        by_cases hod : op = d
        · exact k.dated d (.inl ⟨max, hod ▸ ho, hdr⟩)
        · exact k.dated d (.inr (by simpa [hod] using hd))
    · rintro q hq (hd | hd)
      · exact k.pending q hq (.inl hd)
      · simp only [say, hs'] at hd
        by_cases hod : op = q.op
        · exact k.pending q hq (.inl ⟨max, hod ▸ ho, hdr⟩)
        · exact k.pending q hq (.inr (by simpa [hod] using hd))
    · have := hs.phase
      rw [show s.phase = .new from hn] at this
      simp [this.1.op] at ho

/-- Nothing started yet, so any journal will do. -/
theorem Listed.rebase {base : List Entry} (k : Listed base s h) (hs : Sound s)
    (hp : s.phase = .new) (base' : List Entry) : Listed base' s h where
  within := k.within
  lists := fun d hd => absurd (k.new hp d) hd
  next := fun d max ho => by
    have := hs.phase
    rw [hp] at this
    simp [this.1.op] at ho
  asked := k.asked
  dated := k.dated
  pending := k.pending
  held := k.held
  new := k.new

/-- The journal of the agent, and the calls it lists. -/
def Lists (s : State) (h : Option Held) : Prop :=
  Kinds s h ∧ ∃ base, Journaled base s ∧ Listed base s h

theorem Lists.act (k : Lists s h) (g : Fair s)
    (live : ∀ op id, s'.log = s.log ++ [.effect (.startCall op id)] → running s.log = s.live)
    (a : Act i n m s h s' h') : Lists s' h' := by
  obtain ⟨w, base, j, l⟩ := k
  obtain ⟨base', j', hb⟩ := j.act g.counted g.given a g.sound
  refine ⟨w.act a, base', j', ?_⟩
  have l : Listed base' s h := by
    rcases hb with rfl | hp
    · exact l
    · exact l.rebase g.sound hp _
  have hj : ∀ op id, s'.log = s.log ++ [.effect (.startCall op id)] → running s.log = s.live ∧
      openCalls (origin base') (later base' ++ Machine.durable s.log) = s.history.opened := by
    intro op id e
    refine ⟨live op id e, ?_⟩
    rcases hb with rfl | hp
    · exact j.history.opened.symm
    · have hs := g.sound.phase
      rw [hp] at hs
      rcases a.calls with ⟨es, hl, he⟩ | ⟨op, max, id, rest, ho, -⟩
      · rw [hl] at e
        have := he (.effect (.startCall op id)) (by rw [List.append_cancel_left e]; simp)
        simp [Event.isStart] at this
      · simp [hs.1.op] at ho
  exact l.act w hj g.queued g.sound g.inOrder g.apart g.distinct g.parkedOpen a

/-- An action that takes the answer to a write starts nothing. -/
theorem _root_.Machine.Act.quit (a : Act i n m s h s' h') (hw : s.writing ≠ none)
    (hw' : s'.writing = none) : ∀ op id, s'.log ≠ s.log ++ [.effect (.startCall op id)] := by
  intro op id e
  rcases a.calls with ⟨es, hl, he⟩ | ⟨op, max, id, rest, -, -, -, -, -, -, rfl⟩
  · rw [hl] at e
    have := he (.effect (.startCall op id)) (by rw [List.append_cancel_left e]; simp)
    simp [Event.isStart] at this
  · exact hw hw'

theorem Listed.input {base : List Entry} (k : Listed base s none) (i : Input) {ticket : Nat}
    (ht : s.ticket ≤ ticket)
    (hh : ∀ x, h = some x → x.request.isSome → s.ticket < x.op ∧ x.op ≤ ticket ∧
      ∀ p ∈ s.pending, p.op ≠ x.op) :
    Listed base { s with log := s.log ++ [.input i], ticket := ticket } h := by
  have same : ∀ d, started d (s.log ++ [.input i]) = started d s.log := fun d => by
    simp [started_append, started]
  have began : ∀ d, Began { s with log := s.log ++ [.input i], ticket := ticket } d → s.Began d :=
    fun d h => h.imp id fun h => same d ▸ h
  refine ⟨k.within.append (by simp [Event.isStart]), ?_, ?_, ?_, ?_, ?_, ?_, ?_⟩
  · intro d hd
    simp only [same] at hd ⊢
    exact (k.lists d hd).imp fun _ h => ⟨h.1.append _, h.2⟩
  · intro d max ho hh
    simp only [same]
    exact (k.next d max ho hh).imp id fun h => h.append _
  · exact fun d max ho hh => asked_append _ (k.asked d max ho hh)
  · exact fun d h => Nat.le_trans (k.dated d (began d h)) ht
  · exact fun p hp h => k.pending p hp (began _ h)
  · intro x hx hr
    obtain ⟨h1, h2, h3⟩ := hh x hx hr
    exact ⟨fun h => absurd (k.dated _ (began _ h)) (by omega), h2, h3⟩
  · exact fun hp d => (same d).trans (k.new hp d)

theorem Kinds.input (k : Kinds s none) (i : Input) (ticket : Nat) :
    Kinds { s with log := s.log ++ [.input i], ticket := ticket } none :=
  ⟨by simp, fun p hp => asked_append _ (k.pending p hp), fun op cut h =>
    asked_append _ (k.context op cut h), fun op cut h =>
    (k.call op cut h).imp (asked_append _) (asked_append _), fun x hx he =>
    asked_append _ (k.samples x hx he)⟩

/-- Actions that return nothing start nothing. -/
theorem Lists.silent (a : Acts i n m s h s' h') (k : Lists s h) (g : Fair s)
    (hl : s'.log = s.log) : Lists s' h' := by
  induction a with
  | refl => exact k
  | snoc a b ih =>
    obtain ⟨es, h1, -⟩ := a.returns
    obtain ⟨es', h2, -⟩ := b.returns
    have h3 : es = [] ∧ es' = [] := by
      rw [h2, h1, List.append_assoc] at hl
      simpa using hl
    refine (ih k g (by simp [h1, h3])).act (g.acts a) (fun op id e => ?_) b
    rw [h2, h3.2] at e
    simp at e
  | weaken _ _ _ ih => exact ih k g hl

theorem callEnded_log (dispatch id : Nat) (how : CallEnd) :
    (s.callEnded dispatch id how).log = s.log := by
  unfold callEnded
  repeat' split
  all_goals rfl

/-- What the input brings waits for nothing yet. -/
theorem Good.brought (g : Good s) (hs : ¬ s.Stale i) : ∀ x, i.held = some x →
    x.request.isSome → s.ticket < x.op ∧ x.op ≤ i.ticket.getD s.ticket ∧
      ∀ p ∈ s.pending, p.op ≠ x.op := by
  intro x hx _
  have ht : i.ticket = some x.op := by
    cases i <;> simp only [Input.held, Option.some.injEq, reduceCtorEq] at hx <;> subst hx <;> rfl
  have h1 := Stale.newer hs ht
  refine ⟨h1, by simp [ht], fun p hp e => ?_⟩
  have := (g.apart.pending p hp).1
  omega

theorem Lists.step (k : Lists s none) (t : Tracked s none) (g : Good s) (ch : Chained s)
    (c : i.Counted) : Lists (s.step i) none := by
  have settled : ∀ {t : State}, Good t → Tracked t none → Lists t none → Lists t.settle none :=
    fun gt p l => (gt.settle_held (P := fun t h => Tracked t h ∧ Lists t h) ⟨p, l⟩ fun g p a =>
      ⟨p.1.act g.sound g.queued (by simp) rfl a, p.2.act g (fun _ _ _ => p.1.live) a⟩).2
  rcases step_eq s i with ⟨⟨op, ht, -⟩, h⟩ | ⟨fresh, h⟩ <;> rw [h]
  · obtain ⟨w, base, j, l⟩ := k
    have hi : ∀ d, i ≠ .written d := by rintro d rfl; simp [Input.ticket] at ht
    have k' : Lists { s with log := s.log ++ [.input i] } none :=
      ⟨w.input i s.ticket, base, j.arrive i s.ticket (.inr hi),
        l.input i (Nat.le_refl _) (by simp)⟩
    exact k'.act (i := i) (g.input c s.ticket (.inr hi) (Nat.le_refl _)).toFair
      (fun _ _ e => by simp [say] at e) (.refused .usedTicket)
  · obtain ⟨w, base, j, l⟩ := k
    have w' := w.arrive ch.dated fresh
    have l' : Listed base (s.arrive i) i.held :=
      l.input i (Stale.grows fresh) (g.brought fresh)
    refine settled (g.take c fresh) (t.take g c fresh) ?_
    cases he : i.endsCall with
    | true =>
      cases i <;> simp only [Input.endsCall, Bool.false_eq_true] at he
      obtain ⟨n, m, a⟩ := take_acts g fresh
      exact Lists.silent a ⟨w', base, j.arrive _ _ (.inr (by simp)), l'⟩
        (g.arrive c fresh (.inr (by simp))).toFair (callEnded_log ..)
    | false =>
      have ka : Tracked (s.arrive i) i.held := t.input i _ he (held_brought i s.log _)
      have hl : .input i ∈ (s.arrive i).log := by simp [State.arrive]
      have grow : ∀ {n m : Nat} {t t' : State} {h h' : Option Held}, Act i n m t h t' h' →
          .input i ∈ t.log → .input i ∈ t'.log := fun a h => by
        obtain ⟨es, hl, -⟩ := a.returns
        exact hl ▸ List.mem_append_left _ h
      refine (g.take_ind (P := fun t h => (Tracked t h ∧ .input i ∈ t.log) ∧ Lists t h) c fresh
        (fun hw => ⟨⟨ka, hl⟩, w', base, j.arrive i _ hw, l'⟩) ?_ fun g _ p a =>
          ⟨⟨p.1.1.act g.sound g.queued (fun _ => p.1.2) he a, grow a p.1.2⟩,
            p.2.act g (fun _ _ _ => p.1.1.live) a⟩).2
      intro d v n m t h hi hw a ht
      subst hi
      have ks : Sound (s.arrive (.written d)) := g.sound.arrive _ _
      refine ⟨⟨ka.act ks (g.queued.arrive _ _) (fun _ => hl) he a, grow a hl⟩, w'.act a, base,
        (j.answer hw d _).act a ks.new_writing ht, ?_⟩
      exact l'.act w' (fun op id e => absurd e (a.quit (by simp [State.arrive, hw]) ht op id))
        (g.queued.arrive _ _) ks (g.inOrder.arrive _ _) (g.apart.arrive _ (Stale.grows fresh))
        g.distinct g.parkedOpen a

theorem Lists.new (keepParked : Bool) : Lists (.new keepParked) none := by
  refine ⟨by constructor <;> simp [State.new], [], .empty keepParked, ?_⟩
  constructor <;> simp [State.new, started, EverWithin, Within, running, Began]

/-- `Lists` with what it takes from step to step. -/
def Listing (s : State) : Prop :=
  Answers s none ∧ Tracked s none ∧ Chained s ∧ Lists s none

theorem Listing.new (keepParked : Bool) : Listing (.new keepParked) :=
  ⟨.new _, .new _, .new _, .new _⟩

theorem Listing.step (k : Listing s) (g : Good s) (c : i.Counted) : Listing (s.step i) :=
  ⟨k.1.step g c, k.2.1.step g c, k.2.2.1.step k.1 g c, k.2.2.2.step k.2.1 g k.2.2.1 c⟩

end State
end Machine
