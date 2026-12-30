import Machine.Run

/-!
# After a failed write only the finish is left to write
-/

namespace Machine

open History

/-- The journal did not take a write. -/
def Input.fails : Input → Bool
  | .written .failed | .written .refused => true
  | _ => false

namespace State

/-- After a failure the only write that waits is the finish, and every call was told to stop. -/
def Drained (s : State) : Prop := s.failed = true →
  (∀ w ∈ s.queue, w.next = .finished ∧ ∃ c, w.entries = [.finished c]) ∧
    ∀ c ∈ s.calls, c.ended = false → c.cut = true

variable {i : Input} {n m : Nat} {s s' : State} {h h' : Option Held}

theorem Drained.legal (d : Drained s) (q : Queued s) {items : List Item} {next : Then}
    {rest : List Write} {r : Rule} (hw : s.writing = none) (hq : s.queue = ⟨items, next⟩ :: rest)
    (ha : afterAll s.history items = .error r) : False := by
  cases hf : s.failed with
  | false =>
    obtain ⟨last, c, -⟩ := q.chained hf
    simp only [hq, now, hw, Option.map_none, Option.getD_none] at c
    obtain ⟨t, h1, -⟩ := c
    exact absurd (h1.symm.trans ha) (by simp)
  | true =>
    obtain ⟨-, c, h1⟩ := (d hf).1 ⟨items, next⟩ (by simp [hq])
    unfold afterAll at ha
    rw [show items.map (·.entry) = _ from h1] at ha
    simp [St.all, St.next] at ha

theorem Drained.act (d : Drained s) (q : Queued s) (k : Sound s) (a : Act i n m s h s' h')
    (hi : i.fails = false) : Drained s' := by
  have legal := fun {items next rest r} => d.legal (items := items) (next := next) (rest := rest)
    (r := r) q
  have early : s.phase = .new ∨ s.resume.isSome → s.failed = false := by
    have := k.phase
    rintro (hp | hr)
    · rw [hp] at this; exact this.2.2.2.2.1
    · rw [(k.recovering hr).1] at this; exact this.2.1
  unfold Drained at d ⊢
  acts a
  case lost.journal hj _ _ => rcases hj with hj | hj <;> simp [hj, Input.fails] at hi
  case spawnLost.journal hj _ _ => rcases hj with hj | hj <;> simp [hj, Input.fails] at hi
  case resumeLost.journal hj _ _ => rcases hj with hj | hj <;> simp [hj, Input.fails] at hi
  case finishLost.journal hj _ _ => rcases hj with hj | hj <;> simp [hj, Input.fails] at hi
  case finish hp _ _ =>
    intro hf
    refine ⟨fun w hw => ?_, (d hf).2⟩
    rcases List.mem_append.mp hw with hw | hw
    · exact (d hf).1 w hw
    · cases List.mem_singleton.mp hw
      exact ⟨rfl, s.stop, by simp [Write.entries, show s.failed = true from hf, agent]⟩
  case finishAgain hf _ _ =>
    refine fun _ => ⟨fun w hw => ?_, (d hf).2⟩
    rcases List.mem_append.mp hw with hw | hw
    · exact (d hf).1 w hw
    · cases List.mem_singleton.mp hw
      exact ⟨rfl, s.stop, by simp [Write.entries, hf, agent]⟩
  case spawn => intro hf; exact absurd (hf.symm.trans (early (.inl ‹_›))) (by simp)
  case resumeWrite => intro hf; exact absurd (hf.symm.trans (early (.inr (by simp [*])))) (by simp)
  case startOne hh _ _ => intro hf; simp [halted, show s.failed = true from hf] at hh
  all_goals first
    | exact d
    | exact (legal ‹_› ‹_› ‹_›).elim
    | (intro hf; exact absurd (hf.symm.trans ‹s.failed = false›) (by simp))
    | (intro hf; have := d hf
       simp only [*, List.forall_mem_append, List.forall_mem_cons] at this; simp_all; done)
    | (intro hf; have := d hf; grind [mem_lessWrite])

theorem drained_over (hq : s.queue = []) (hc : s.calls = []) : Drained s := by
  simp [Drained, hq, hc]

theorem drained_loseRest (k : Sound s) (hf : s.failed = true) (hw : s.writing = none) :
    Drained s.loseRest := by
  obtain ⟨t, he, a, h1, h2, -⟩ := walk_loseQueue (i := .deliver) s.queue rfl hf hw
  have hc := (k.acts a).calls
  unfold loseRest
  rw [he]
  simp only [abort, abortCalls_eq, abortSamples, abortOp, sayAll, forgetInterrupts,
    forgetInterrupt, endWaits, finish, enqueue, h2, h1]
  split <;> intro _ <;> refine ⟨by simp [Write.entries, agent], ?_⟩ <;>
  · simp only
    split
    · simp only [List.mem_map]
      rintro _ ⟨c, -, rfl⟩ h
      simp_all
    · rename_i h
      have : t.calls = [] := Classical.byContradiction fun h' => by
        obtain ⟨op, max, ho⟩ := hc h'
        exact h op max (by simp [ho])
      simp [this]

/-- So it is once the kernel has dealt with the failure. -/
theorem Drained.failed (k : Sound s) {w : Writing} (hw : s.writing = some w) {refused : Bool}
    (hi : i = .written (if refused then .refused else .failed)) (hf : s.Fresh i) :
    Drained (s.writeFailed refused) := by
  have idle : w.next.isStart = true ∨ w.next = .finished → s.queue = [] ∧ s.calls = [] := fun h =>
    ⟨k.alone hw h, (k.idle_of (t := w.next) (by simp [thens, hw]) h).calls⟩
  obtain ⟨after, next⟩ := w
  have l : Lost i s next { s with writing := none } :=
    .journal (by cases refused <;> simp [hi]) hf hw
  have rest : ∀ {u : State} {n : Nat}, Act i n 0 s none u none → u.failed = true →
      u.writing = none → Drained u.loseRest := fun a h1 h2 => drained_loseRest (k.act a) h1 h2
  have over : ∀ {u : State}, u.queue = s.queue → u.calls = s.calls →
      next.isStart = true ∨ next = .finished → Drained u := fun h1 h2 h =>
    drained_over (h1.trans (idle h).1) (h2.trans (idle h).2)
  unfold writeFailed
  simp only [hw]
  split
  · exact over rfl rfl (.inl rfl)
  · exact over rfl rfl (.inl rfl)
  · rename_i h1 h2
    unfold lose
    split
    · exact over rfl rfl (.inr rfl)
    · exact over rfl rfl (.inl rfl)
    · refine rest (.spawnLost (t := { s with writing := none }) l ?_) rfl rfl
      cases refused
      · simp [hi]
      · exact absurd rfl (h1 _ rfl)
    · rename_i h3 h4 h5
      refine rest (.lost (t := { s with writing := none }) l ?_ ?_) (by simp [unwritten_eq])
        (by simp [unwritten_eq])
      · cases next <;> simp_all [Then.isStart]
      · simpa using h3

/-- What holds through an input that is no failure, and is restored after one that is. -/
theorem Drained.take (d : Drained s) (g : Good s) (c : i.Counted) :
    Drained ((s.arrive i).take i) := by
  cases hi : i.fails with
  | false =>
    exact g.take_ind (P := fun t _ => Drained t) c (fun _ => d)
      (fun {d' w n m t h} hi' hw a hu => by
        subst hi'
        refine Drained.act (s := s.arrive (.written d')) d (g.queued.arrive _ _)
          (g.sound.arrive _ _) a hi)
      fun gt _ p a => p.act gt.queued gt.sound a hi
  | true =>
    have hf : (s.arrive i).Fresh i := by simp [State.arrive, Fresh]
    have key : ∀ refused, i = .written (if refused then .refused else .failed) →
        Drained ((s.arrive i).writeFailed refused) := by
      intro refused h
      cases hw : s.writing with
      | none =>
        have hw : (s.arrive i).writing = none := hw
        simp only [writeFailed, hw]
        exact d
      | some w => exact .failed (g.sound.arrive _ _ : Sound (s.arrive i)) (w := w) hw h hf
    unfold Input.fails at hi
    split at hi <;> simp only [Bool.false_eq_true] at hi
    · exact key false rfl
    · exact key true rfl

end State
end Machine
