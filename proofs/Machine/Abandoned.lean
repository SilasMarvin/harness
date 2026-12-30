import Machine.Chains
import Machine.Coming
import Machine.Drops
import Machine.Rests
import Machine.Unreported

/-!
# What becomes of the calls of a dispatch that was dropped
-/

namespace Machine

open History

namespace State

variable {i : Input} {n m c : Nat} {s s' t : State} {h h' : Option Held} {D : Nat → Prop}

/-- What is written last for a dispatch, or with a report, leaves no call open. `D` holds of the
tickets of the dispatches. -/
structure Shuts (D : Nat → Prop) (s : State) (h : Option Held) : Prop where
  held : ∀ x, h = some x → D x.op → x.messages = []
  writing : ∀ d, s.op = .writing d → D d → s.failed = false → s.stop ≠ some .shutDown →
    ∀ last, Chain s.now s.queue last → last.opened = []
  reporting : ∀ x, s.op = .reporting x → s.failed = false →
    ∀ last, Chain s.now s.queue last → last.opened = []

/-- What `D` is to hold of. -/
structure Dispatched (D : Nat → Prop) (s : State) : Prop where
  context : ∀ t cut, s.op = .context t cut → ¬ D t
  call : ∀ t cut, s.op = .call t cut → ¬ D t
  samples : ∀ x ∈ s.samples, x.ended = false → ¬ D x.op
  pending : ∀ p ∈ s.pending, D p.op → isDispatch p.request = true

theorem all_snoc {es : List Entry} {e : Entry} {h t : St} (k : St.all (es ++ [e]) h = .ok t) :
    ∃ u, St.all es h = .ok u ∧ u.next e = .ok t := by
  rw [all_append] at k
  split at k
  · exact ⟨_, ‹_›, all_one k⟩
  · simp at k

theorem report_shuts {x : Interrupt} {op : Nat} {text : Bool} {u v : St}
    (k : St.all ((s.reportItems x op text).map (·.entry)) u = .ok v) : v.opened = [] := by
  rw [reportItems, List.map_append] at k
  obtain ⟨w, -, h⟩ := all_snoc k
  simp only [St.next] at h
  split at h
  · simp at h
  · cases h; exact Classical.not_not.mp ‹¬ _›

theorem checkpoint_shuts {c : Ckpt} {u v : St} (k : u.next (.checkpoint c) = .ok v) :
    v.opened = [] := by
  simp only [St.next, St.replace, St.restore, St.finish] at k
  repeat' split at k
  all_goals try (simp at k; done)
  cases k
  simpa using ‹¬ _ ≠ []›

/-- While nothing but records is written, all that waits changes nothing. -/
theorem Queued.last (q : Queued s) (k : Sound s) (hf : s.failed = false)
    (hr : ∀ t ∈ s.thens, t.isRecord = true) {last : St} (c : Chain s.now s.queue last) :
    last = s.history := Chain.unique c (q.unchanged k hf hr)

theorem answers_shut (hn : s.history.opened.Nodup) (hk : s.keeps = false) {v : St}
    (k : St.all (s.answers.map (·.entry)) s.history = .ok v) : v.opened = [] := by
  obtain ⟨t, h1, h2⟩ := answers_legal hn
  cases h1.symm.trans k
  exact List.eq_nil_iff_forall_not_mem.mpr fun c hc => by simp [hk] at h2; simp [h2] at hc

theorem Shuts.held_act (k : Shuts D s h) (d : Dispatched D s) (a : Act i n m s h s' h') :
    ∀ x, h' = some x → D x.op → x.messages = [] := by
  obtain ⟨k1, -, -⟩ := k
  obtain ⟨d1, d2, d3, d4⟩ := d
  acts a
  case next p _ _ _ _ _ =>
    intro x hx hd
    cases hx
    have := d4 p (by simp [*]) hd
    unfold isDispatch at this
    split at this
    · simp [Pending.held, *]
    · simp at this
  all_goals first | exact k1 | try grind

theorem Shuts.writing_act (k : Shuts D s h) (q : Queued s) (g : Sound s)
    (hn : s.history.opened.Nodup) (a : Act i n m s h s' h') :
    ∀ d, s'.op = .writing d → D d → s'.failed = false → s'.stop ≠ some .shutDown →
      ∀ last, Chain s'.now s'.queue last → last.opened = [] := by
  have k1 := k.writing
  have kh := k.held
  have nw : ∀ w, s.writing = some w → s.now = w.after := fun w hw => by simp [now, hw]
  have nn : s.writing = none → s.now = s.history := fun hw => by simp [now, hw]
  have free : s.op = .none → s.phase = .running → ∀ t ∈ s.thens, t.isRecord = true := fun ho hp =>
    g.records_only (.inl hp) (by simp [ho, ending]) (g.no_calls (by simp [ho]))
  have idle : s.phase = .new ∨ s.phase = .starting ∨ s.phase = .closing ∨ s.phase = .over →
      s.op = .none := fun h => by
    have := g.phase
    rcases h with h | h | h | h <;> rw [h] at this <;> exact this.1.op
  have started : ∀ w, s.writing = some w → w.next.isStart = true ∨ w.next = .finished →
      s.op = .none := fun w hw h => (g.idle_of (by simp [thens, hw]) h).op
  have resuming : s.resume.isSome → s.op = .none := fun h =>
    idle (.inr (.inl (g.recovering h).1))
  clear k
  acts a
  case refusedStart hs _ _ hw =>
    have := started _ hw (.inl (by rcases hs with rfl | rfl <;> rfl))
    intro d h1
    simp [this] at h1
  case record =>
    intro d h1 h2 h3 h4 last hc
    obtain ⟨u, h5, h6⟩ := chain_append hc
    simp only [Write.entries, List.map_cons, List.map_nil, St.all, St.next,
      Except.ok.injEq] at h6
    exact h6 ▸ k1 d h1 h2 h3 h4 u h5
  case write hw hq ha =>
    intro d h1 h2 h3 h4 last hc
    exact k1 d h1 h2 h3 h4 last (by rw [nn hw, hq]; exact ⟨_, ha, hc⟩)
  case writeLast hs hp hf ho _ _ hx =>
    intro d h1 h2 h3 h4 last hc
    obtain ⟨u, -, h6⟩ := chain_append hc
    cases h1
    have hm := kh _ rfl h2
    cases hx with
    | push _ h7 => exact absurd hm h7
    | checkpoint => exact checkpoint_shuts (all_one h6)
    | reply _ h7 => simp [hm] at h7
  case answerOpen op max r _ ho hc' hf hs _ =>
    intro d h1 h2 h3 h4 last hc
    obtain ⟨u, h5, h6⟩ := chain_append hc
    have hu := q.last g hf (g.records_only
      (g.phase_of (by simp [ho])) (by simp [ho, ending]) hc') h5
    refine answers_shut hn ?_ (hu ▸ h6)
    have h4 : s.stop ≠ some .shutDown := h4
    unfold keeps
    split
    · rfl
    · rfl
    · exact absurd ‹_› h4
    · rename_i h0
      simp only [h0, Option.isSome_none, Bool.false_eq_true, false_or] at hs
      simp [hs]
  all_goals first
    | exact k1
    | exact fun d h1 h2 h3 h4 last hc => k1 d h1 h2 h3 h4 last (by rw [nw _ ‹_›]; exact hc)
    | (intro d h1; simp at h1; done)
    | (intro d h1 h2 h3; simp at h3; done)
    | (intro d h1; refine k1 d ?_; split at h1 <;> first | exact h1 | simp at h1)
    | exact fun d h1 h2 h3 _ => k1 d h1 h2 h3 (by simp [*])
    | (intro d h1 h2 h3; exfalso; simp_all; done)

theorem Shuts.reporting_act (k : Shuts D s h) (g : Sound s)
    (a : Act i n m s h s' h') :
    ∀ x, s'.op = .reporting x → s'.failed = false →
      ∀ last, Chain s'.now s'.queue last → last.opened = [] := by
  have k1 := k.reporting
  have nw : ∀ w, s.writing = some w → s.now = w.after := fun w hw => by simp [now, hw]
  have nn : s.writing = none → s.now = s.history := fun hw => by simp [now, hw]
  have idle : s.phase = .new ∨ s.phase = .starting ∨ s.phase = .closing ∨ s.phase = .over →
      s.op = .none := fun h => by
    have := g.phase
    rcases h with h | h | h | h <;> rw [h] at this <;> exact this.1.op
  have started : ∀ w, s.writing = some w → w.next.isStart = true ∨ w.next = .finished →
      s.op = .none := fun w hw h => (g.idle_of (by simp [thens, hw]) h).op
  have resuming : s.resume.isSome → s.op = .none := fun h =>
    idle (.inr (.inl (g.recovering h).1))
  clear k
  acts a
  case refusedStart hs _ _ hw =>
    have := started _ hw (.inl (by rcases hs with rfl | rfl <;> rfl))
    intro x h1
    simp [this] at h1
  case record =>
    intro x h1 h3 last hc
    obtain ⟨u, h5, h6⟩ := chain_append hc
    simp only [Write.entries, List.map_cons, List.map_nil, St.all, St.next,
      Except.ok.injEq] at h6
    exact h6 ▸ k1 x h1 h3 u h5
  case write hw hq ha =>
    intro x h1 h3 last hc
    exact k1 x h1 h3 last (by rw [nn hw, hq]; exact ⟨_, ha, hc⟩)
  case report =>
    intro x h1 h3 last hc
    obtain ⟨u, -, h6⟩ := chain_append hc
    exact report_shuts h6
  all_goals first
    | exact k1
    | exact fun x h1 h3 last hc => k1 x h1 h3 last (by rw [nw _ ‹_›]; exact hc)
    | (intro x h1; simp at h1; done)
    | (intro x h1 h3; simp at h3; done)
    | (intro x h1; refine k1 x ?_; split at h1 <;> first | exact h1 | simp at h1)
    | (intro x h1 h3; exfalso; simp_all; done)

theorem Shuts.act (k : Shuts D s h) (d : Dispatched D s) (q : Queued s)
    (g : Sound s) (hn : s.history.opened.Nodup) (a : Act i n m s h s' h') : Shuts D s' h' :=
  ⟨k.held_act d a, k.writing_act q g hn a, k.reporting_act g a⟩

/-- The ticket was brought for a dispatch. -/
def Dispatches (log : List Event) (t : Nat) : Prop := ∃ max, asked log t = some (.dispatch max)

theorem Kinds.dispatched (k : Kinds s h) : Dispatched (Dispatches s.log) s := by
  refine ⟨fun t cut h ⟨m, h1⟩ => ?_, fun t cut h ⟨m, h1⟩ => ?_, fun x hx he ⟨m, h1⟩ => ?_,
    fun p hp ⟨m, h1⟩ => ?_⟩
  · simp [k.context t cut h] at h1
  · rcases k.call t cut h with h2 | h2 <;> simp [h2] at h1
  · simp [k.samples x hx he] at h1
  · rw [k.pending p hp] at h1
    rw [Option.some.inj h1]; rfl

/-! ### The calls of a dispatch that was dropped -/

/-- The dispatch `op` was dropped, and is in progress or waits to begin. -/
def Abandoning (op : Nat) (s : State) : Prop :=
  (∃ max, s.op = .dispatch op max ∧ s.dropped = true) ∨
    ∃ p ∈ s.pending, p.op = op ∧ p.dropped = true

/-- The call `c` was open once the entries `before` were durable. It was answered since, or it is
open yet, for as long as no write failed. -/
def Watched (before : List Entry) (c : Nat) (s : State) : Prop := Failed s.log ∨
  ∃ since, s.coming = before ++ since ∧ ((∃ e ∈ since, e.answers c) ∨
    ∀ last, Chain s.now s.queue last → c ∈ last.opened)

theorem Watched.act {before : List Entry} (k : Watched before c s) (hd : s'.failed = true →
    Failed s'.log) (hi : i.fails = true → s.writing.isSome → Failed s.log)
    (hn : s.phase ≠ .new)
    (hf : s.writing = none → (book s.log).flight = none) (a : Act i n m s h s' h') :
    Watched before c s' := by
  obtain ⟨es, hl, -⟩ := a.returns
  rcases k with k | ⟨since, h1, h2⟩
  · exact .inl (hl ▸ failed_append k es)
  cases hf' : s'.failed with
  | true => exact .inl (hd hf')
  | false =>
    by_cases hk : Failed s.log
    · exact .inl (hl ▸ failed_append hk es)
    · have hi' : i.fails = true → s.writing = none := fun h => by
        cases hw : s.writing with
        | none => rfl
        | some w => exact absurd (hi h (by simp [hw])) hk
      obtain ⟨es, ⟨h3, h4⟩, -⟩ := a.adds hf' hi' hn hf
      refine .inr ⟨since ++ es, by rw [h3, h1, List.append_assoc], ?_⟩
      rcases h2 with ⟨e, he, h2⟩ | h2
      · exact .inl ⟨e, List.mem_append_left _ he, h2⟩
      · by_cases h5 : ∃ e ∈ es, e.answers c
        · obtain ⟨e, he, h5⟩ := h5
          exact .inl ⟨e, List.mem_append_right _ he, h5⟩
        · refine .inr fun last' hc => ?_
          obtain ⟨last, h6, h7⟩ := h4 last' hc
          exact (all_opens h7 (h2 last h6)).resolve_right h5

/-- The call `c` was answered, or is to be by the dispatch `op`, which was dropped. No shutdown that
was recorded leaves it open. -/
def Owed (op : Nat) (before : List Entry) (c : Nat) (s : State) : Prop := Watched before c s ∧
  (Failed s.log ∨ s.stop = some .shutDown ∨
    AnsweredSince before c s.coming ∨ Abandoning op s)

/-- A dispatch that was dropped goes on until its calls have ended. Then it answers what is open. -/
theorem _root_.Machine.Act.abandons (a : Act i n m s h s' h') (g : Sound s)
    (hf : s'.failed = false) {op : Nat} (k : Abandoning op s) :
    Abandoning op s' ∨ ∃ max, s.op = .dispatch op max ∧ s.dropped = true ∧ s.calls = [] ∧
      (s.answers = [] ∨
        s'.log = s.log ∧ ∃ r, s'.queue = s.queue ++ [⟨s.answers, .done op r false⟩]) := by
  have h1 := g.kept
  have h2 := g.dropped
  have h3 := g.done
  have h4 := g.reported
  have h5 : ∀ w, s.writing = some w → w.next ∈ s.thens := fun w hw => by simp [thens, hw]
  clear g
  unfold Abandoning at *
  generalize s.thens = l at *
  acts a
  case returned =>
    rcases k with ⟨max, h6, -⟩ | ⟨p, hp, h6, h7⟩
    · simp [h6]
    · exact .inl (.inr ⟨_, List.mem_map_of_mem (List.mem_filter.mpr ⟨hp, h1 p hp h7⟩),
        by simp [Pending.drop, h6]⟩)
  case nextDropped hp _ _ =>
    rcases k with ⟨max, h6, -⟩ | ⟨p, h6, h7, h8⟩
    · simp [Free, h6] at *
    · rw [hp] at h6
      rcases List.mem_cons.mp h6 with rfl | h6
      · exact .inl (.inl ⟨0, by simp [abandon, h7], trivial⟩)
      · exact .inl (.inr ⟨p, h6, h7, h8⟩)
  case answerOpen ho hc _ _ _ =>
    rcases k with ⟨max, h6, h7⟩ | ⟨p, h6, h7, h8⟩
    · cases ho.symm.trans h6
      exact .inr ⟨_, h6, h7, hc, .inr ⟨trivial, _, rfl⟩⟩
    · exact .inl (.inr ⟨p, h6, h7, h8⟩)
  all_goals try grind [Pending.drop]

theorem keeps_dropped (hs : s.stop ≠ some .shutDown) (hd : s.dropped = true) :
    s.keeps = false := by
  unfold keeps
  split
  · rfl
  · rfl
  · exact absurd ‹_› hs
  · simp [hd]

theorem _root_.Machine.Act.stays_stopped (a : Act i n m s h s' h') {cause : Cause}
    (hs : s.stop = some cause) : s'.stop = some cause := by
  acts a <;> first | exact hs | simp_all

theorem Owed.act {op : Nat} {before : List Entry} (k : Owed op before c s) (q : Queued s)
    (g : Sound s)
    (hd : s'.failed = true → Failed s'.log) (hd0 : s.failed = true → Failed s.log)
    (hi : i.fails = true → s.writing.isSome → Failed s.log)
    (hn : s.phase ≠ .new) (hf : s.writing = none → (book s.log).flight = none)
    (a : Act i n m s h s' h') : Owed op before c s' := by
  have w := k.1.act hd hi hn hf a
  refine ⟨w, ?_⟩
  obtain ⟨es, hl, -⟩ := a.returns
  by_cases hf' : Failed s'.log
  · exact .inl hf'
  have hf0 : ¬ Failed s.log := fun h => hf' (hl ▸ failed_append h es)
  have hf1 : s'.failed = false := by
    cases h : s'.failed with
    | true => exact absurd (hd h) hf'
    | false => rfl
  have hf2 : s.failed = false := by
    cases h : s.failed with
    | true => exact absurd (hd0 h) hf0
    | false => rfl
  have hi' : i.fails = true → s.writing = none := fun h => by
    cases hw : s.writing with
    | none => rfl
    | some w => exact absurd (hi h (by simp [hw])) hf0
  obtain ⟨es', ⟨h3, -⟩, -⟩ := a.adds hf1 hi' hn hf
  have up : AnsweredSince before c s.coming →
      AnsweredSince before c s'.coming :=
    fun ⟨since, h1, e, he, h2⟩ => ⟨since ++ es', by rw [h3, h1, List.append_assoc], e,
      List.mem_append_left _ he, h2⟩
  rcases k.2 with h | h | h | h
  · exact absurd h hf0
  · exact .inr (.inl (a.stays_stopped h))
  · exact .inr (.inr (.inl (up h)))
  rcases a.abandons g hf1 h with h | ⟨max, h4, h5, h6, h7⟩
  · exact .inr (.inr (.inr h))
  rcases k.1 with h8 | ⟨since, h8, h9 | h9⟩
  · exact absurd h8 hf0
  · exact .inr (.inr (.inl (up ⟨since, h8, h9⟩)))
  by_cases hs : s.stop = some .shutDown
  · exact .inr (.inl (a.stays_stopped hs))
  have hc := h9 _ (q.unchanged g hf2 (g.records_only
    (g.phase_of (by simp [h4])) (by simp [h4, ending]) h6))
  have ha : (⟨results [c], s.answerSource⟩ : Item) ∈ s.answers := by
    simp only [answers, List.mem_map, List.mem_filter]
    exact ⟨c, ⟨hc, by simp [keeps_dropped hs h5]⟩, rfl⟩
  rcases h7 with h7 | ⟨h7, r, h10⟩
  · simp [h7] at ha
  · refine .inr (.inr (.inl ⟨since ++ s.answers.map (·.entry), ?_, results [c],
      List.mem_append_right _ (List.mem_map_of_mem ha), by simp [results, Entry.answers]⟩))
    have : s'.coming = s.coming ++ s.answers.map (·.entry) := by
      simp [coming, h7, h10, Write.entries]
    rw [this, h8, List.append_assoc]

end State
end Machine
