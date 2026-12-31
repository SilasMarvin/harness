import Machine.Cleared

/-!
# The reply of a call to the model, and the calls it opens
-/

namespace Machine

open History

/-- The call is open and not parked. -/
def Unparked (c : Nat) (h : St) : Prop := c ∈ h.opened ∧ c ∉ h.parked

theorem stays_unparked {e : Entry} {h t : St} {c : Nat} (k : h.next e = .ok t) (hc : Unparked c h)
    (he : e ≠ .parked c) : Unparked c t ∨ e.answers c := by
  refine Classical.or_iff_not_imp_right.mpr fun ha => ⟨(stays_open k hc.1).resolve_right ha, ?_⟩
  obtain ⟨h1, h2⟩ := hc
  cases e with
  | message m reply =>
    simp only [St.next, St.append] at k
    repeat' split at k
    all_goals try (simp at k; done)
    · simp only [St.answer] at k
      split at k
      · simp at k
      rw [close_eq] at k
      split at k
      · simp at k
      rename_i opened parked hr
      split at hr
      · simp only [Option.some.injEq, Prod.mk.injEq] at hr
        cases k
        simp only [← hr.2, List.mem_filter, not_and]
        exact fun h => absurd h h2
      · simp at hr
    all_goals cases k; simp
  | checkpoint c' => simp [St.next, St.replace, List.ne_nil_of_mem h1] at k
  | interrupted note => simp [St.next, List.ne_nil_of_mem h1] at k
  | parked call =>
    simp only [St.next] at k
    split at k <;> cases k
    have : c ≠ call := fun h => he (by rw [h])
    simp [h2, this]
  | unparked call =>
    simp only [St.next] at k
    split at k <;> cases k
    simp [St.without, h2]
  | _ => cases k; exact h2

theorem all_unparked {es : List Entry} {h t : St} {c : Nat} (k : St.all es h = .ok t)
    (hc : Unparked c h) (he : ∀ e ∈ es, e ≠ .parked c) :
    Unparked c t ∨ ∃ e ∈ es, e.answers c := by
  induction es generalizing h with
  | nil => cases k; exact .inl hc
  | cons e es ih =>
    simp only [St.all] at k
    split at k
    · rename_i s hs
      rcases stays_unparked hs hc (he e (List.mem_cons_self ..)) with h1 | h1
      · exact (ih k h1 fun x hx => he x (List.mem_cons_of_mem _ hx)).imp id
          fun ⟨x, hx, h⟩ => ⟨x, List.mem_cons_of_mem _ hx, h⟩
      · exact .inr ⟨e, List.mem_cons_self .., h1⟩
    · simp at k

/-- A reply of the model opens the calls it asks for. None is parked then. -/
theorem reply_unparked {m : Msg} {h t : St} {c : Nat} (k : h.next (.message m true) = .ok t)
    (hc : c ∈ m.uses) : Unparked c t := by
  simp only [St.next, St.append] at k
  repeat' split at k
  all_goals try (simp at k; done)
  all_goals first
    | (cases k; exact ⟨hc, by simp⟩)
    | (exfalso; simp_all)

/-- `items` hold the reply that the operation `op` got from the model, which asks for `c`. -/
def Replies (op c : Nat) (items : List Item) : Prop :=
  ∃ m, ⟨.message m true, .given op⟩ ∈ items ∧ c ∈ m.uses

namespace State

variable {i : Input} {n m op c : Nat} {s s' t u : State} {h h' : Option Held}

/-- What an action adds to the writes that wait holds a reply only if the action is the last of a
call to the model. -/
theorem _root_.Machine.Act.newReply (a : Act i n m s h s' h') {w : Write}
    (hq : s'.queue = s.queue ++ [w]) (hr : Replies op c w.items) : ∃ r,
      c ∈ r.uses ∧ w = ⟨[⟨.message r true, .given op⟩], .done op (.ok .completed) true⟩ ∧
        s.op = .none ∧ s.phase = .running ∧ s'.op = .writing op := by
  obtain ⟨r, h1, h2⟩ := hr
  acts a
  case writeLast hx =>
    simp only [List.append_cancel_left_eq, List.cons.injEq, and_true] at hq
    subst hq
    cases hx with
    | push => simp [give] at h1
    | checkpoint => simp [carryOn] at h1
    | reply =>
      simp only [List.mem_singleton, Item.mk.injEq, Entry.message.injEq, and_true,
        Source.given.injEq] at h1
      obtain ⟨rfl, rfl⟩ := h1
      exact ⟨_, h2, rfl, ‹_›, ‹_›, rfl⟩
  all_goals first
    | (exfalso; simp at hq; done)
    | (exfalso
       rw [‹s.queue = _ :: _›] at hq
       have := congrArg List.length hq
       simp at this
       try omega
       done)
    | skip
  all_goals
    simp only [List.append_cancel_left_eq, List.cons.injEq, and_true] at hq
    subst hq
    exfalso
    revert h1
    first
      | (simp [agent, give, results, answers]; done)
      | (simp only [reportItems, resumeItems]
         repeat' split
         all_goals simp [agent, give, results])

/-! ### All that is written -/

end State

/-- What was given to the journal, one list for each write. -/
def written (log : List Event) : List (List Item) := log.filterMap fun
  | .effect (.write items) => some items
  | _ => none

theorem written_quiet {log es : List Event} (h : ∀ e ∈ es, e.quiet) :
    written (log ++ es) = written log := by
  simp only [written, List.filterMap_append, List.append_right_eq_self, List.filterMap_eq_nil_iff]
  intro e he
  have := h e he
  unfold Event.quiet at this
  split <;> simp_all

theorem written_input (log : List Event) (i : Input) :
    written (log ++ [.input i]) = written log := by simp [written]

theorem written_write (log : List Event) (items : List Item) :
    written (log ++ [.effect (.write items)]) = written log ++ [items] := by simp [written]

theorem written_split (past rest : List Event) (items : List Item) :
    written (past ++ .effect (.write items) :: rest) = written past ++ items :: written rest := by
  simp [written]

namespace State

variable {i : Input} {n m op c : Nat} {s s' t u : State} {h h' : Option Held}

/-- What was given to the journal or waits to be, one list for each write. -/
def writes (s : State) : List (List Item) := written s.log ++ s.queue.map (·.items)

theorem _root_.Machine.Act.given (a : Act i n m s h s' h') (hf : s'.failed = false)
    (hn : s.phase = .new → s.writing = none) :
    s'.writes = s.writes ∧ (∀ w, s'.queue ≠ s.queue ++ [w]) ∨
      ∃ w, s'.queue = s.queue ++ [w] ∧ s'.writing = s.writing ∧
        s'.writes = s.writes ++ [w.items] := by
  have longer : ∀ (l : List Write) (w : Write), l ≠ l ++ [w] := fun l w h => by
    have := congrArg List.length h; simp at this
  unfold State.writes
  by_cases hw : s'.writing = s.writing
  · obtain ⟨⟨es, hl, hq⟩, -⟩ := a.quiet hw
    rw [hl, written_quiet hq]
    rcases a.queues hf with h1 | ⟨w, h1, -⟩ | ⟨h1, h2⟩
    · exact .inl ⟨by rw [h1], h1 ▸ longer _⟩
    · exact .inr ⟨w, h1, hw, by simp [h1]⟩
    · exact absurd (hw.trans h1) h2
  · left
    rcases a.moves hw hn with
      ⟨w, rest, after, h1, h2, h3, h4, h5, -, -, h7, h8⟩ | ⟨-, h2, -, ⟨es, hl, hq⟩, -, w, h3, -⟩
    · refine ⟨by simp [h7, h8, h2, written_write], fun v hv => ?_⟩
      have := congrArg List.length hv
      simp [h8, h2] at this
      omega
    · rw [hl, written_quiet hq]
      rcases a.queues hf with h | ⟨w, -, h⟩ | ⟨h, -⟩
      · exact ⟨by rw [h], h ▸ longer _⟩
      · exact absurd h hw
      · simp [h3] at h

/-! ### Where the calls are that a reply opened -/

/-- Nothing was done yet about the reply of `op`. It is being written, or it is durable and no other
operation has begun, or the calls it opened are to be answered: by a dispatch that nobody waits for,
or by the finish. -/
def Stage (op : Nat) (s : State) : Prop :=
  (s.op = .writing op ∧ ∀ o r l, .done o r l ∈ s.thens → l = true) ∨ s.landed = some op ∨
    (∃ d max, s.op = .dispatch d max ∧ s.dropped = true ∧ s.calls = []) ∨
      s.phase = .finishing ∧ s.op = .none

/-- Whatever is to be written leaves no call open, but for parked ones. -/
def Bare (s : State) : Prop := ∀ last, Chain s.now s.queue last → ∀ c, ¬ Unparked c last

theorem Bare.of_history (g : Sound s) (q : Queued s) (hf : s.failed = false)
    (hp : s.phase = .running ∨ s.phase = .finishing) (ho : s.op = .none)
    (hh : ∀ c, ¬ Unparked c s.history) : Bare s := fun last hc => by
  rw [q.last g hf (g.records_only hp (by simp [ho, ending]) (g.no_calls (by simp [ho]))) hc]
  exact hh

theorem Stage.calls (k : Stage op s) (g : Sound s) : s.calls = [] := by
  rcases k with ⟨h, -⟩ | h | ⟨_, _, -, -, h⟩ | ⟨-, h⟩
  · exact g.no_calls (by simp [h])
  · exact g.no_calls (by simp [(g.landed (by simp [h])).1])
  · exact h
  · exact g.no_calls (by simp [h])

theorem Stage.phase (k : Stage op s) (g : Sound s) :
    s.phase = .running ∨ s.phase = .finishing := by
  rcases k with ⟨h, -⟩ | h | ⟨_, _, h, -⟩ | ⟨h, -⟩
  · exact g.phase_of (by simp [h])
  · have := g.phase
    cases hp : s.phase <;> rw [hp] at this <;> simp only [InPhase] at this
    case running => exact .inl rfl
    case finishing => exact .inr rfl
    all_goals simp [this.1.landed] at h
  · exact g.phase_of (by simp [h])
  · exact .inr h

/-- What ends a stage, but for another operation that begins: no call is open any more, or what is
written now answers the open ones. -/
def Resolves (s s' : State) : Prop :=
  s'.op = .none ∧ s'.phase = s.phase ∧ (s'.history.opened = [] ∨
      s'.history = s.history ∧ s.answers = []) ∨
    s'.writing = s.writing ∧ s'.history = s.history ∧
      ∃ items next, s'.queue = s.queue ++ [⟨items, next⟩] ∧
        ((∃ x o text, items = s.reportItems x o text) ∨
          (s.op = .none ∨ ∃ d max, s.op = .dispatch d max) ∧
            (items = s.answers ∨ items = s.answers ++ [agent (.finished s.stop)]))

set_option maxHeartbeats 1000000 in
theorem _root_.Machine.Act.stages (a : Act i n m s h s' h') (g : Sound s) (hf : s'.failed = false)
    (k : Stage op s) : Stage op s' ∨ Resolves s s' ∨
      s.landed = some op ∧ i.goesOn = true ∧ (∃ p ∈ s.pending, p.dropped = false) ∧
        s'.log = s.log := by
  have hc := k.calls g
  have hp := k.phase g
  have hl := g.landed
  have fin : s.phase = .finishing → (∀ p ∈ s.pending, p.dropped = true) ∧ s.landed = none :=
    fun h => by
      have := g.phase; rw [h] at this; exact ⟨this.2.2.1, this.2.2.2.2.2.2.1⟩
  have start : ∀ w, s.writing = some w → w.next.isStart = false ∧ w.next ≠ .finished :=
    fun w hw => by
      have := g.phase
      rcases hp with h | h <;> rw [h] at this
      · exact this.2 _ (by simp [thens, hw])
      · exact this.2.1 _ (by simp [thens, hw])
  have dn : ∀ w, s.writing = some w → ∀ o r l, w.next = .done o r l → s.op = .writing o :=
    fun w hw o r l h => g.done o r l (by simp [thens, hw, h])
  have rp : ∀ w, s.writing = some w → ∀ o, w.next = .reported o → s.op = .reporting o :=
    fun w hw o h => g.reported o (by simp [thens, hw, h])
  have rs : s.resume = none := by
    have := g.phase
    rcases hp with h | h <;> rw [h] at this <;> exact this.1
  have hh : s.dropped = true → s.halted = true := fun h => by simp [halted, h]
  unfold Resolves
  clear g
  unfold Stage at *
  acts a
  case report => exact .inr (.inl (.inr ⟨trivial, trivial, _, _, rfl, .inl ⟨_, _, _, rfl⟩⟩))
  all_goals first
    | exact .inl k
    | grind (branches := 14) [Then.isStart]
    | (refine .inl ?_
       rcases k with ⟨h1, h2⟩ | h1 | ⟨d, max, h1, h2, h3⟩ | ⟨h1, h2⟩ <;> simp_all
       done)

end State
end Machine
