import Machine.Model
import Machine.Trace

/-!
# The steps a step is made of

Every function of the model is a sequence of the actions below, each with what the code has checked
before it (`Machine.Walk` proves this). So a property of all runs needs proof for each action only.

`Act i n m s held s' held'`: while the kernel handles input `i`, `s` becomes `s'`. `held` is a
ticket that is in no field of the state: one that `i` brought, or that an action took from where it
waited and the next one will answer or put elsewhere. `n` and `m` bound what the action adds to the
state and the log: see `Machine.Load`. What `settle` does is the same after every input, and stands
under `.deliver`, which allows the least. Only there is something written.
-/

namespace Machine

open History

/-- The journal did not take a write. -/
def Input.fails : Input → Bool
  | .written .failed | .written .refused => true
  | _ => false

/-- A write of a start. -/
def Then.isStart : Then → Bool
  | .spawned _ | .resumed _ => true
  | _ => false

/-- The write that ends an operation in progress. -/
def Then.isEnd : Then → Bool
  | .done _ _ _ | .reported _ => true
  | _ => false

/-- The write appends a record, and no call or operation in progress waits for it. -/
def Then.isRecord : Then → Bool
  | .sampled _ | .recorded _ => true
  | _ => false

/-- The write is about this call. -/
def Then.isFor (id : Nat) : Then → Bool
  | .call other _ => other = id
  | _ => false

namespace State

/-- What the writes not yet acknowledged are for, oldest first. -/
def thens (s : State) : List Then := (s.writing.map (·.next)).toList ++ s.queue.map (·.next)

/-! ### Closed forms -/

theorem report_some {s : State} {interrupt : Interrupt} (h : s.interrupt = some interrupt)
    (op : Nat) (text : Bool) : s.report op text = { s with
      interrupt := none
      op := .reporting interrupt.op
      landed := none
      served := s.taken
      untold := s.untold ++ [interrupt.op]
      telling := s.telling ++ [op]
      queue := s.queue ++ [⟨s.reportItems interrupt op text, .reported interrupt.op⟩] } := by
  simp [report, h, enqueue]

/-- What `removeSample` finds. -/
theorem found_isSome (op : Nat) (samples : List Sample) (found : Option Sample) :
    (samples.foldl (fun found x => if x.op = op then some x else found) found).isSome =
      (found.isSome || samples.any (·.op = op)) := by
  induction samples generalizing found with
  | nil => simp
  | cons x xs ih => by_cases hx : x.op = op <;> simp [ih, hx]

theorem endSample_eq (s : State) (op : Nat) (reply : Reply) : s.endSample op reply = { s with
    samples := s.samples.filter (·.op ≠ op)
    log := s.log ++ if s.samples.any (·.op = op) then [.effect (.reply op reply)] else [] } := by
  simp only [endSample, removeSample, found_isSome, tell, say, Option.isSome_none, Bool.false_or]
  split <;> simp

/-- A pending operation once `op` is dropped. -/
def _root_.Machine.Pending.drop (op : Nat) (p : Pending) : Pending :=
  if p.op = op then { p with dropped := true } else p

theorem dropWaiting_eq {s : State} {op : Nat} (h1 : ∀ x ∈ s.samples, x.op ≠ op)
    (h2 : op ∉ s.telling) : s.dropWaiting op =
      (s.waits.any (·.op = op) || s.pending.any (fun p => p.op = op ∧ ¬ p.dropped),
        { s with
          waits := s.waits.filter (·.op ≠ op)
          pending := (s.pending.map (Pending.drop op)).filter
            fun p => !p.dropped || isDispatch p.request }) := by
  have hs : s.samples.filter (·.op ≠ op) = s.samples :=
    List.filter_eq_self.mpr (by simpa using h1)
  have ha : s.samples.any (·.op = op) = false := by simpa using h1
  simp only [dropWaiting, removeSample, found_isSome, ha, h2, hs]
  simp
  rfl

theorem abortCalls_eq (s : State) (cause : Cause) : s.abortCalls cause = { s with
    calls := match s.op with
      | .dispatch _ _ => s.calls.map fun c => { c with cut := c.cut || !c.ended }
      | _ => s.calls
    log := s.log ++ match s.op with
      | .dispatch op _ => (s.calls.filter fun c => !c.cut && !c.ended).map fun c =>
          .effect (.abortCall op c.id cause)
      | _ => [] } := by
  unfold abortCalls
  split <;> simp_all [sayAll]

/-- The calls once a write for call `id` is acknowledged or lost. -/
def lessWrite (calls : List Call) (id : Nat) : List Call :=
  (calls.map fun c => if c.id = id then { c with writes := c.writes - 1 } else c).filter
    fun c => !c.ended || decide (c.writes > 0)

theorem mem_lessWrite {calls : List Call} {id : Nat} {c : Call} : c ∈ lessWrite calls id ↔
    ∃ d ∈ calls, c = (if d.id = id then { d with writes := d.writes - 1 } else d) ∧
      (c.ended = false ∨ 0 < c.writes) := by
  simp only [lessWrite, List.mem_filter, List.mem_map, Bool.or_eq_true, Bool.not_eq_true',
    decide_eq_true_eq]
  constructor
  · rintro ⟨⟨d, hd, rfl⟩, h⟩; exact ⟨d, hd, rfl, h⟩
  · rintro ⟨d, hd, rfl, h⟩; exact ⟨⟨d, hd, rfl⟩, h⟩

@[simp] theorem lessWrite_nil (id : Nat) : lessWrite [] id = [] := rfl

theorem unwritten_eq (s : State) (next : Then) : s.unwritten next = { s with
    op := match next with
      | .done _ _ _ | .reported _ => .none
      | _ => s.op
    dropped := match next with
      | .done _ _ _ => false
      | _ => s.dropped
    samples := match next with
      | .sampled op => s.samples.filter (·.op ≠ op)
      | _ => s.samples
    telling := match next with
      | .reported _ => []
      | _ => s.telling
    calls := match next with
      | .call id _ => lessWrite s.calls id
      | _ => s.calls
    log := s.log ++ match next with
      | .done op _ _ => if s.dropped then [] else [.effect (.reply op (.error .journal))]
      | .sampled op =>
        if s.samples.any (·.op = op) then [.effect (.reply op (.error .journal))] else []
      | .recorded op => [.effect (.reply op (.error .journal))]
      | .call _ op => op.toList.map fun op => .effect (.reply op (.error .journal))
      | .reported op => .effect (.reply op (.ok .ignored)) ::
          s.telling.map fun op => .effect (.reply op (.error .journal))
      | _ => [] } := by
  cases next <;>
    simp [unwritten, endOp, endSample_eq, tell, say, sayAll, endReport, wroteForCall, forgetCalls,
      lessWrite]
  rename_i id op
  cases op <;> simp [tellSome, tell, say]

/-- The ticket of the operation in progress. -/
def _root_.Machine.Op.ticket : Op → Option Nat
  | .context op _ | .call op _ | .dispatch op _ | .writing op => some op
  | .none | .reporting _ => none

/-- The waits of `deliver`, one after the other. -/
theorem rouse_all (waits : List Wait) (s : State) : waits.foldl rouse s = { s with
    roused := s.roused ++ if s.resting then
      (waits.filter fun w => decide (w.how = .ready)).map (·.op) else []
    log := s.log ++ waits.map fun w => .effect (.reply w.op (.ok .ready)) } := by
  induction waits generalizing s with
  | nil => simp
  | cons w ws ih =>
    rw [List.foldl_cons, ih]
    cases hr : s.resting <;> cases hw : w.how <;> simp [rouse, tell, say, hr, hw]

theorem deliver_eq (s : State) (h : ¬ (s.inboxClosed ∨ s.queued = maxDelivery)) :
    s.deliver = { s with
      queued := s.queued + 1
      waits := []
      roused := s.roused ++ if s.resting then
        (s.waits.filter fun w => decide (w.how = .ready)).map (·.op) else []
      log := s.log ++ .effect (.queued (s.queued + 1)) ::
        s.waits.map fun w => .effect (.reply w.op (.ok .ready)) } := by
  simp [deliver, h, rouse_all, say]

theorem endWaits_eq (s : State) (e : Error) : s.endWaits e = { s with
    resting := if s.waitsForInput then false else s.resting
    roused := if s.waitsForInput then [] else s.roused
    waits := []
    log := s.log ++ s.waits.map fun w => .effect (.reply w.op (.error e)) } := by
  unfold endWaits
  split <;> simp [sayAll, wake]

/-- The state once the write in flight is durable. -/
def landWrite (s : State) (after : St) : State := { s with history := after, writing := none }

/-- Who rests, and which waits were told, once the policy returned: the waits still there go, and
then the operation in progress. -/
def lastRest (s : State) : Bool × List Nat :=
  let (resting, roused) := if s.waitsForInput then (false, []) else (s.resting, s.roused)
  match s.op.ticket with
  | none => (resting, roused)
  | some op =>
    if op ∈ roused then
      if St.without roused op = [] then (false, []) else (resting, St.without roused op)
    else (resting, roused)

theorem lastRest_resting {s : State} (h : s.lastRest.1 = true) : s.resting = true := by
  unfold lastRest at h
  simp only at h
  repeat' split at h
  all_goals first
    | exact h
    | simp at h

theorem lastRest_roused {s : State} (h : s.lastRest.2 ≠ []) :
    s.roused ≠ [] ∧ s.lastRest.1 = s.resting := by
  unfold lastRest at h ⊢
  cases hw : s.waitsForInput <;> simp only [hw] at h ⊢ <;> cases ho : s.op.ticket <;>
    simp only [ho] at h ⊢
  · exact ⟨h, rfl⟩
  · rename_i op
    by_cases h1 : op ∈ s.roused
    · have h0 : s.roused ≠ [] := List.ne_nil_of_mem h1
      by_cases h2 : St.without s.roused op = [] <;> simp [h1, h2] at h ⊢
      exact h0
    · simp [h1] at h ⊢
      exact h
  · exact absurd rfl h
  · simp at h

theorem mem_dropAll {l : List Pending} {p : Pending} (h : p ∈ dropAll l) :
    ∃ q ∈ l, isDispatch q.request ∧ p = { q with dropped := true } := by
  obtain ⟨q, hq, rfl⟩ := List.mem_map.mp h
  exact ⟨q, (List.mem_filter.mp hq).1, (List.mem_filter.mp hq).2, rfl⟩

theorem dropAll_dropped {l : List Pending} : ∀ p ∈ dropAll l, p.dropped = true := by
  intro p hp
  obtain ⟨q, -, -, rfl⟩ := mem_dropAll hp
  rfl

theorem dropAll_ops (l : List Pending) :
    ((dropAll l).map (·.op)).Sublist (l.map (·.op)) := by
  rw [dropAll, List.map_map]
  exact List.filter_sublist.map _

theorem dropAll_length (l : List Pending) : (dropAll l).length ≤ l.length := by
  rw [dropAll, List.length_map]
  exact List.length_filter_le _ _

/-- The policy returned, and all it waited for is dropped. -/
def leave (s : State) : State :=
  { s with
    phase := .finishing
    landed := none
    inboxClosed := true
    resting := s.lastRest.1
    roused := s.lastRest.2
    waits := []
    pending := dropAll s.pending
    samples := []
    telling := []
    op := match s.op with
      | .context _ _ | .call _ _ => .none
      | op => op
    dropped := match s.op with
      | .dispatch _ _ | .writing _ => true
      | _ => false
    log := s.log ++ ((s.waits.map fun w => .effect (.reply w.op (.error .closed))) ++
      (s.pending.filter (!·.dropped)).map (fun p => .effect (.reply p.op (.error .dropped))) ++
      s.samples.map (fun x => .effect (.reply x.op (.error .dropped))) ++
      s.telling.map (fun op => .effect (.reply op (.error .closed))) ++
      if s.dropped then [] else s.op.ticket.toList.map fun op =>
          .effect (.reply op (.error .dropped))) }

/-- Nothing has been done with the input yet. -/
def Fresh (s : State) (i : Input) : Prop := s.log.getLast? = some (.input i)

/-- What runs is told to stop because of `cause`. -/
def Halts (s : State) (cause : Cause) : Prop := s.stop = some cause ∨
  cause = .cancelled ∧ (s.failed = true ∨ s.interrupt.isSome)

/-- No operation that waits or samples has the ticket `op`. -/
def Unasked (s : State) (op : Nat) : Prop :=
  op ≤ s.ticket ∧ (∀ p ∈ s.pending, p.op ≠ op) ∧ ∀ x ∈ s.samples, x.op ≠ op

/-- Neither has an interrupt, one that cut a sample included. -/
def Unnamed (s : State) (op : Nat) : Prop := s.Unasked op ∧
  (∀ x ∈ s.samples, x.by_ ≠ some op) ∧ (∀ m ∈ s.marks, m.interrupt.op ≠ op) ∧
  s.interrupt.map (·.op) ≠ some op

/-- Nothing beside the operation in progress stands in the way of an operation. -/
def Free (s : State) (request : Request) : Prop :=
  s.op = .none ∧ (s.samples = [] ∨ request = .sample)

end State

open State

/-- A ticket in hand, with the messages it brought, what it asks for if it was pending, and the
interrupt that cut it if it is a sample. -/
structure Held where
  op : Nat
  messages : List Msg
  request : Option Request
  by_ : Option Nat

/-- What a pending operation holds. -/
def Pending.held (p : Pending) : Held where
  op := p.op
  messages := match p.request with
    | .push messages | .checkpoint messages => messages
    | _ => []
  request := some p.request
  by_ := none

/-- What the operation with ticket `held.op` may write, given the messages in hand. The third index:
it is a model reply. -/
inductive Checked (i : Input) (s : State) (held : Held) : List Item → Bool → Prop
  | push {after : St} : held.request = some (.push held.messages) → held.messages ≠ [] →
    checkAll s.history held.messages = .ok after →
    Checked i s held (give held.op held.messages) false
  | checkpoint {after : St} : held.request = some (.checkpoint held.messages) ∨
      i = .contextEnded held.op (.replace held.messages) →
    s.history.next (s.carryOn held.messages) = .ok after →
    Checked i s held [⟨s.carryOn held.messages, .given held.op⟩] false
  | reply {m : Msg} {text : Bool} {after : St} : i = .modelEnded held.op (some m) text →
    m ∈ held.messages → s.history.next (.message m true) = .ok after →
    Checked i s held [⟨.message m true, .given held.op⟩] true

/-- The write for `next` was lost, and `t` is `s` without it: the journal failed it, or the kernel
found that it breaks a rule. -/
inductive Lost (i : Input) (s : State) (next : Then) : State → Prop
  | journal {after : St} : i = .written .failed ∨ i = .written .refused → s.Fresh i →
    s.writing = some ⟨after, next⟩ → Lost i s next { s with writing := none }
  | illegal {items : List Item} {rest : List Write} {r : Rule} : i = .deliver → s.writing = none →
    s.queue = ⟨items, next⟩ :: rest → afterAll s.history items = .error r →
    Lost i s next { s with queue := rest }

def Error.isClosed : Error → Bool
  | .closed => true
  | _ => false

/-- An answer with nothing to it: the actions that give the others say when. -/
def Reply.plain : Reply → Bool
  | .ok .reported | .ok .ready | .ok (.took _) | .error .interrupted => false
  | _ => true

/-- The policy, about to wait for input with no operation in progress, hears of no interrupt that is
pending. -/
def State.Missed (i : Input) (s : State) (op : Nat) : Prop :=
  i = .receive op .ready ∧ s.phase = .running ∧ s.isEngaged = false ∧ s.keepsInterrupt = true

/-- The input is an interrupt. -/
def Input.isInterrupt : Input → Bool
  | .interrupt _ _ | .interruptDelivery _ _ _ => true
  | _ => false

/-- The answers that say something of the agent or of an interrupt. The actions that give them say
when. -/
def Reply.bare : Reply → Bool
  | .ok .completed | .ok .ignored | .error .closed => false
  | r => r.plain

/-- The chain of the operation or sample `op` ended. -/
def Input.ends (op : Nat) : Input → Prop
  | .contextEnded other _ | .modelEnded other _ _ => other = op
  | _ => False

/-- The kernel goes on with its work after any input. The actions of that name the input `.deliver`,
or `.childrenClosed` where none of them hands the journal a write. -/
def Input.goesOn : Input → Bool
  | .deliver | .childrenClosed => true
  | _ => false

/-- The policy no longer waits for an operation, or for any. -/
def Input.drops : Input → Bool
  | .drop _ | .returned => true
  | _ => false

/-- The input may answer the operation `op` at once. -/
def Input.decides (op : Nat) : Input → Bool
  | .begin other _ | .contextEnded other _ | .modelEnded other _ _ => other = op
  | .drop _ | .returned | .deliver | .childrenClosed => true
  | _ => false

/-- The operation is ended by neither a stop nor an interrupt: a push, a checkpoint, and a dispatch
that finds no call open. -/
def Request.isAside : Request → Bool
  | .push _ | .checkpoint _ | .dispatch _ => true
  | _ => false

/-- The operation only writes: a push or a checkpoint. -/
def Request.isWrite : Request → Bool
  | .push _ | .checkpoint _ => true
  | _ => false

/-- What an operation answers that nothing else ended. -/
def Reply.isOwn : Reply → Bool
  | .ok .completed | .error .failed | .error (.invalid _ _) => true
  | _ => false

/-- An operation that is over, or whose turn comes with `request`, may answer `r`: the first that
applies of a failed journal, the stop and its own result. If an interrupt applies, it is reported
instead. -/
def State.Judges (s : State) (request : Option Request) (r : Reply) : Prop :=
  s.failed = true ∧ r = .error .journal ∨ s.failed = false ∧
    ((∃ cause, s.stop = some cause ∧ r = .error (.stopped cause) ∧
      request.any Request.isAside = false) ∨
    r.isOwn = true ∧ (request.any Request.isWrite = true ∨
      (∃ max, request = some (.dispatch max)) ∧ r = .ok .completed ∨
      request.any Request.isAside = false ∧ s.stop = none ∧ s.interrupt = none ∧ s.op = .none))

/-- What was asked for with the ticket in hand is done, and nothing is to be written for it now. -/
inductive State.Through (i : Input) (s : State) (h : Held) : Prop
  /-- The write of the start is durable. -/
  | started : i = .written .durable → h.request = none → s.Through i h
  | context : i = .contextEnded h.op .same → s.Through i h
  /-- The calls of a dispatch ended, and their results are durable. -/
  | calls : i.goesOn = true → h.request = none → s.Through i h
  | dispatch {max : Nat} : i.goesOn = true → h.request = some (.dispatch max) →
    s.history.opened = [] → s.Through i h
  | push : i.goesOn = true → h.request = some (.push []) → s.Through i h

/-- When the ticket in hand may get the answer `r`. -/
structure State.May (i : Input) (s : State) (h : Held) (r : Reply) : Prop where
  closed : r = .error .closed → i.ticket = some h.op ∧ ¬ s.Missed i h.op
  completed : r = .ok .completed → s.phase ≠ .new ∧ s.phase ≠ .starting
  through : r = .ok .completed → s.Through i h
  ignored : r = .ok .ignored → i.isInterrupt = true ∧ i.ticket = some h.op
  begun : ∀ request, i = .begin h.op request → r = .error .closed
  dropped : i.drops = true → r = .error .dropped
  judged : i.goesOn = true ∨ i.ends h.op → s.Judges h.request r

theorem Reply.bare_plain {r : Reply} (h : r.bare = true) : r.plain = true := by
  unfold Reply.bare at h
  split at h <;> first | exact h | simp at h

theorem State.May.of {i : Input} {s : State} {h : Held} {r : Reply}
    (closed : r = .error .closed → i.ticket = some h.op ∧ ¬ s.Missed i h.op)
    (completed : r = .ok .completed → s.phase ≠ .new ∧ s.phase ≠ .starting)
    (through : r = .ok .completed → s.Through i h)
    (ignored : r = .ok .ignored → i.isInterrupt = true ∧ i.ticket = some h.op)
    (hi : i.decides h.op = false ∨ r = .error .closed ∧ i.ticket.isSome) : s.May i h r := by
  refine ⟨closed, completed, through, ignored, ?_, ?_, ?_⟩ <;> rcases hi with hi | ⟨rfl, hi⟩ <;>
    cases i <;>
      simp_all [Input.decides, Input.drops, Input.goesOn, Input.ends, Input.ticket]

theorem State.May.bare {i : Input} {s : State} {h : Held} {r : Reply} (hr : r.bare = true)
    (hi : i.decides h.op = false) : s.May i h r := by
  refine .of ?_ ?_ ?_ ?_ (.inl hi) <;> rintro rfl <;> simp [Reply.bare] at hr

/-- What is said of an operation that the policy dropped. -/
theorem State.May.dropping {i : Input} {s : State} {h : Held} (hi : i.drops = true) :
    s.May i h (.error .dropped) := by
  refine ⟨by simp, by simp, by simp, by simp, ?_, fun _ => rfl, ?_⟩ <;>
    cases i <;> simp [Input.drops, Input.goesOn, Input.ends] at hi ⊢

/-- What is said of one whose turn came, or that is over. -/
theorem State.May.judge {i : Input} {s : State} {h : Held} {r : Reply}
    (hi : i.goesOn = true ∨ i.ends h.op)
    (completed : r = .ok .completed → s.phase ≠ .new ∧ s.phase ≠ .starting)
    (through : r = .ok .completed → s.Through i h) (hj : s.Judges h.request r) : s.May i h r := by
  refine ⟨?_, completed, through, ?_, ?_, ?_, fun _ => hj⟩
  · rintro rfl; simp [Judges, Reply.isOwn] at hj
  · rintro rfl; simp [Judges, Reply.isOwn] at hj
  · rintro request rfl; simp [Input.goesOn, Input.ends] at hi
  · cases i <;> simp [Input.goesOn, Input.ends, Input.drops] at hi ⊢

/-- An operation may learn of an interrupt: its chain ended, or the kernel goes on with its work. -/
def Input.reports : Input → Bool
  | .contextEnded _ _ | .modelEnded _ _ _ => true
  | i => i.goesOn

theorem Input.goesOn_reports {i : Input} (h : i.goesOn = true) : i.reports = true := by
  cases i <;> simp [Input.goesOn, Input.reports] at h ⊢

theorem Input.reports_drops {i : Input} (h : i.reports = true) : i.drops = false := by
  cases i <;> simp [Input.goesOn, Input.reports, Input.drops] at h ⊢

theorem Input.reports_ticket {i : Input} (h : i.reports = true) : i.ticket = none := by
  cases i <;> simp [Input.goesOn, Input.reports, Input.ticket] at h ⊢

inductive Act (i : Input) : Nat → Nat → State → Option Held → State → Option Held → Prop
  -- Answers
  | tell {s : State} {h : Held} (r : Reply) : r.plain = true →
    s.May i h r →
    Act i 0 0 s (some h) (s.tell h.op r) none
  | refused {s : State} (e : Error) : Act i 1 0 s none (s.say (.refused e)) none
  -- Starts
  | spawn {s : State} {h : Held} {after : St} : i = .spawn h.op h.messages →
    s.phase = .new → s.stop = none →
    checkAll s.history h.messages = .ok after →
    Act i 0 0 s (some h) (({ s with phase := .starting } : State).enqueue
      (agent (.spawned false) :: give h.op h.messages) (.spawned h.op)) none
  | resume {s : State} {h : Held} {journal : List Entry} {history : St} {r : Resume} :
    i = .resume h.op journal h.messages → .input i ∈ s.log → s.phase = .new → s.stop = none →
    s.planResume h.op journal h.messages = .ok (history, r) →
    Act i 0 history.opened.length s (some h)
      (({ s with phase := .starting, history := history, resume := some r } : State).sayAll
        (r.recovering.map .recover)) none
  | recovered {s : State} {r : Resume} (call : Nat) : s.resume = some r →
    Act i 0 0 s none
      { s with resume := some { r with recovering := St.without r.recovering call } } none
  | resumeWrite {s : State} {r : Resume} : s.resume = some r → r.recovering = [] →
    Act i 0 0 s none
      (({ s with resume := none } : State).enqueue (resumeItems r) (.resumed r.op)) none
  -- The inbox
  | deliver {s : State} : i = .deliver → s.inboxClosed = false → s.queued ≠ maxDelivery →
    Act i 1 0 s none { s with
      queued := s.queued + 1
      waits := []
      roused := s.roused ++ if s.resting then
        (s.waits.filter fun w => decide (w.how = .ready)).map (·.op) else []
      log := s.log ++ .effect (.queued (s.queued + 1)) ::
        s.waits.map fun w => .effect (.reply w.op (.ok .ready)) } none
  | closeInbox {s : State} : i = .closeInbox → s.inboxClosed = false →
    Act i 0 0 s none (({ s with inboxClosed := true } : State).endWaits .closed) none
  | wait {s : State} {h : Held} (how : Receive) : i = .receive h.op how →
    s.phase = .running → s.failed = false → s.stop = none →
    ¬ s.taken < s.queued ∧ s.inboxClosed = false ∧ how ≠ .take ∨
      how = .ready ∧ s.isEngaged = false ∧ s.keepsInterrupt = true →
    Act i 0 0 s (some h) { s with waits := s.waits ++ [⟨h.op, how⟩] } none
  | ready {s : State} {h : Held} (how : Receive) : i = .receive h.op how →
    s.phase = .running → s.failed = false → s.stop = none →
    s.taken < s.queued → how ≠ .take → ¬ s.Missed i h.op →
    Act i 0 0 s (some h) (({ s with roused := (if how = .ready then [] else s.roused) ++
      if s.resting ∧ how = .ready then [h.op] else [] } : State).tell h.op (.ok .ready)) none
  | rest {s : State} {h : Option Held} : s.phase = .running → s.isEngaged = false →
    s.keepsInterrupt = false → (∀ x, h = some x → i = .receive x.op .ready) →
    h.isSome ∨ i.goesOn = true ∧ s.waitsForInput = true →
    Act i 0 0 s h s.rest h
  | wake {s : State} {h : Option Held} : Act i 0 0 s h s.wake h
  /-- A wait for input is to learn of an interrupt. -/
  | takeWait {s : State} {w : Wait} {rest : List Wait} : i.goesOn = true → s.waits = w :: rest →
    s.phase = .running → s.inboxClosed = true →
    s.interrupt.isSome ∧ s.op = .none ∨ (∃ x, s.op = .reporting x) →
    Act i 0 0 s none { s with waits := rest } (some ⟨w.op, [], none, none⟩)
  | takeDelivery {s : State} {h : Held} : i = .receive h.op .take → s.phase = .running →
    s.taken < s.queued →
    Act i 0 0 s (some h) (({ s.wake with taken := s.taken + 1 } : State).tell h.op
      (.ok (.took (s.taken + 1)))) none
  -- Interrupts
  /-- With what it tells to stop, but for the calls. -/
  | interrupt {s : State} {h : Held} {note : Option Msg} :
    i = .interrupt h.op note ∧ s.untold = [] ∨
      (∃ delivery, i = .interruptDelivery h.op delivery note ∧ s.served < delivery ∧
        delivery ≤ s.taken) →
    s.interrupt = none →
    s.canBeInterrupted = true → s.resting = false → s.phase ≠ .new → checkNote note = .ok () →
    h.messages = note.toList → s.Unnamed h.op →
    Act i 0 0 s (some h) ((({ s with interrupt := some ⟨h.op, note⟩ } : State).abortOp
      .cancelled).abortSamples .cancelled) none
  | mark {s : State} {h : Held} {delivery : Nat} {note : Option Msg} :
    i = .interruptDelivery h.op delivery note → s.canBeInterrupted = true →
    s.taken < delivery → delivery ≤ s.queued → (∀ m ∈ s.marks, m.delivery ≠ delivery) →
    checkNote note = .ok () → h.messages = note.toList → s.Unnamed h.op →
    Act i 0 0 s (some h) { s with marks := s.marks ++ [⟨delivery, ⟨h.op, note⟩⟩] } none
  | markHit {s : State} {m : Mark} {before after : List Mark} : (∃ op, i = .receive op .take) →
    s.marks = before ++ m :: after →
    s.phase = .running → m.delivery = s.taken → s.resting = false → s.interrupt = none →
    Act i 0 0 s none ((({ s with marks := before ++ after, interrupt := some m.interrupt } :
      State).abortOp .cancelled).abortSamples .cancelled) none
  | markMiss {s : State} {m : Mark} {before after : List Mark} : (∃ op, i = .receive op .take) →
    s.marks = before ++ m :: after →
    s.phase = .running → s.interrupt.isSome →
    Act i 0 0 s none
      (({ s with marks := before ++ after } : State).tell m.interrupt.op (.ok .ignored)) none
  | forgetInterrupts {s : State} : s.canBeInterrupted = false →
    Act i 0 0 s none s.forgetInterrupts none
  | forgetUntold {s : State} : Act i 0 0 s none s.forgetUntold none
  -- Stops
  | stop {s : State} {cause : Cause} : i = .stop cause → s.Fresh i → s.stop = none →
    s.phase ≠ .closing →
    s.phase ≠ .over →
    Act i 1 0 s none (({ s with stop := some cause } : State).say (.stopped cause)) none
  | abortOp {s : State} (cause : Cause) : s.Halts cause →
    Act i 0 0 s none (s.abortOp cause) none
  | abortSamples {s : State} (cause : Cause) : s.Halts cause →
    Act i 0 0 s none (s.abortSamples cause) none
  | abortCalls {s : State} (cause : Cause) :
    s.Halts cause ∨ cause = .cancelled ∧ s.dropped = true →
    Act i 0 0 s none (s.abortCalls cause) none
  | endWaits {s : State} (e : Error) : s.canBeInterrupted = false → e.isClosed = false →
    (Reply.error e).plain = true →
    Act i 0 0 s none (s.endWaits e) none
  | stopResume {s : State} {r : Resume} {cause : Cause} : s.resume = some r → s.stop = some cause →
    Act i 1 0 s none ((((({ s with resume := none } : State).say .stopRecovery).tell r.op
      (.error (.stopped cause)))).over false) none
  -- Operations
  | ask {s : State} {op : Nat} {request : Request} : i = .begin op request → s.phase = .running →
    s.Unnamed op →
    Act i 1 0 s (some (Pending.held ⟨op, request, false⟩))
      { s.wake with pending := s.pending ++ [⟨op, request, false⟩] } none
  /-- The oldest pending operation begins. -/
  | next {s : State} {p : Pending} {rest : List Pending} : i.goesOn = true → s.pending = p :: rest →
    p.dropped = false → s.Free p.request →
    Act i 0 0 s none { s with
      pending := rest, landed := none, stepping := decide (p.request = .step) } (some p.held)
  | nextDropped {s : State} {p : Pending} {rest : List Pending} : s.pending = p :: rest →
    p.dropped = true → s.Free p.request → s.failed = false →
    Act i 0 0 s none (({ s with pending := rest } : State).abandon p.op) none
  | nextForgotten {s : State} {p : Pending} {rest : List Pending} : s.pending = p :: rest →
    p.dropped = true → s.Free p.request → s.failed = true →
    Act i 0 0 s none { s with pending := rest } none
  | startContext {s : State} {h : Held} : i.goesOn = true → h.request = some .context →
      s.resting = false → s.phase = .running → s.failed = false → s.stop = none →
      s.interrupt = none →
    s.Free .context → s.landed = none → s.history.opened = [] →
    Act i 0 0 s (some h) (({ s with op := .context h.op false } : State).say (.run h.op)) none
  | startCall {s : State} {h : Held} : i.goesOn = true →
      h.request = some .call ∨ h.request = some .step →
      s.resting = false → s.phase = .running → s.failed = false → s.stop = none →
      s.interrupt = none →
    s.Free .call → s.landed = none → s.history.opened = [] → s.history.turns ≠ maxTurns →
    Act i 0 0 s (some h) (({ s with op := .call h.op false } : State).say (.run h.op)) none
  | startSample {s : State} {h : Held} : i.goesOn = true → h.request = some .sample →
      s.resting = false → s.phase = .running → s.failed = false → s.stop = none →
      s.interrupt = none →
    s.Free .sample → s.landed = none → s.Unasked h.op →
    Act i 0 0 s (some h) (s.startSample h.op) none
  | startDispatch {s : State} {h : Held} (max : Nat) : i.goesOn = true →
      h.request = some (.dispatch max) →
      s.resting = false → s.phase = .running → s.failed = false →
    s.Free (.dispatch max) → s.landed = none → s.history.opened ≠ [] →
    Act i 0 0 s (some h) { s with op := .dispatch h.op max } none
  /-- The chain in progress ended. -/
  | chainEnded {s : State} {op : Nat} {cut : Bool} (messages : List Msg) :
    (∃ how, i = .contextEnded op how ∧ s.op = .context op cut) ∨
      (∃ reply text, i = .modelEnded op reply text ∧ s.op = .call op cut) ∨ i = .drop op →
    s.op = .context op cut ∨ s.op = .call op cut → s.dropped = false →
    (∀ m ∈ messages, (∃ ms, i = .contextEnded op (.replace ms) ∧ m ∈ ms) ∨
      ∃ text, i = .modelEnded op (some m) text) ∧
      (∀ m text, i = .modelEnded op (some m) text → m ∈ messages) →
    Act i 2 0 s none { s with op := .none } (some ⟨op, messages, none, none⟩)
  /-- After a stop, only what was still pending writes. -/
  | writeLast {s : State} {h : Held} {items : List Item} {landed : Bool} :
      h.request.isSome ∧ i.goesOn = true ∨ i.ends h.op →
      s.resting = false → s.stop = none ∧ s.interrupt = none ∨
        h.request.any Request.isWrite = true ∧ landed = false → s.phase = .running →
      s.failed = false →
    s.op = .none → s.samples = [] → s.landed = none → Checked i s h items landed →
    Act i 0 0 s (some h) (s.writeLast h.op items (.ok .completed) landed) none
  | report {s : State} {h : Held} {interrupt : Interrupt} (text : Bool) : i.reports = true →
    s.phase = .running →
    s.failed = false → s.stop = none → s.op = .none → s.dropped = false →
    s.interrupt = some interrupt →
    (text = true → s.history.opened = [] ∧ s.history.turns ≠ maxTurns) →
    (h.by_ = none ∨ h.by_ = some interrupt.op) ∧ h.request.any Request.isAside = false →
    Act i 0 0 s (some h) { s with
      interrupt := none
      op := .reporting interrupt.op
      landed := none
      served := s.taken
      untold := s.untold ++ [interrupt.op]
      telling := s.telling ++ [h.op]
      queue := s.queue ++ [⟨s.reportItems interrupt h.op text, .reported interrupt.op⟩] } none
  -- Samples
  /-- Its reply is not journaled, so it is not in hand. -/
  | takeSample {s : State} {x : Sample} :
    (∃ reply text, i = .modelEnded x.op reply text) → x ∈ s.samples → x.ended = false →
    Act i 2 0 s none { s with samples := s.samples.filter (·.op ≠ x.op) }
      (some ⟨x.op, [], none, x.by_⟩)
  /-- One more is to learn of the interrupt that is being reported. -/
  | tellAlso {s : State} {h : Held} {x : Nat} : i.reports = true → s.phase = .running →
    s.failed = false →
    s.stop = none → s.op = .reporting x →
    h.by_ = none ∧ s.interrupt = none ∧ s.telling ≠ [] ∨ h.by_ = some x →
    Act i 0 0 s (some h) { s with telling := s.telling ++ [h.op] } none
  /-- The interrupt that cut the sample was reported before. -/
  | tellLate {s : State} {h : Held} {x : Nat} : i.reports = true → s.phase = .running →
    s.failed = false →
    s.stop = none → h.by_ = some x → s.interrupt.map (·.op) ≠ some x → s.op ≠ .reporting x →
    Act i 0 0 s (some h) (({ s with untold := St.without s.untold x } : State).tell h.op
      (.error .interrupted)) none
  | recordSample {s : State} {h : Held} : i.ends h.op → s.resting = false → s.phase = .running →
    s.failed = false → s.stop = none → s.op = .none → s.landed = none → s.interrupt = none →
    s.Unasked h.op ∧ h.messages = [] ∧ (∃ m text, i = .modelEnded h.op (some m) text) →
    Act i 1 0 s (some h) (({ s with
      samples := s.samples ++ [⟨h.op, false, none, true⟩] } :
      State).enqueue [⟨.record, .given h.op⟩] (.sampled h.op)) none
  -- Drops
  | dropSample {s : State} {op : Nat} : i = .drop op ∨ i = .returned →
      (∃ x ∈ s.samples, x.op = op) →
    Act i 2 0 s none { s with samples := s.samples.filter (·.op ≠ op) } (some ⟨op, [], none, none⟩)
  | dropTold {s : State} {op : Nat} : i = .drop op ∨ i = .returned → op ∈ s.telling →
    Act i 2 0 s none { s with telling := St.without s.telling op } (some ⟨op, [], none, none⟩)
  | dropWaiting {s : State} {op : Nat} : i = .drop op ∨ i = .returned →
      (∀ x ∈ s.samples, x.op ≠ op) →
    op ∉ s.telling →
    Act i 3 0 s none { s with
      waits := s.waits.filter (·.op ≠ op)
      pending := (s.pending.map (Pending.drop op)).filter
        fun p => !p.dropped || isDispatch p.request }
      (if s.waits.any (·.op = op) || s.pending.any (fun p => p.op = op ∧ ¬ p.dropped) then
        some ⟨op, [], none, none⟩ else none)
  /-- A wait that was told of a delivery, and whose policy never heard of it. -/
  | dropRoused {s : State} {op : Nat} : i = .drop op → op ∈ s.roused →
    Act i 0 0 s none { s with roused := St.without s.roused op } none
  | dropRunning {s : State} {op : Nat} : i = .drop op →
    (∃ max, s.op = .dispatch op max) ∨ s.op = .writing op →
    s.dropped = false → Act i 3 0 s none { s with dropped := true } (some ⟨op, [], none, none⟩)
  | dropLanded {s : State} {op : Nat} : i = .drop op → s.op = .none → s.landed = some op →
    Act i 3 0 s none (s.abandon op) none
  -- Calls
  | startOne {s : State} {op max id : Nat} {rest : List Nat} : i.goesOn = true →
    s.op = .dispatch op max → s.halted = false →
    s.history.opened = s.calls.map (·.id) ++ id :: rest →
    id ∉ s.calls.map (·.id) →
    s.calls.countP (!·.ended) < max ∨ s.calls.countP (!·.ended) = 0 →
    Act i 0 0 s none (({ s with
      calls := s.calls ++ [⟨id, false, false, decide (id ∈ s.history.parked), false, 0⟩] } :
      State).say (.startCall op id)) none
  | callEnded {s : State} {dispatch id max : Nat} {how : CallEnd} {call : Call}
    {before after : List Call} : i = .callEnded dispatch id how →
    s.op = .dispatch dispatch max → s.calls = before ++ call :: after → call.id = id →
    call.ended = false →
    s.callSource call dispatch how = none ∨ s.failed = true →
    Act i 2 0 s none
      ({ s with calls := before ++ { call with ended := true } :: after } : State).forgetCalls none
  | callReturned {s : State} {dispatch id max : Nat} {how : CallEnd} {source : Source}
    {call : Call}
    {before after : List Call} : i = .callEnded dispatch id how →
    s.op = .dispatch dispatch max → s.calls = before ++ call :: after → call.id = id →
    call.ended = false →
    s.callSource call dispatch how = some source → s.failed = false →
    Act i 5 0 s none (({ s with
      calls := before ++ { call with ended := true, writes := call.writes + 1 } :: after } :
      State).enqueue [⟨results [id], source⟩] (.call id none)).forgetCalls none
  | park {s : State} {h : Held} {dispatch id max : Nat} {call : Call}
    {before after : List Call} :
    i = .park h.op dispatch id →
    s.keepParked = true → s.op = .dispatch dispatch max → s.calls = before ++ call :: after →
    call.id = id → call.ended = false →
    call.cut = false → call.waiting = false → call.parked = false →
    Act i 0 0 s (some h) (({ s with calls := before ++
      { call with waiting := true, parked := true, writes := call.writes + 1 } :: after } :
      State).enqueue [agent (.parked id)] (.call id (some h.op))) none
  | parkAgain {s : State} {h : Held} {dispatch id max : Nat} {call : Call}
    {before after : List Call} :
    i = .park h.op dispatch id →
    s.keepParked = true → s.op = .dispatch dispatch max → s.calls = before ++ call :: after →
    call.id = id → call.ended = false →
    call.cut = false → call.waiting = false → call.parked = true →
    Act i 0 0 s (some h) (({ s with calls := before ++ { call with waiting := true } :: after } :
      State).tell h.op (.ok .completed)) none
  | unpark {s : State} {h : Held} {dispatch id max : Nat} {call : Call}
    {before after : List Call} :
    i = .unpark h.op dispatch id →
    s.op = .dispatch dispatch max → s.calls = before ++ call :: after → call.id = id →
    call.ended = false →
    call.cut = false → call.waiting = true →
    Act i 0 0 s (some h) (({ s with calls := before ++
      { call with waiting := false, parked := false, writes := call.writes + 1 } :: after } :
      State).enqueue [agent (.unparked id)] (.call id (some h.op))) none
  /-- The calls of the dispatch are done, and its reply is due. -/
  | dispatched {s : State} {op max : Nat} : i.goesOn = true → s.op = .dispatch op max →
    s.calls = [] → s.dropped = false → (s.halted = false → s.history.opened = []) →
    Act i 0 0 s none { s with op := .none } (some ⟨op, [], none, none⟩)
  | dispatchedUnheard {s : State} {op max : Nat} : s.op = .dispatch op max → s.calls = [] →
    s.dropped = true → s.failed = true ∨ s.answers = [] →
    Act i 0 0 s none { s with op := .none, dropped := false } none
  | answerOpen {s : State} {op max : Nat} (r : Reply) :
    r.plain = true ∧ i.goesOn = true ∧ (s.dropped = false → ∃ cause, s.stop = some cause ∧
      r = .error (.stopped cause)) →
    s.op = .dispatch op max → s.calls = [] →
    s.failed = false → s.stop.isSome ∨ s.dropped = true → s.answers ≠ [] →
    Act i 0 0 s none (s.writeLast op s.answers r false) none
  -- Records
  | record {s : State} {h : Held} : i = .record h.op →
    s.phase = .running ∨ s.phase = .finishing → s.failed = false →
    Act i 0 0 s (some h) (s.enqueue [⟨.record, .given h.op⟩] (.recorded h.op)) none
  -- Writes
  | write {s : State} {w : Write} {rest : List Write} {after : St} : i = .deliver →
    s.writing = none →
    s.queue = w :: rest → afterAll s.history w.items = .ok after →
    Act i 0 0 s none (({ s with writing := some ⟨after, w.next⟩, queue := rest } : State).say
      (.write w.items)) none
  | started {s : State} {after : St} {op : Nat} {next : Then} : i = .written .durable → s.Fresh i →
    s.writing = some ⟨after, next⟩ → next = .spawned op ∨ next = .resumed op →
    Act i 2 after.opened.length s none { s.landWrite after with phase := .running }
      (some ⟨op, [], none, none⟩)
  | done {s : State} {after : St} {op : Nat} {r : Reply} {landed : Bool} : i = .written .durable →
      s.Fresh i →
    s.writing = some ⟨after, .done op r landed⟩ → (landed = true → after.opened = []) →
    Act i 0 after.opened.length s none (s.landWrite after |>.endOp op r) none
  | landed {s : State} {after : St} {op : Nat} {r : Reply} : i = .written .durable → s.Fresh i →
    s.writing = some ⟨after, .done op r true⟩ → after.opened ≠ [] → s.dropped = false →
    Act i 0 after.opened.length s none
      { (s.landWrite after).endOp op r with landed := some op } none
  | landedUnheard {s : State} {after : St} {op : Nat} {r : Reply} : i = .written .durable →
      s.Fresh i →
    s.writing = some ⟨after, .done op r true⟩ → after.opened ≠ [] → s.dropped = true →
    Act i 2 after.opened.length s none ((s.landWrite after).abandon op) none
  | sampled {s : State} {after : St} {op : Nat} : i = .written .durable → s.Fresh i →
    s.writing = some ⟨after, .sampled op⟩ →
    Act i 0 after.opened.length s none ((s.landWrite after).endSample op (.ok .completed)) none
  | recorded {s : State} {after : St} {op : Nat} : i = .written .durable → s.Fresh i →
    s.writing = some ⟨after, .recorded op⟩ →
    Act i 0 after.opened.length s none ((s.landWrite after).tell op (.ok .completed)) none
  | called {s : State} {after : St} {call : Nat} {op : Option Nat} : i = .written .durable →
      s.Fresh i →
    s.writing = some ⟨after, .call call op⟩ →
    Act i 0 after.opened.length s none { s with
      history := after
      writing := none
      calls := lessWrite s.calls call
      log := s.log ++ op.toList.map fun op => .effect (.reply op (.ok .completed)) } none
  | reported {s : State} {after : St} {op : Nat} : i = .written .durable → s.Fresh i →
    s.writing = some ⟨after, .reported op⟩ →
    Act i 0 after.opened.length s none
      (({ (s.landWrite after).tell op (.ok .reported) with
        untold := if s.telling = [] then s.untold else St.without s.untold op } :
          State).endReport .interrupted) none
  | finished {s : State} {after : St} : i = .written .durable → s.Fresh i →
    s.writing = some ⟨after, .finished⟩ → Act i 0 after.opened.length s none
        ((s.landWrite after).over true) none
  -- Failed writes
  | lost {s t : State} {next : Then} : Lost i s next t → next.isStart = false → next ≠ .finished →
    Act i 0 0 s none (({ t with failed := true } : State).unwritten next) none
  | lostQueued {s : State} {w : Write} {rest : List Write} : i.fails = true ∨ i = .deliver →
    s.failed = true → s.writing = none →
    s.queue = w :: rest →
    Act i 0 0 s none (({ s with queue := rest } : State).unwritten w.next) none
  | spawnLost {s t : State} {op : Nat} : Lost i s (.spawned op) t → i ≠ .written .refused →
    Act i 0 0 s none (({ t with failed := true, phase := .closing } : State).tell op
      (.error .journal)) none
  | resumeLost {s t : State} {op : Nat} : Lost i s (.resumed op) t →
    Act i 1 0 s none ((({ t with failed := true } : State).tell op (.error .journal)).over false)
      none
  | refusedStart {s : State} {after : St} {op : Nat} {next : Then} (e : Error) :
    i = .written .refused → s.Fresh i → s.writing = some ⟨after, next⟩ →
    next = .spawned op ∨ next = .resumed op → (Reply.error e).plain = true →
    Act i 1 0 s none ((({ s with writing := none } : State).tell op (.error e)).over false) none
  | finishLost {s t : State} : Lost i s .finished t →
    Act i 0 0 s none (({ t with failed := true } : State).over false) none
  -- The end
  | childrenClosed {s : State} : i = .childrenClosed → .input i ∈ s.log → s.phase = .finishing →
    Act i 0 0 s none { s with childrenClosed := true } none
  | returned {s : State} : i = .returned → s.phase = .running → Act i 1 0 s none s.leave none
  | closeChildren {s : State} : i = .returned → s.phase = .finishing →
    Act i 1 0 s none (s.say (.closeChildren (s.stop.getD .parentFinished))) none
  | finish {s : State} : s.phase = .finishing → s.childrenClosed = true → s.op = .none →
    s.pending = [] → Act i 2 0 s none s.finish none
  | finishAgain {s : State} : s.phase = .closing → s.failed = true → s.writing = none →
    s.queue = [] → Act i 2 0 s none s.finish none

/-- Write what an action does as an update of the state's fields. -/
macro "forms" : tactic => `(tactic| simp only [tell, say, sayAll, enqueue, endOp, writeLast,
  forgetInterrupt, forgetInterrupts, abortOp, abortSamples, abortCalls_eq, over, landWrite,
  endReport, abandon, finish, leave, endWaits_eq, rest, wake, startSample, Free, forgetUntold,
  forgetCalls, endSample_eq, unwritten_eq, thens] at *)

/-- Take the action `a` apart, one goal for each kind, with what it does as an update. -/
macro "acts " a:ident : tactic => `(tactic|
  (cases $a:ident <;> (try cases ‹Lost _ _ _ _›) <;> (try forms)))

/-- A sequence of actions. -/
inductive Acts (i : Input) : Nat → Nat → State → Option Held → State → Option Held → Prop
  | refl {s : State} {h : Option Held} : Acts i 0 0 s h s h
  | snoc {n m n' m' : Nat} {s t u : State} {h k l : Option Held} :
    Acts i n m s h t k → Act i n' m' t k u l → Acts i (n + n') (m + m') s h u l
  | weaken {n m n' m' : Nat} {s t : State} {h k : Option Held} :
    Acts i n m s h t k → n ≤ n' → m ≤ m' → Acts i n' m' s h t k

theorem Act.one {i : Input} {n m : Nat} {s t : State} {h k : Option Held} (a : Act i n m s h t k) :
    Acts i n m s h t k := by simpa using Acts.refl.snoc a

theorem Acts.trans {i : Input} {n m n' m' : Nat} {s t u : State} {h k l : Option Held}
    (a : Acts i n m s h t k) (b : Acts i n' m' t k u l) : Acts i (n + n') (m + m') s h u l := by
  induction b with
  | refl => exact a
  | snoc _ c ih => simpa [Nat.add_assoc] using (ih a).snoc c
  | weaken _ h1 h2 ih => exact (ih a).weaken (by omega) (by omega)

/-- Free actions before others. -/
theorem Acts.then {i : Input} {n m : Nat} {s t u : State} {h k l : Option Held}
    (a : Acts i 0 0 s h t k) (b : Acts i n m t k u l) : Acts i n m s h u l := by
  simpa using a.trans b

end Machine
