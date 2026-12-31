import History.Theorems
import Machine.Answers
import Machine.Before
import Machine.Calls
import Machine.Carried
import Machine.Cleared
import Machine.Deliveries
import Machine.Ended
import Machine.Ends
import Machine.Finishes
import Machine.Founded
import Machine.Limit
import Machine.Over
import Machine.Prompt
import Machine.Refine.Step
import Machine.Reports
import Machine.Rests
import Machine.Sequence
import Machine.Settling
import Machine.Starts
import Machine.Unreported
import Machine.Wakes
import Machine.Window

/-!
# The state machine keeps its promises

The theorems about the translated `step`, for every run: any inputs whatsoever, one after the other,
from `State::new`. The other files of this directory hold the proofs; to know what is proved, read
`Io`, `Trace`, `Asks`, `Outstanding`, `Interrupts`, `Drops`, `Turns`, `Verdicts`, `Enacts`,
`Endings`, `View` and this file.
-/

open Aeneas Aeneas.Std Result
open harness_kernel
open History (Legal legal_nil)
open History.View (entry)

namespace Machine

/-- `g` is the state of the kernel after `run`: each input it was given, with the effects that
`step` returned for it. The fields of `State` are private, so a driver has no other state. -/
inductive Run (keepParked : Bool) : List (io.Input × alloc.vec.Vec io.Effect) → kernel.State → Prop
  | new {g : kernel.State} : kernel.State.new keepParked = ok g → Run keepParked [] g
  | step {run : List (io.Input × alloc.vec.Vec io.Effect)} {g g' : kernel.State} {i : io.Input}
    {out : alloc.vec.Vec io.Effect} :
    Run keepParked run g → kernel.step g i = ok (out, g') → Run keepParked (run ++ [(i, out)]) g'

/-- What passed between the driver and the kernel, oldest first. -/
def View.log (run : List (io.Input × alloc.vec.Vec io.Effect)) : List Event :=
  run.flatMap fun (i, out) => .input (View.input i) :: (View.effects out).map .effect

/-- The bound on a run. A list of the kernel grows with the inputs, and `usize::MAX` is the most it
can hold: so 32 times the inputs, the messages and journal entries in them and the calls these ask
for must not exceed it. -/
def Bounded (log : List Event) : Prop := 32 * size log ≤ Usize.max

variable {keepParked : Bool} {run : List (io.Input × alloc.vec.Vec io.Effect)} {g : kernel.State}

namespace Refine

theorem log_snoc (i : io.Input) (out : alloc.vec.Vec io.Effect) : View.log (run ++ [(i, out)]) =
    View.log run ++ .input (View.input i) :: (View.effects out).map .effect := by
  simp [View.log]

theorem counted (i : io.Input) : (View.input i).Counted := by
  cases i <;> simp [View.input, Input.Counted]
  intro e _
  exact History.Refine.counted e

theorem kept_step (i : io.Input) {log : List Event} (k : State.Kept (between log g))
    (hl : (between log g).log = log) (b : Bounded (log ++ [.input (View.input i)])) :
    ∃ out g', kernel.step g i = ok (out, g') ∧
      between (log ++ .input (View.input i) :: (View.effects out).map .effect) g' =
        (between log g).step (View.input i) := by
  have hr := k.room (counted i)
  have hsize : size (log ++ [.input (View.input i)]) = size log + (View.input i).size := by
    simp [size_append, size]
  unfold Bounded at b
  rw [hsize] at b
  rw [hl] at hr
  have hp := (View.input i).uses_le
  refine step i k.good (counted i) ?_ (fun r h => ?_) (by omega)
  · cases i <;> simp only [View.input, Input.Seeds]
    · rename_i op seed
      have := (State.Input.seed_le (op := op.val) (seed := View.messages seed) (journal := [])).1
      simp only [View.input] at b
      omega
    · rename_i op journal seed
      have := (State.Input.seed_le (op := op.val) (seed := View.messages seed)
        (journal := journal.val.map History.View.entry)).2
      simp only [View.input] at b
      omega
  · have := k.seeded r h
    rw [hl] at this
    omega

/-- The kernel's state after a run is the model's, and what holds of the model after every step
holds of it. -/
theorem _root_.Machine.Run.model {P : State → Prop} (r : Run keepParked run g)
    (b : Bounded (View.log run)) (new : P (.new keepParked))
    (step : ∀ s i, State.Kept s → i.Counted → P s → P (s.step i)) :
    State.Kept (between (View.log run) g) ∧ P (between (View.log run) g) := by
  induction r with
  | new hg =>
    obtain ⟨g', h1, h2⟩ := Refine.new keepParked
    rw [hg, ok.injEq] at h1
    subst h1
    rw [show View.log [] = [] from rfl, h2]
    exact ⟨.new keepParked, new⟩
  | @step run g g' i out r hs ih =>
    rw [log_snoc] at b ⊢
    have b1 : Bounded (View.log run) := by
      unfold Bounded at b ⊢; rw [size_append] at b; omega
    have b2 : Bounded (View.log run ++ [.input (View.input i)]) := by
      unfold Bounded at b ⊢; rw [size_append] at b ⊢; simp only [size] at b ⊢; omega
    obtain ⟨k, p⟩ := ih b1
    obtain ⟨out', g'', h1, h2⟩ := kept_step i k (by simp [between, View.state, View.effects]) b2
    rw [hs, ok.injEq, Prod.mk.injEq] at h1
    obtain ⟨rfl, rfl⟩ := h1
    rw [h2]
    exact ⟨k.step (counted i), step _ _ k (counted i) p⟩

theorem _root_.Machine.Run.kept (r : Run keepParked run g) (b : Bounded (View.log run)) :
    State.Kept (between (View.log run) g) :=
  (r.model (P := fun _ => True) b trivial fun _ _ _ _ _ => trivial).1

@[simp] theorem between_log (log : List Event) : (between log g).log = log := by
  simp [between, View.state, View.effects]

end Refine

/-! ## 1. `step` always returns -/

/-- A new kernel. -/
theorem new_total (keepParked : Bool) : ∃ g, kernel.State.new keepParked = ok g :=
  (Refine.new keepParked).imp fun _ h => h.1

/-- `step` takes any input in any state that a run gives, without a panic, an overflow or a loop
that does not end. -/
theorem step_total (r : Run keepParked run g) (i : io.Input)
    (b : Bounded (View.log run ++ [.input (View.input i)])) :
    ∃ out g', kernel.step g i = ok (out, g') := by
  have b1 : Bounded (View.log run) := by
    unfold Bounded at b ⊢; rw [size_append] at b; omega
  obtain ⟨out, g', h, -⟩ := Refine.kept_step i (r.kept b1) (Refine.between_log _) b
  exact ⟨out, g', h⟩

/-! ## 2. Every write is legal -/

/-- One journal `base` underlies a run, and `replay` accepts it: none for a new agent, that of the
resume for a resumed one. Whatever is handed to the journal may follow `base` and what is durable by
then, and at any time `State::history` is what `replay` gives for all of it. -/
theorem writes_legal (r : Run keepParked run g) (b : Bounded (View.log run)) :
    ∃ base, Continues (View.log run) base ∧
      (∀ journal : Slice rules.Entry, journal.val.map entry = base →
        ∃ h, rules.replay journal = ok (.Ok h)) ∧
      EachWrite (fun past items => Extends base (durable past ++ items.map (·.entry)))
        (View.log run) ∧
      Extends base (durable (View.log run)) ∧
      ∀ journal : Slice rules.Entry,
        journal.val.map entry = base ++ durable (View.log run) →
        ∃ h, kernel.State.impl.history g = ok h ∧ rules.replay journal = ok (.Ok h) := by
  obtain ⟨base, j⟩ := (r.kept b).good.journaled
  refine ⟨base, by simpa using j.continues, ?_, ?_, by simpa [Extends] using j.legal, ?_⟩
  · rintro journal rfl
    obtain ⟨x, h1, h2⟩ := Refine.replay journal
    obtain ⟨h, h3⟩ := j.bases.1
    cases x with
    | Ok h => exact ⟨h, h1⟩
    | Err e => rw [h3] at h2; simp [History.Refine.replayed] at h2
  · intro past items rest e
    exact (j.writes past items rest (by simpa using e)).2
  · intro journal h
    obtain ⟨x, h1, h2⟩ := Refine.replay journal
    have h3 := j.replays
    simp only [Refine.between_log] at h3
    rw [h, h3] at h2
    refine ⟨g.history, rfl, ?_⟩
    cases x with
    | Ok h =>
      simp only [History.Refine.replayed, Except.ok.injEq] at h2
      rw [h1, History.history_ext h2]
    | Err e => simp [History.Refine.replayed] at h2

/-- So the journal of an agent that never resumed is legal, with each write as it is made. -/
theorem spawned_legal (r : Run keepParked run g) (b : Bounded (View.log run))
    (new : ∀ op journal seed, .input (.resume op journal seed) ∉ View.log run) :
    Legal (durable (View.log run)) ∧
      EachWrite (fun past items => Legal (durable past ++ items.map (·.entry)))
        (View.log run) := by
  obtain ⟨base, h1, -, h2, h3, -⟩ := writes_legal r b
  cases h1 with
  | spawned => exact ⟨h3, h2⟩
  | resumed h => exact absurd h (new _ _ _)

/-- And that of one that resumed a legal journal is legal, from the first entry to the last. -/
theorem resumed_legal (r : Run keepParked run g) (b : Bounded (View.log run))
    (legal : ∀ op journal seed, .input (.resume op journal seed) ∈ View.log run → Legal journal) :
    ∃ base, Continues (View.log run) base ∧ Legal (base ++ durable (View.log run)) ∧
      EachWrite (fun past items => Legal (base ++ durable past ++ items.map (·.entry)))
        (View.log run) := by
  obtain ⟨base, h1, -, h2, h3, -⟩ := writes_legal r b
  have hb : Legal base := by
    cases h1 with
    | spawned => exact legal_nil
    | resumed h => exact legal _ _ _ h
  exact ⟨base, h1, h3.legal hb, fun past items rest e => by
    simp only [List.append_assoc]; exact (h2 past items rest e).legal hb⟩

/-! ## 3. When the kernel writes -/

/-- It has one write unacknowledged at most, writes only the finish after a failure, and nothing
after the finish or once another may run the agent. -/
theorem writes_orderly (r : Run keepParked run g) (b : Bounded (View.log run)) :
    EachWrite Orderly (View.log run) := by
  have o := (r.model b (.new _) fun _ _ k c o => State.Ordered.step o k.good c).2
  simpa using o.disciplined.writes

/-! ## 4. The finish -/

/-- `Stopped` comes right after the first `Stop` of the run, with its cause, and so once at most.
And that first `Stop` has it, unless the finish was due by then: the children had closed, a write
had failed, or the agent was over. -/
theorem stop_recorded (r : Run keepParked run g) (b : Bounded (View.log run)) :
    (∀ past cause rest, View.log run = past ++ .effect (.stopped cause) :: rest →
      ∃ before, past = before ++ [.input (.stop cause)] ∧ ∀ c, .input (.stop c) ∉ before) ∧
    ∀ past cause rest, View.log run = past ++ .input (.stop cause) :: rest →
      (∀ c, .input (.stop c) ∉ past) → (∃ more, rest = .effect (.stopped cause) :: more) ∨
        .input .childrenClosed ∈ past ∨ Failed past ∨
          ∃ journaled, .effect (.over journaled) ∈ past := by
  have k := (r.model (P := fun s => s.Ordered ∧ s.Stops) b ⟨.new _, .new _⟩
    fun _ _ k c p => ⟨p.1.step k.good c, p.2.step p.1 k.good c⟩).2.2
  exact ⟨by simpa using k.told, by simpa using k.first⟩

/-- `Finished` names the recorded stop. Unless a write failed before, the calls that are open after
it are parked, the agent keeps parked calls, and it was not stopped or only shut down. -/
theorem finish_closes (r : Run keepParked run g) (b : Bounded (View.log run)) :
    ∃ base, Continues (View.log run) base ∧
      EachWrite (Finishing keepParked base) (View.log run) := by
  obtain ⟨base, j, w⟩ := (r.model (P := fun s => s.Ordered ∧ s.Finishes keepParked) b
    ⟨.new _, .new _⟩ fun _ _ k c p => ⟨p.1.step k.good c, p.2.step p.1 k.good c⟩).2.2.writes
  exact ⟨base, by simpa using j.continues, by simpa using w⟩

/-! ## 5. One reply for each ticket -/

/-- No ticket is answered twice, and none that was not taken. Once the agent is over, each that was
taken is answered. -/
theorem one_reply (r : Run keepParked run g) (b : Bounded (View.log run)) :
    (replies (View.log run)).Nodup ∧
      (∀ op ∈ replies (View.log run), op ∈ admitted (View.log run)) ∧
      ((∃ journaled, .effect (.over journaled) ∈ View.log run) →
        ∀ op ∈ admitted (View.log run), op ∈ replies (View.log run)) := by
  obtain ⟨k, -, h, a⟩ := r.model
    (P := fun s => s.Ordered ∧ s.Stops ∧ s.Answers none) b ⟨.new _, .new _, .new _⟩
    fun _ _ k c p => ⟨p.1.step k.good c, p.2.1.step p.1 k.good c, p.2.2.step k.good c⟩
  have all := a.all
  simp only [Refine.between_log] at all
  have distinct := List.nodup_iff_count.mp (State.admitted_distinct (View.log run)).1
  refine ⟨List.nodup_iff_count.mpr fun t => ?_, fun op hop => ?_, fun ho op hop => ?_⟩
  · have h1 := all t
    have h2 := distinct t
    rw [List.count_append] at h1
    omega
  · have h1 := all op
    rw [List.count_append] at h1
    exact List.count_pos_iff.mp (by have := List.count_pos_iff.mpr hop; omega)
  · have h1 := all op
    rw [k.good.sound.owes_none (h.begun.done (by simpa using ho)), List.nil_append] at h1
    exact List.count_pos_iff.mp (h1 ▸ List.count_pos_iff.mpr hop)

/-! ## 6. Interrupts -/

/-- `Reported` answers the interrupt whose report is the write in flight, right after that is
acknowledged as durable. The report answers every open call. No interrupt is reported twice, even
in a write that fails. -/
theorem interrupt_reported (r : Run keepParked run g) (b : Bounded (View.log run)) :
    ∃ base, Continues (View.log run) base ∧
      (∀ past op rest, View.log run = past ++ .effect (.reply op (.ok .reported)) :: rest →
        ∃ before items, past = before ++ [.input (.written .durable)] ∧
          inFlight before = some items ∧ Reports base (durable before) op items) ∧
      ∀ op, reports op (View.log run) ≤ 1 := by
  obtain ⟨k, a, p⟩ := r.model (P := fun s => s.Answers none ∧ s.Reported) b ⟨.new _, .new _⟩
    fun _ _ k c p => ⟨p.1.step k.good c, p.2.step k.good c⟩
  obtain ⟨base, h1, -, h2, -⟩ := writes_legal r b
  refine ⟨base, h1, fun past op rest e => ?_, fun op => ?_⟩
  · obtain ⟨before, items, rfl, h3, h4⟩ := p.told past op rest (by simpa using e)
    refine ⟨before, items, rfl, h3, h4.answers ?_⟩
    obtain ⟨front, more, rfl, h5⟩ := inFlight_split h3
    have h6 : durable (front ++ .effect (.write items) :: more) = durable front := by
      rw [durable, List.append_cons, book_aside h5, book_snoc]; rfl
    rw [h6]
    exact h2 front items _ (by rw [e]; simp; rfl)
  · have h3 := p.once op
    have h4 := a.all op
    have h5 := List.nodup_iff_count.mp (State.admitted_distinct (View.log run)).1 op
    have h6 := State.reported_owed (Refine.between (View.log run) g) op
    simp only [Refine.between_log, List.count_append] at h3 h4
    omega

/-- When the write that reports the interrupt `op` is acknowledged as durable, the same step answers
the interrupt `Reported`, first of all. -/
theorem report_answered (r : Run keepParked run g) (b : Bounded (View.log run))
    {past rest : List Event} {items : List Item} {op : Nat} {note : Bool}
    (e : View.log run = past ++ .input (.written .durable) :: rest)
    (f : inFlight past = some items) (h : ⟨.interrupted note, .interrupt op⟩ ∈ items) :
    ∃ more, rest = .effect (.reply op (.ok .reported)) :: more := by
  have k := (r.model (P := fun s => s.Reported ∧ s.Prompt) b ⟨.new _, .new _⟩
    fun _ _ k c p => ⟨p.1.step k.good c, p.2.step p.1 k.good c⟩).2.2
  exact k.prompt past rest items op (by simpa using e) f ⟨_, h, by simp [Item.reports]⟩

/-- An operation is told `Interrupted` only after the report of an interrupt is durable. It learns
of the interrupt that cut it, or else of the one whose report was acknowledged just now. -/
theorem interrupted_learns (r : Run keepParked run g) (b : Bounded (View.log run))
    {past rest : List Event} {op : Nat}
    (e : View.log run = past ++ .effect (.reply op (.error .interrupted)) :: rest) :
    ∃ by_, Learns past op by_ := by
  have k := (r.model (P := State.Interrupting) b (.new _) fun _ _ k c p => p.step k.good c).2
  exact k.ledger.spread.learnt past op rest (by simpa using e)

/-- From the step that accepts the interrupt `a` until somebody is told of it, no second one is
accepted. An interrupt of a delivery is no second one if that was taken after `a` was accepted: it
belongs to the work that follows. The time ends too when all who were to be told were dropped; then
nobody is told of `a` later. -/
theorem one_interrupt (r : Run keepParked run g) (b : Bounded (View.log run))
    {first more : List Event} {a other : Nat} (hf : Before first (View.log run))
    (hm : Before (first ++ more) (View.log run)) (ha : NewlyAccepted first a)
    (ho : Accepted (first ++ more) other) (untold : ¬ ToldOf (first ++ more) a)
    (told : ToldOf (View.log run) a) :
    other = a ∨ Accepted first other ∨ ∃ delivery note,
      brought (View.log run) other = some (.interruptDelivery other delivery note) ∧
        taken first < delivery := by
  have k := (r.model (P := State.Interrupting) b (.new _) fun _ _ k c p => p.step k.good c).2
  have h := k.exclusive.lone first more a other (by simpa using hm) (by simpa using hf) ha ho
  simp only [Refine.between_log] at h
  exact h.resolve_right fun h => h.elim untold fun h => h.2 told

/-- An interrupt that was accepted before the input `i` is answered `Reported`, or `Ignored` once
the work it was to end is over without it. That is so if the policy returned, a stop was recorded, a
write failed, or the policy came to rest: it waits for input, the inbox is open, and no operation is
in progress. By `one_reply` the interrupt is answered at most once, and once the agent is over it is
answered. -/
theorem interrupt_answered (r : Run keepParked run g) (b : Bounded (View.log run))
    {first more rest : List Event} {i : Input} {a : Nat} {reply : Reply}
    (e : View.log run = first ++ .input i :: more ++ .effect (.reply a reply) :: rest)
    (ha : Accepted first a) :
    reply = .ok .reported ∨ reply = .ok .ignored ∧ WorkEnded (first ++ .input i :: more) :=
  (r.model (P := fun s => s.Outside ∧ s.Dismissing) b ⟨.new _, .new _⟩
    fun _ _ k c p => ⟨p.1.step k.good c, p.2.step p.1 k.good c⟩).2.2 first i more a reply rest
      (by simpa using e) ha

/-- A wait for input that is answered on a closed inbox while an interrupt is accepted is told
`Interrupted`. It may be told `Ready` or `Closed` instead only

- while something else is there to report the interrupt: an operation the policy has not dropped is
  in progress, the policy is between the two operations of a step, or another wait has no answer yet
  and is told of another interrupt, or
- when the report of that interrupt is already queued: whatever is said of the interrupt from then
  on is `Reported`, unless a write fails.

This is about a policy that runs: the start is completed, and it has not returned. -/
theorem wait_answered (r : Run keepParked run g) (b : Bounded (View.log run))
    {past rest : List Event} {wait a : Nat} {reply : Reply}
    (e : View.log run = past ++ .effect (.reply wait reply) :: rest)
    (hr : reply = .ok .ready ∨ reply = .error .closed)
    (hw : brought past wait = some (.receive wait .ready))
    (closed : .input .closeInbox ∈ past)
    (started : ∃ op, .effect (.reply op (.ok .completed)) ∈ past)
    (running : .input .returned ∉ past) (ha : Accepted past a) :
    InProgress past ∨ Between past ∨ OtherTold past wait a ∨
      ∀ other, .effect (.reply a other) ∈ View.log run →
        other = .ok .reported ∨ Failed (View.log run) := by
  have k := (r.model (P := State.Waiting) b (.new _) fun _ _ k c p => p.step k.good c).2
  have h := k.heeding past wait reply rest a (by simpa using e) hr hw closed running started ha
  rcases h with (h | h | h) | h
  · exact .inl h
  · exact .inr (.inl h)
  · exact .inr (.inr (.inl h))
  · exact .inr (.inr (.inr fun other h1 => by
      simpa using h.said k.outside.ledger.answers (r := other) (by simpa using h1)))

/-! ## 7. Calls -/

/-- A call is started when the durable entries leave it open, and while it does not run. -/
theorem call_starts (r : Run keepParked run g) (b : Bounded (View.log run)) :
    ∃ base, Continues (View.log run) base ∧ ∀ past dispatch call rest,
      View.log run = past ++ .effect (.startCall dispatch call) :: rest →
        call ∈ History.openCalls (origin base) (later base ++ durable past) ∧
          ∀ other, (other, call) ∉ running past := by
  obtain ⟨-, t, k⟩ := r.model (P := fun s => s.Tracked none ∧ s.Started) b
    ⟨.new _, .new_kernel _⟩ fun _ _ k c p => ⟨p.1.step k.good c, p.2.step k.good c⟩
  obtain ⟨base, j, o⟩ := k.opened
  exact ⟨base, by simpa using j.continues, fun past d c rest e =>
    ⟨o past d c rest (by simpa using e), t.starts past d c rest (by simpa using e)⟩⟩

/-- A result that is written for a call is what the call returned after `StartCall`, or an answer of
the kernel's own, or in a message that the agent itself pushed or was seeded with; and the call does
not run then. The journal holds one result at most for each use of a tool. -/
theorem call_results (r : Run keepParked run g) (b : Bounded (View.log run)) :
    EachWrite (fun past items => ∀ item ∈ items, ∀ call, item.entry.answers call →
        ResultFrom past call item.source ∧ ∀ dispatch, (dispatch, call) ∉ running past)
      (View.log run) ∧
    ∀ past first mid second rest call,
      durable (View.log run) = past ++ first :: mid ++ second :: rest →
        first.answers call → second.answers call → ∃ use ∈ mid, use.uses call := by
  have t := (r.model (P := fun s => s.Tracked none) b (.new _)
    fun _ _ k c p => p.step k.good c).2
  obtain ⟨base, -, -, -, h, -⟩ := writes_legal r b
  refine ⟨by simpa using t.writes, fun past first mid second rest call e h1 h2 => ?_⟩
  rw [e] at h
  exact History.one_result (past := later base ++ past) (by simpa [Extends] using h) h1 h2

/-- The calls that run at any time are those of one dispatch, and no more than it allows, which is
one at least. A parked call counts. -/
theorem calls_limited (r : Run keepParked run g) (b : Bounded (View.log run))
    {past rest : List Event} (e : View.log run = past ++ rest) : running past = [] ∨ ∃ dispatch max,
      asked past dispatch = some (.dispatch max) ∧ (∀ x ∈ running past, x.1 = dispatch) ∧
        (running past).length ≤ Nat.max 1 max := by
  obtain ⟨-, -, -, -, -, base, -, l⟩ := (r.model (P := fun s => s.Listing) b (.new _)
    fun _ _ k c p => p.step k.good c)
  exact l.within past rest (by simpa using e)

/-- The calls of a dispatch start once each, in the order of their tool uses and with none left out:
they are the first of those that were open when the dispatch started one. -/
theorem calls_in_order (r : Run keepParked run g) (b : Bounded (View.log run)) :
    ∃ base, Continues (View.log run) base ∧ ∀ dispatch, started dispatch (View.log run) = [] ∨
      ∃ before call rest, View.log run = before ++ .effect (.startCall dispatch call) :: rest ∧
        started dispatch before = [] ∧ (started dispatch (View.log run)).Nodup ∧
          started dispatch (View.log run) <+:
            History.openCalls (origin base) (later base ++ durable before) := by
  obtain ⟨-, -, -, -, -, base, j, l⟩ := (r.model (P := fun s => s.Listing) b (.new _)
    fun _ _ k c p => p.step k.good c)
  refine ⟨base, by simpa using j.continues, fun d => ?_⟩
  by_cases h : started d (View.log run) = []
  · exact .inl h
  · obtain ⟨calls, ⟨before, call, rest, h1, h2, rfl, h4⟩, h3⟩ := l.lists d (by simpa using h)
    exact .inr ⟨before, call, rest, by simpa using h1, h2, by simpa using h3.sublist.nodup h4,
      by simpa using h3⟩

/-- A dispatch that is dropped before it was answered leaves none of its calls open: each call that
was open when the driver dropped it, or when the policy returned, is answered by an entry that
follows. That entry is durable, or in the write itself, once

- a write finishes the agent, or
- the driver has answered all it was asked for,

unless a write failed or a shutdown was recorded before. An agent that keeps parked calls leaves
those open when it is shut down. -/
theorem dropped_answers (r : Run keepParked run g) (b : Bounded (View.log run)) :
    ∃ base, Continues (View.log run) base ∧ ∀ before i more op,
      View.log run = before ++ .input i :: more → Abandons before op i →
        ∀ call ∈ History.openCalls (origin base) (later base ++ durable before),
          EachWrite (fun past items => before.length < past.length →
            (∃ cause, .finished cause ∈ items.map (·.entry)) → ¬ Failed past →
              recorded past ≠ some .shutDown →
                AnsweredSince (durable before) call (durable past ++ items.map (·.entry)))
            (View.log run) ∧
          (Answered.All (View.log run) → ¬ Failed (View.log run) →
            recorded (View.log run) ≠ some .shutDown →
              AnsweredSince (durable before) call (durable (View.log run))) := by
  obtain ⟨k, o, c⟩ := r.model (P := fun s => s.Owing ∧ s.Clearing) b
    ⟨.new _, .new _⟩ fun _ _ k c p => ⟨p.1.step k.good c, p.2.step k.good c⟩
  obtain ⟨base, j, d⟩ := c.drops
  refine ⟨base, by simpa using j.continues, fun before i more op e h call hc => ?_⟩
  have f := (d before i more op (by simpa using e) h).2 call hc
  refine ⟨fun past items rest e => f.writes past items rest (by simpa using e), fun a h1 h2 => ?_⟩
  simpa using f.rests (o.rests k.good (by simpa using a)) c.outside (by simpa using h1)
    (by simpa using h2)

/-- A call to the model that is dropped, or that the policy returns from, leaves none of the tool
calls open that its reply asks for. `op` may be a step, which is dropped as well while it waits for
its dispatch. The reply may be durable by then, or in flight, or wait to be written. Each call that
it asks for is answered by an entry that follows it. That entry is durable, or in the write itself,
once

- a write finishes the agent, or
- the driver has answered all it was asked for,

unless a write failed before. A shutdown is no exception: no call of the reply was parked. -/
theorem dropped_reply_answers (r : Run keepParked run g) (b : Bounded (View.log run))
    {before more : List Event} {i : Input} {op : Nat}
    (e : View.log run = before ++ .input i :: more) (d : AbandonsCall before op i)
    {past rest : List Event} {items : List Item} {reply : History.Msg} {call : Nat}
    (w : View.log run = past ++ .effect (.write items) :: rest)
    (h : ⟨.message reply true, .given op⟩ ∈ items) (hc : call ∈ reply.uses) :
    EachWrite (fun past' items' => before.length < past'.length → past.length < past'.length →
      (∃ cause, .finished cause ∈ items'.map (·.entry)) → ¬ Failed past' →
        AnsweredSince (durable past ++ items.map (·.entry)) call
          (durable past' ++ items'.map (·.entry))) (View.log run) ∧
    (Answered.All (View.log run) → ¬ Failed (View.log run) →
      AnsweredSince (durable past ++ items.map (·.entry)) call (durable (View.log run))) := by
  obtain ⟨k, o, c⟩ := r.model (P := fun s => s.Owing ∧ s.Redeeming) b
    ⟨.new _, .new _⟩ fun _ _ k c p => ⟨p.1.step k.good c, p.2.step k.good c⟩
  have f := c.drops before i more op (by simpa using e) d
  have writes := c.outside.ordered.disciplined
  refine ⟨fun past' items' rest' e' h1 h2 h3 h4 => ?_, fun a h1 => ?_⟩
  · rcases State.split_append (es := .effect (.write items') :: rest') (e'.symm.trans w) with
      ⟨mid, rfl, -⟩ | ⟨mid, h5, -⟩
    · exact f.finishes writes.writes (by simpa using e') ⟨reply, h, hc⟩ h1 h3 h4
    · simp [h5] at h2
  · simpa using f.rests (o.rests k.good (by simpa using a)) writes (by simpa using h1)
      (by simpa using w) ⟨reply, h, hc⟩

/-! ## 8. Deliveries -/

/-- The deliveries queued are numbered 1, 2, 3 and so on. They are taken in that order, each once
and after it was queued. A wait is told that input is ready only while one is there to take. -/
theorem deliveries_in_order (r : Run keepParked run g) (b : Bounded (View.log run)) :
    (∀ past delivery rest, View.log run = past ++ .effect (.queued delivery) :: rest →
      delivery = queued past + 1) ∧
    (∀ past op delivery rest,
      View.log run = past ++ .effect (.reply op (.ok (.took delivery))) :: rest →
        delivery = taken past + 1 ∧ delivery ≤ queued past) ∧
    ∀ past op rest, View.log run = past ++ .effect (.reply op (.ok .ready)) :: rest →
      taken past < queued past := by
  have k := ((r.model (P := fun s => s.Numbered) b (.new _)
    fun _ _ k c p => p.step k.good c)).2.delivered
  simp only [Refine.between_log] at k
  exact ⟨fun past _ rest e => k past _ rest e, fun past _ _ rest e => k past _ rest e,
    fun past _ rest e => k past _ rest e⟩

/-! ## 9. Progress -/

/-- Once the driver has answered all it was asked for, the kernel waits for nothing but the policy.
If the policy does not run either, the agent never began to, or is over. And an unanswered ticket is
that of a policy that waits for input or of an interrupt no operation has reported yet; after a stop
or a failed write there is none. -/
theorem nothing_stalls (r : Run keepParked run g) (b : Bounded (View.log run))
    (a : Answered.All (View.log run)) :
    ((∀ items, .effect (.write items) ∉ View.log run) ∨ PolicyRuns (View.log run) ∨
      ∃ journaled, .effect (.over journaled) ∈ View.log run) ∧
    ∀ op ∈ admitted (View.log run), op ∉ replies (View.log run) →
      recorded (View.log run) = none ∧ ¬ Failed (View.log run) ∧
        ∃ i, .input i ∈ View.log run ∧ ((∃ how, i = .receive op how) ∨ i.Interrupts op) := by
  obtain ⟨k, o, f⟩ := r.model (P := fun s => s.Owing ∧ s.Finishes keepParked) b
    ⟨.new _, .new _⟩ fun _ _ k c p => ⟨p.1.step k.good c, p.2.step p.1.ordered k.good c⟩
  have h := o.rests k.good (by simpa using a)
  refine ⟨?_, fun op h1 h2 => ?_⟩
  · rcases h.phase with hp | hp | hp
    · obtain ⟨base, j⟩ := k.good.journaled
      exact .inl (by simpa using (j.new hp).2.2)
    · exact .inr (.inl (by simpa using o.runs hp))
    · exact .inr (.inr (by simpa using o.said.over hp))
  · have h3 : op ∈ State.owed (Refine.between (View.log run) g) none := by
      have h4 := o.answers.all op
      rw [Refine.between_log, List.count_append, List.count_eq_zero.mpr h2] at h4
      exact List.count_pos_iff.mp (by have := List.count_pos_iff.mpr h1; omega)
    have waiting := h.owed h3
    have quiet : ¬ _ := fun h => by
      obtain ⟨q1, q2, q3⟩ := o.quieted h
      rcases waiting with ⟨w, hw, -⟩ | ⟨x, hx, -⟩ | ⟨x, hx, -⟩
      · simp [q1] at hw
      · simp [q2] at hx
      · simp [q3] at hx
    simp only [not_or, Option.not_isSome_iff_eq_none] at quiet
    refine ⟨?_, fun hf => ?_, ?_⟩
    · have := f.closing.stop
      rw [quiet.1] at this
      simpa using this.symm
    · rcases o.ordered.disciplined.failed (by simpa using hf) with hf | hf
      · exact quiet.2.1 hf
      · exact quiet.2.2.2.2 hf
    · rcases waiting with hw | hi
      · obtain ⟨how, h⟩ := o.waits op hw
        exact ⟨_, by simpa using h, .inl ⟨how, rfl⟩⟩
      · obtain ⟨i, h, h'⟩ := o.interrupts op hi
        exact ⟨i, by simpa using h, .inr h'⟩

/-- No wakeup is lost. A `Receive` that has no answer after a step is a wait, `Ready` or `Peek`, and
waits for one of two reasons:

- the inbox is open, and everything that was queued was taken, or
- the inbox is closed, an interrupt is accepted, and the driver still owes something: the wait is
  told of the interrupt once a dropped operation has settled, or once the report is durable.

So once the driver has answered all it was asked for, only the first is left. -/
theorem no_lost_wakeup (r : Run keepParked run g) (b : Bounded (View.log run)) {op : Nat}
    {how : Receive} (hb : brought (View.log run) op = some (.receive op how))
    (ha : op ∈ admitted (View.log run)) (hr : op ∉ replies (View.log run)) :
    how ≠ .take ∧
      ((.input .closeInbox ∉ View.log run ∧ taken (View.log run) = queued (View.log run)) ∨
        how = .ready ∧ .input .closeInbox ∈ View.log run ∧
          (∃ interrupt, Accepted (View.log run) interrupt) ∧ ¬ Answered.All (View.log run)) := by
  obtain ⟨k, p⟩ := r.model (P := State.Wakes) b (.new _) fun _ _ k c p => p.step k.good c
  simpa using p.waits k.good (op := op) (how := how) (by simpa using hb) (by simpa using ha)
    (by simpa using hr)

/-- No chain and no call starts once a stop is recorded or a write has failed. -/
theorem nothing_starts (r : Run keepParked run g) (b : Bounded (View.log run))
    {past rest : List Event} {effect : Effect} (e : View.log run = past ++ .effect effect :: rest)
    (h : (∃ op, effect = .run op) ∨ ∃ dispatch call, effect = .startCall dispatch call) :
    recorded past = none ∧ ¬ Failed past := by
  have k := (r.model (P := fun s => s.Ordered ∧ s.Begins) b ⟨.new _, .new _⟩
    fun _ _ k c p => ⟨p.1.step k.good c, p.2.step p.1 k.good c⟩).2.2
  refine k.begins past _ rest (by simpa using e) ?_
  rcases h with ⟨op, rfl⟩ | ⟨d, c, rfl⟩ <;> rfl

/-- After a stop is recorded the kernel asks the driver for no more than this: a constant for each
input before the stop, one thing for each call that runs, and one for each operation or record that
is requested after it. Nothing else adds to it, so a driver that answers what it is asked soon has
nothing left to answer, and `nothing_stalls` says what the agent is then. -/
theorem asks_bounded (r : Run keepParked run g) (b : Bounded (View.log run))
    {past rest : List Event} {cause : History.Cause}
    (e : View.log run = past ++ .effect (.stopped cause) :: rest) :
    asks rest ≤ 26 * steps past + (running past).length + requests rest := by
  obtain ⟨k, o, f, w⟩ := r.model
    (P := fun s => s.Owing ∧ s.Finishes keepParked ∧ s.Winding) b ⟨.new _, .new _, .new _⟩
    fun _ _ k c p => ⟨p.1.step k.good c, p.2.1.step p.1.ordered k.good c,
      p.2.2.step k p.1.tracked p.2.1.closing c⟩
  have hs : (Refine.between (View.log run) g).stop.isSome := by
    rw [f.closing.stop, Refine.between_log, e, recorded_append]
    cases recorded past <;> simp [recorded]
  obtain ⟨past', cause', rest', h1, h2, h3, -, h4⟩ := w hs
  rw [Refine.between_log, e] at h1
  obtain ⟨rfl, -, rfl⟩ := split_unique (p := (·.isStopped)) h1.symm rfl h2 h3
  omega

/-- A stopped agent ends, provided the driver answers what it is asked for and the policy returns.

- While something the kernel asked for is outstanding, there is an input that answers it.
- However the driver behaves, it can give no more answers than this: one for each thing it was asked
  for before the stop, and one for each that `asks_bounded` allows after it.
- Once nothing is outstanding, and the policy has returned or never began to run, `Over` was
  returned. This is about an agent that wrote something. One that is stopped before it is started
  stays as it is. -/
theorem stopped_ends (r : Run keepParked run g) (b : Bounded (View.log run))
    {past rest : List Event} {cause : History.Cause}
    (e : View.log run = past ++ .effect (.stopped cause) :: rest) :
    (¬ Answered.All (View.log run) → ∃ i : Input, i.Answers (View.log run)) ∧
      answers (View.log run) ≤
        asks past + 26 * steps past + (running past).length + requests rest ∧
      (Answered.All (View.log run) → ¬ PolicyRuns (View.log run) →
        (∃ items, .effect (.write items) ∈ View.log run) →
          ∃ journaled, .effect (.over journaled) ∈ View.log run) := by
  refine ⟨can_answer, ?_, fun a p ⟨items, h⟩ => ?_⟩
  · have h1 := answers_asks (View.log run)
    have h2 := asks_bounded r b e
    have h3 : asks (View.log run) = asks past + asks rest := by
      rw [e]; simp [asks, Event.isAsk]
    omega
  · rcases (nothing_stalls r b a).1 with h1 | h1 | h1
    · exact absurd h (h1 items)
    · exact absurd h1 p
    · exact h1

/-! ## 10. What runs is told to stop -/

namespace Refine

theorem telling (r : Run keepParked run g) (b : Bounded (View.log run)) :
    let s := between (View.log run) g
    s.Good ∧ s.Owing ∧ s.Quits ∧ s.Hears ∧ s.Marked none none := by
  obtain ⟨k, o, -, q⟩ := r.model (P := fun s => s.Owing ∧ s.Listing ∧ s.Quits ∧ s.Hears ∧
    s.Marked none none) b ⟨.new _, .new _, .new _, .new _, .new _⟩
    fun _ _ k c ⟨o, l, q, h, m⟩ => ⟨o.step k.good c, l.step k.good c, q.step k.good o.ordered l c,
      h.step k.good o.chained c, m.step k.good o.chained o.answers c⟩
  exact ⟨k.good, o, q⟩

end Refine

/-- Once a stop is recorded or a write has failed, every chain and every call that runs was told to
stop, whether it ran by then or not. -/
theorem told_to_stop (r : Run keepParked run g) (b : Bounded (View.log run))
    (h : recorded (View.log run) ≠ none ∨ Failed (View.log run)) :
    (∀ op, ChainRuns (View.log run) op → op ∈ aborted (View.log run)) ∧
      ∀ x ∈ running (View.log run), x ∈ abortedCalls (View.log run) := by
  obtain ⟨k, o, q, t, -⟩ := Refine.telling r b
  have hh : (Refine.between (View.log run) g).Halting ∨
      (Refine.between (View.log run) g).phase = .over := by
    rcases h with h | h
    · exact .inl (.inl (by rw [q.stop, Refine.between_log]; exact Option.isSome_iff_ne_none.mpr h))
    · exact (o.ordered.disciplined.failed (by simpa using h)).imp (fun h => .inr (.inl h)) id
  have live := o.tracked.live
  rw [Refine.between_log] at live
  rcases hh with hh | hh
  · refine ⟨fun op hr => ?_, fun x hx => ?_⟩
    · simpa using t.aborted q.told hh (op := op) (by simpa using hr)
    · simpa using t.abortedCalls q.told (d := x.1) (id := x.2) (live ▸ hx) (.inl hh)
  · have idle := k.sound.phase
    rw [hh] at idle
    have idle : State.Idle _ := idle.1
    refine ⟨fun op hr => ?_, fun x hx => ?_⟩
    · exact absurd (t.runs op (by simpa using hr))
        (State.chains_none (by simp [idle.op]) (by simp [idle.op]) (by simp [idle.samples]) op)
    · obtain ⟨_, h⟩ := State.live_op (d := x.1) (id := x.2) (live ▸ hx)
      simp [idle.op] at h

/-- After a step that leaves an interrupt accepted and unanswered, every chain and every call that
runs was told to stop. -/
theorem interrupt_stops (r : Run keepParked run g) (b : Bounded (View.log run)) {interrupt : Nat}
    (h : Accepted (View.log run) interrupt) :
    (∀ op, ChainRuns (View.log run) op → op ∈ aborted (View.log run)) ∧
      ∀ x ∈ running (View.log run), x ∈ abortedCalls (View.log run) := by
  obtain ⟨-, o, q, t, -⟩ := Refine.telling r b
  obtain ⟨k, p⟩ := r.model (P := State.Interrupting) b (.new _) fun _ _ k c p => p.step k.good c
  have hh := p.halting k.good (a := interrupt) (by simpa using h)
  have live := o.tracked.live
  rw [Refine.between_log] at live
  refine ⟨fun op hr => ?_, fun x hx => ?_⟩
  · simpa using t.aborted q.told hh (op := op) (by simpa using hr)
  · simpa using t.abortedCalls q.told (d := x.1) (id := x.2) (live ▸ hx) (.inl hh)

/-- Every call that runs for a dispatch that was dropped was told to stop, and every call that runs
once the policy does not. -/
theorem dropped_told (r : Run keepParked run g) (b : Bounded (View.log run)) {dispatch call : Nat}
    (hr : (dispatch, call) ∈ running (View.log run))
    (h : WasDropped (View.log run) dispatch ∨ ¬ PolicyRuns (View.log run)) :
    (dispatch, call) ∈ abortedCalls (View.log run) := by
  obtain ⟨k, o, q, t, m⟩ := Refine.telling r b
  have live := o.tracked.live
  rw [Refine.between_log] at live
  rw [live] at hr
  obtain ⟨max, ho⟩ := State.live_op hr
  have hd : (Refine.between (View.log run) g).dropped = true := by
    rcases h with h | h
    · exact (m.op _ _ ho (by simpa using h)).resolve_right (by simp)
    · exact k.sound.outlives ho fun hp => h (by simpa using o.runs hp)
  simpa using t.abortedCalls q.told hr (.inr hd)

/-- A chain and a call are told to stop only while they run, and once. They are told the cause of
the stop that is recorded, and `Cancelled` where none is. -/
theorem told_once (r : Run keepParked run g) (b : Bounded (View.log run)) :
    (∀ past op cause rest, View.log run = past ++ .effect (.abort op cause) :: rest →
      ChainRuns past op ∧ op ∉ aborted past ∧ cause = (recorded past).getD .cancelled) ∧
    ∀ past dispatch call cause rest,
      View.log run = past ++ .effect (.abortCall dispatch call cause) :: rest →
        (dispatch, call) ∈ running past ∧ (dispatch, call) ∉ abortedCalls past ∧
          cause = (recorded past).getD .cancelled := by
  have k := (Refine.telling r b).2.2.1.once.right
  simp only [Refine.between_log] at k
  exact ⟨fun past _ _ rest e => k past _ rest e, fun past _ _ _ rest e => k past _ rest e⟩

/-! ## 11. Operations -/

/-- Operations run one at a time, in the order in which the policy began them, but for samples. When
an operation shows that it has begun, each one before it was answered, and nothing more is done for
that one: no chain or call of it is started or told to stop, nothing is written for it, and it gets
no second reply. Two samples may run together: there the earlier one was started at least, or
answered. The usage of a sample, a record in the journal, may be written later. -/
theorem one_at_a_time (r : Run keepParked run g) (b : Bounded (View.log run))
    {past rest : List Event} {e : Event} (h : View.log run = past ++ e :: rest)
    {first next : Nat} {request request' : Request} (h1 : Operation (View.log run) first request)
    (h2 : Operation (View.log run) next request') (hlt : first < next) (hb : e.Begins next) :
    first ∈ replies past ∧ (∀ later ∈ e :: rest, ¬ later.IsOf first) ∨
      (request = .sample ∧ request' = .sample) ∧
        (first ∈ replies past ∨ .effect (.run first) ∈ past) := by
  obtain ⟨-, k⟩ := r.model (P := State.Turning) b (.new _) fun _ _ k c p => p.step k.good c
  have k := k.turns.log
  rw [Refine.between_log] at k
  refine (k past e rest h next ⟨_, h2⟩ hb first hlt ⟨_, h1⟩).imp id fun ⟨h3, h4, h5⟩ => ?_
  have h6 := h1.1.symm.trans h3.1
  have h7 := h2.1.symm.trans h4.1
  simp only [Option.some.injEq, Input.begin.injEq, true_and] at h6 h7
  exact ⟨⟨h6, h7⟩, h5⟩

/-- When a dispatch is dropped, or the policy returns from it, each call that is open by then is
answered before an operation begins that was asked for later. The answer is durable by the time that
operation shows it has begun, so `dropped_answers` says which entry it is. There are two exceptions:
a write failed before, or the agent was shut down, which leaves parked calls open. -/
theorem dropped_answers_first (r : Run keepParked run g) (b : Bounded (View.log run)) :
    ∃ base, Continues (View.log run) base ∧ ∀ before i more op,
      View.log run = before ++ .input i :: more → Abandons before op i →
        ∀ call ∈ History.openCalls (origin base) (later base ++ durable before),
          ∀ past e rest next request, View.log run = past ++ e :: rest →
            Operation (View.log run) next request → op < next → e.Begins next →
              Failed past ∨ recorded past = some .shutDown ∨
                AnsweredSince (durable before) call (durable past) := by
  obtain ⟨-, -, -, base, j, d⟩ := r.model (P := State.Preceding) b (.new _)
    fun _ _ k c p => p.step k.good c
  refine ⟨base, by simpa using j.continues, ?_⟩
  intro before i more op h1 h2 call hc past e rest next request h3 h4 hlt hb
  exact ((d before i more op (by simpa using h1) h2).2 call hc).2.2.log past e rest
    (by simpa using h3) next hlt ⟨request, by simpa using h4⟩ hb

/-- The same of the calls that a reply of the model asks for, when the call to the model is dropped
or the policy returns from it: they are answered before an operation begins that was asked for
later. The reply was given to the journal before that. Here a failed write is the only
exception. -/
theorem dropped_reply_answers_first (r : Run keepParked run g) (b : Bounded (View.log run))
    {before more : List Event} {i : Input} {op : Nat}
    (e : View.log run = before ++ .input i :: more) (d : AbandonsCall before op i)
    {past rest : List Event} {items : List Item} {reply : History.Msg} {call : Nat}
    (w : View.log run = past ++ .effect (.write items) :: rest)
    (h : ⟨.message reply true, .given op⟩ ∈ items) (hc : call ∈ reply.uses)
    {past' rest' : List Event} {event : Event} {next : Nat} {request : Request}
    (w' : View.log run = past' ++ event :: rest') (o : Operation (View.log run) next request)
    (hlt : op < next) (hb : event.Begins next) :
    past.length < past'.length ∧ (Failed past' ∨
      AnsweredSince (durable past ++ items.map (·.entry)) call (durable past')) := by
  obtain ⟨-, k⟩ := r.model (P := State.Forestalling) b (.new _) fun _ _ k c p => p.step k.good c
  obtain ⟨al, l⟩ := k.drops before i more op (by simpa using e) d
  have o' : IsOperation (Refine.between (View.log run) g).log next :=
    ⟨request, by simpa using o⟩
  have h1 := (k.turning.turns.log past' event rest' (by simpa using w') next o' hb op hlt
    (al.imp fun _ h => h.1)).resolve_right al.over
  rcases State.split_append (w'.symm.trans w) with ⟨mid, rfl, -⟩ | ⟨mid, -, h2⟩
  · refine ⟨by simp, ?_⟩
    exact (l.log _ event rest' (by simpa using w') next hlt o' hb).imp id
      fun k => k past items mid call rfl ⟨reply, h, hc⟩
  · exact absurd ⟨_, h, by simp, rfl⟩ (h1.2 (.effect (.write items)) (h2 ▸ by simp))

/-- What the reply to an operation says. `base` is the journal the agent continues. The reply is
one of these:

- `Dropped`, once the policy dropped the operation or returned.
- `Closed`, if it is refused as it is asked for, or the policy returned.
- `Journal`, if a write failed, and then none of the following.
- Its own result, if it is a push or a checkpoint.
- `Completed`, if it is a dispatch that found no call open.
- Of the stop, the interrupt and its own result the first that applied when its end was decided. A
  dispatch gets this only if a call was open in the journal when its turn came, whether or not it
  started one.

So a push, a checkpoint, and a dispatch that found no call open are never told `Stopped` or
`Interrupted`. Nothing that came after the end was decided changes the reply, but for a failed
write. -/
theorem reply_names (r : Run keepParked run g) (b : Bounded (View.log run)) :
    ∃ base, Continues (View.log run) base ∧ ∀ (past rest : List Event) (op : Nat) (reply : Reply)
      (request : Request), View.log run = past ++ .effect (.reply op reply) :: rest →
      Operation (View.log run) op request →
      reply = .error .dropped ∧ (.input (.drop op) ∈ past ∨ .input .returned ∈ past) ∨
      reply = .error .closed ∧ (JustAsked past op request ∨ .input .returned ∈ past) ∨
      reply = .error .journal ∧ Failed past ∨
      ¬ Failed past ∧
        (request.isWrite = true ∧ reply.isOwn = true ∨
        (∃ max, request = .dispatch max) ∧ reply = .ok .completed ∧
          (∀ call, .effect (.startCall op call) ∉ past) ∧ FoundNone base past op ∨
        request.isWrite = false ∧ (∀ max, request = .dispatch max → FoundOpen base past op) ∧
          ∃ before after, past = before ++ after ∧ Decided before after op reply ∧
            Names before op reply) := by
  have k := (r.model (P := State.Founding) b (.new _) fun _ _ k c p => p.step k.good c).2
  obtain ⟨base, j, f⟩ := k.founds
  refine ⟨base, by simpa using j.continues, fun past rest op reply request e o => ?_⟩
  have h := k.concluding.decides.log past op reply rest (by simpa using e)
  have back : ∀ {j : Input}, brought past op = some j → j = .begin op request := fun h => by
    have := o.1
    rw [e, brought_more h] at this
    simpa using this
  rcases h with ⟨j, h1, h2⟩ | ⟨q, h1, h⟩
  · exact absurd (back h1) (h2 request)
  obtain rfl : q = request := by simpa using back h1
  rcases h with h | h | h | ⟨nf, h⟩
  · exact .inl h
  · exact .inr (.inl h)
  · exact .inr (.inr (.inl h))
  refine .inr (.inr (.inr ⟨nf, ?_⟩))
  have found := fun max (hq : q = .dispatch max) =>
    f.log past op reply rest max (by simpa using e) (hq ▸ h1)
  have unrun : ∀ max, q = .dispatch max → .effect (.run op) ∉ past := fun max hq hr => by
    have := f.unrun (t := op) (max := max) (by simpa [e] using .inl hr)
    exact this (by simpa [hq] using o.1)
  have named : ∀ {log : List Event} {t : Nat} {r : Reply}, Names log t r →
      r ≠ .error .dropped ∧ r ≠ .error .closed ∧ r ≠ .error .journal := fun h => by
    cases h with
    | own _ _ h => refine ⟨?_, ?_, ?_⟩ <;> rintro rfl <;> cases h
    | _ => simp
  have started : ∀ {before after : List Event} {t : Nat}, past = before ++ after →
      CallsEnded before t → ∃ call, .effect (.startCall t call) ∈ past := fun h k =>
    k.1.imp fun _ hc => h ▸ List.mem_append_left _ hc
  rcases h with (⟨h1, h2⟩ | ⟨h1, before, after, h2, h3, h4⟩) | ⟨⟨max, hq⟩, h1, rfl⟩
  · exact .inl ⟨h1, h2⟩
  · by_cases hq : ∃ max, q = .dispatch max
    · obtain ⟨max, hq⟩ := hq
      rcases found max hq with h | h | h | ⟨h5, -⟩ | ⟨h, h5, -⟩
      · exact absurd h (named h4).1
      · exact absurd h (named h4).2.1
      · exact absurd h (named h4).2.2
      · exact .inr (.inr ⟨h1, fun max' h => h5, before, after, h2, h3, h4⟩)
      · exfalso
        rcases h3 with h3 | ⟨h3 | ⟨-, h3⟩, -⟩
        · exact unrun max hq (h2 ▸ List.mem_append_left _ h3.ran)
        · obtain ⟨c, hc⟩ := started h2 h3; exact h5 c hc
        · exact h3 h
    · exact .inr (.inr ⟨h1, fun max h => absurd ⟨max, h⟩ hq, before, after, h2, h3, h4⟩)
  · rcases found max hq with h | h | h | ⟨-, h2⟩ | ⟨-, h2, h3⟩
    · cases h
    · cases h
    · cases h
    · obtain ⟨c, hc⟩ := h2 rfl; exact absurd hc (h1 c)
    · exact .inr (.inl ⟨⟨max, hq⟩, rfl, h2, h3⟩)

/-! ### 12. What is done, and the end -/

/-- `Completed` is said only of what is done: the entries that enact the request became durable with
the write that the journal acknowledged right before, in the same step. It is said without a write
only where the request needs none: `Stands` lists the four cases. `base` is the journal the agent
continues. -/
theorem completed_durable (r : Run keepParked run g) (b : Bounded (View.log run)) :
    ∃ base, Continues (View.log run) base ∧ ∀ (past rest : List Event) (op : Nat),
      View.log run = past ++ .effect (.reply op (.ok .completed)) :: rest →
        ∃ input, brought past op = some input ∧
          ((∃ items, JustDurable past items ∧ Enacts past op items input) ∨
            Stands base past op input) := by
  have k := (r.model (P := State.Settling) b (.new _) fun _ _ k c p => p.step k.good c).2
  obtain ⟨base, j, p⟩ := k.pledged
  exact ⟨base, by simpa using j.continues, fun past rest op e => p past op rest (by simpa using e)⟩

/-- When the kernel writes `Finished`, all else has ended: the policy returned, the kernel asked
after that to close the children, and they closed; no chain and no call runs. Only if the journal
failed the write of the spawn did no policy run, and no child. -/
theorem finished_last (r : Run keepParked run g) (b : Bounded (View.log run)) :
    EachWrite (fun past items => ∀ cause, .finished cause ∈ items.map (·.entry) → AllEnded past)
      (View.log run) := by
  have k := (r.model (P := State.Ended) b (.new _) fun _ _ k c p => p.step k.good c).2
  simpa [State.FinishesLast] using k.finishes

/-- The kernel says `Over` with `journaled` once `Finished` is durable. It says it without only for
the reasons that `Unfinished` lists. -/
theorem over_finished (r : Run keepParked run g) (b : Bounded (View.log run))
    (past rest : List Event) (journaled : Bool)
    (h : View.log run = past ++ .effect (.over journaled) :: rest) :
    Overs past journaled := by
  have k := (r.model (P := State.Ended) b (.new _) fun _ _ k c p => p.step k.good c).2
  exact k.ending.overs past journaled rest (by simpa using h)

end Machine
