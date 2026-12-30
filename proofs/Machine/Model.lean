import Machine.Trace

/-!
# A model of the state machine

`step` over plain lists and numbers, as total functions, one for each of the Rust code and named
after it. `Machine.Refine` shows that the translated code computes it. The model keeps every input
and every effect in `log`, which the Rust code does not have.
-/

namespace History.St

/-- The history after all of `es`, or the first rule broken. -/
def all : List Entry → St → Except Rule St
  | [], s => .ok s
  | e :: es, s => match s.next e with
    | .ok s' => all es s'
    | .error r => .error r

end History.St

namespace Machine

open History

inductive Phase where
  | new | starting | running | finishing | closing | over
deriving DecidableEq, Repr

inductive Op where
  | none
  | context (op : Nat) (cut : Bool)
  | call (op : Nat) (cut : Bool)
  | dispatch (op max : Nat)
  | writing (op : Nat)
  | reporting (interrupt : Nat)
deriving DecidableEq, Repr

structure Resume where
  op : Nat
  seed : List Msg
  answer : List Nat
  recovering : List Nat
deriving DecidableEq, Repr

structure Pending where
  op : Nat
  request : Request
  dropped : Bool
deriving DecidableEq, Repr

structure Sample where
  op : Nat
  cut : Bool
  by_ : Option Nat
  ended : Bool
deriving DecidableEq, Repr

structure Call where
  id : Nat
  cut : Bool
  ended : Bool
  parked : Bool
  waiting : Bool
  writes : Nat
deriving DecidableEq, Repr

structure Wait where
  op : Nat
  how : Receive
deriving DecidableEq, Repr

structure Interrupt where
  op : Nat
  note : Option Msg
deriving DecidableEq, Repr

structure Mark where
  delivery : Nat
  interrupt : Interrupt
deriving DecidableEq, Repr

/-- What a write is for. -/
inductive Then where
  | spawned (op : Nat)
  | resumed (op : Nat)
  | done (op : Nat) (reply : Reply) (landed : Bool)
  | sampled (op : Nat)
  | recorded (op : Nat)
  | call (call : Nat) (tell : Option Nat)
  | reported (interrupt : Nat)
  | finished
deriving DecidableEq, Repr

structure Write where
  items : List Item
  next : Then
deriving DecidableEq, Repr

structure Writing where
  after : St
  next : Then
deriving DecidableEq, Repr

structure State where
  keepParked : Bool
  phase : Phase
  history : St
  stop : Option Cause
  failed : Bool
  ticket : Nat
  resume : Option Resume
  writing : Option Writing
  queue : List Write
  op : Op
  dropped : Bool
  landed : Option Nat
  /-- The operation begun last is a step. -/
  stepping : Bool
  pending : List Pending
  samples : List Sample
  calls : List Call
  queued : Nat
  taken : Nat
  inboxClosed : Bool
  waits : List Wait
  resting : Bool
  roused : List Nat
  served : Nat
  interrupt : Option Interrupt
  untold : List Nat
  marks : List Mark
  telling : List Nat
  childrenClosed : Bool
  /-- Everything that passed between the driver and the kernel, oldest first. -/
  log : List Event
deriving DecidableEq, Repr

/-- The largest delivery number, `u64::MAX`. -/
def maxDelivery : Nat := 18446744073709551615

/-! ## Functions of `kernel.rs` -/

def invalid (rule : Rule) : Reply := .error (.invalid 0 rule)

def agent (entry : Entry) : Item := ⟨entry, .agent⟩

/-- A tool message with a result for each of `calls`. -/
def results (calls : List Nat) : Entry := .message ⟨.tool, [], calls⟩ false

def give (op : Nat) (messages : List Msg) : List Item :=
  messages.map fun m => ⟨.message m false, .given op⟩

/-- The messages may follow `history`; an error names the first that may not. -/
def checkAll (history : St) (messages : List Msg) : Except (Nat × Rule) St :=
  St.run 0 (messages.map (.message · false)) history

def afterAll (history : St) (items : List Item) : Except Rule St :=
  St.all (items.map (·.entry)) history

def checkNote : Option Msg → Except Rule Unit
  | none => .ok ()
  | some m =>
    if m.role ≠ .user then .error .notUser
    else match St.new.append m false with
      | .ok _ => .ok ()
      | .error r => .error r

def replay (journal : List Entry) : Except (Nat × Rule) St :=
  match newest journal with
  | none => St.run 0 journal .new
  | some (before, c, after) => match St.restore c with
    | .ok s => St.run (before.length + 1) after s
    | .error rule => .error (before.length, rule)

namespace State

def new (keepParked : Bool) : State where
  keepParked := keepParked
  phase := .new
  history := .new
  stop := none
  failed := false
  ticket := 0
  resume := none
  writing := none
  queue := []
  op := .none
  dropped := false
  landed := none
  stepping := false
  pending := []
  samples := []
  calls := []
  queued := 0
  taken := 0
  inboxClosed := false
  waits := []
  resting := false
  roused := []
  served := 0
  interrupt := none
  untold := []
  marks := []
  telling := []
  childrenClosed := false
  log := []

def say (s : State) (e : Effect) : State := { s with log := s.log ++ [.effect e] }

def sayAll (s : State) (es : List Effect) : State := { s with log := s.log ++ es.map .effect }

def tell (s : State) (op : Nat) (reply : Reply) : State := s.say (.reply op reply)

def enqueue (s : State) (items : List Item) (next : Then) : State :=
  { s with queue := s.queue ++ [⟨items, next⟩] }

/-! ## `ops.rs`: ending an operation -/

/-- End the operation in progress. -/
def endOp (s : State) (op : Nat) (reply : Reply) : State :=
  { s with
    op := .none
    dropped := false
    log := s.log ++ if s.dropped then [] else [.effect (.reply op reply)] }

/-- Queue the write that ends the operation in progress. -/
def writeLast (s : State) (op : Nat) (items : List Item) (reply : Reply) (landed : Bool) : State :=
  ({ s with op := .writing op } : State).enqueue items (.done op reply landed)

/-- What the report of `interrupt` appends. -/
def reportItems (s : State) (interrupt : Interrupt) (op : Nat) (text : Bool) : List Item :=
  (if text then [⟨.message ⟨.assistant, [], []⟩ true, .cut op⟩] else []) ++
    s.history.opened.map (fun c => ⟨results [c], .cancelled⟩) ++
    (match interrupt.note with
      | some m => [⟨.message m false, .interrupt interrupt.op⟩]
      | none => []) ++
    [⟨.interrupted interrupt.note.isSome, .interrupt interrupt.op⟩]

def report (s : State) (op : Nat) (text : Bool) : State :=
  match s.interrupt with
  | none => s
  | some interrupt =>
    ({ s with
      interrupt := none
      op := .reporting interrupt.op
      landed := none
      served := s.taken
      untold := s.untold ++ [interrupt.op]
      telling := s.telling ++ [op] } : State).enqueue (s.reportItems interrupt op text)
          (.reported interrupt.op)

/-! ## `calls.rs` -/

/-- Start the calls `ids` in order, while fewer than `max` run or none does. -/
def startEach (dispatch max : Nat) : List Nat → Nat → State → State
  | [], _, s => s
  | id :: ids, running, s =>
    if running < max ∨ running = 0 then
      startEach dispatch max ids (running + 1)
        (({ s with
          calls := s.calls ++ [⟨id, false, false, decide (id ∈ s.history.parked), false, 0⟩] } :
              State).say
          (.startCall dispatch id))
    else s

/-- The calls started are the first of the open ones. -/
def startCalls (s : State) (dispatch max : Nat) : State :=
  startEach dispatch max (s.history.opened.drop s.calls.length) (s.calls.countP (!·.ended)) s

/-- An answer leaves the parked calls open, which outlive this run. While the policy goes on it does
not, as an open call would be in the way of the next operation. -/
def keeps (s : State) : Bool :=
  match s.stop with
  | some .cancelled | some .parentFinished => false
  | some .shutDown => s.keepParked
  | none => s.keepParked && !s.dropped

def answerSource (s : State) : Source :=
  match s.stop with
  | some .shutDown => .unknown
  | _ => .cancelled

/-- A result for each open call, but for a parked one that outlives this run. -/
def answers (s : State) : List Item :=
  (s.history.opened.filter fun c => !(s.keeps && decide (c ∈ s.history.parked))).map
    fun c => ⟨results [c], s.answerSource⟩

def answerOpen (s : State) (op : Nat) (reply : Reply) : State :=
  if s.answers = [] then s.endOp op reply else s.writeLast op s.answers reply false

def halted (s : State) : Bool :=
  s.failed || s.dropped || s.stop.isSome || s.interrupt.isSome

/-- End the dispatch `op`, whose calls are done. -/
def endDispatch (s : State) (op : Nat) : State :=
  if s.failed then s.endOp op (.error .journal)
  else match s.stop with
    | some cause => s.answerOpen op (.error (.stopped cause))
    | none =>
      if s.dropped then s.answerOpen op (.error .dropped)
      else if s.interrupt.isSome then s.report op false
      else s.endOp op (.ok .completed)

/-- Drive the dispatch in progress. -/
def dispatch (s : State) : State :=
  match s.op with
  | .dispatch op max =>
    let s := if s.halted then s else s.startCalls op max
    if s.calls = [] then s.endDispatch op else s
  | _ => s

/-- The first call that `p` holds of, with what comes before and after it. -/
def splitCall (p : Call → Bool) : List Call → Option (List Call × Call × List Call)
  | [] => none
  | c :: cs =>
    if p c then some ([], c, cs)
    else (splitCall p cs).map fun (before, d, after) => (c :: before, d, after)

/-- The call `id`, if `dispatch` started it and it has not ended. -/
def runningCall (s : State) (dispatch id : Nat) : Option (List Call × Call × List Call) :=
  match s.op with
  | .dispatch op _ => if op = dispatch then splitCall (fun c => c.id = id ∧ ¬ c.ended) s.calls else
        none
  | _ => none

def forgetCalls (s : State) : State :=
  { s with calls := s.calls.filter fun c => !c.ended || decide (c.writes > 0) }

def wroteForCall (s : State) (id : Nat) : State :=
  ({ s with
    calls := s.calls.map fun c => if c.id = id then { c with writes := c.writes - 1 } else c
    } : State).forgetCalls

/-- Where the result of a call that ended comes from, if it has one. -/
def callSource (s : State) (call : Call) (dispatch : Nat) : CallEnd → Option Source
  | .returned =>
    if call.cut ∧ call.parked ∧ s.stop = some .shutDown then none
    else some (.returned dispatch call.id)
  | .stopped => if call.cut then none else some .cancelled

def callEnded (s : State) (dispatch id : Nat) (how : CallEnd) : State :=
  match s.runningCall dispatch id with
  | none => s
  | some (before, call, after) =>
    match s.callSource call dispatch how with
    | some source =>
      if s.failed then
        ({ s with calls := before ++ { call with ended := true } :: after } : State).forgetCalls
      else
        (({ s with
          calls := before ++ { call with ended := true, writes := call.writes + 1 } :: after } :
              State).enqueue [⟨results [id], source⟩] (.call id none)).forgetCalls
    | none => ({ s with calls := before ++ { call with ended := true } :: after } :
          State).forgetCalls

def park (s : State) (op dispatch id : Nat) : State :=
  if ¬ s.keepParked then s.tell op (.error .notKept)
  else match s.runningCall dispatch id with
    | none => s.tell op (.error .callOver)
    | some (before, call, after) =>
      if call.cut then s.tell op (.error .callOver)
      else if call.waiting then s.tell op (.error .alreadyParked)
      else if call.parked then
        ({ s with calls := before ++ { call with waiting := true } :: after } : State).tell op
            (.ok .completed)
      else
        ({ s with
          calls := before ++
            { call with waiting := true, parked := true, writes := call.writes + 1 } :: after } :
                State).enqueue [agent (.parked id)] (.call id (some op))

def unpark (s : State) (op dispatch id : Nat) : State :=
  match s.runningCall dispatch id with
  | none => s.tell op (.error .callOver)
  | some (before, call, after) =>
    if call.cut then s.tell op (.error .callOver)
    else if call.waiting then
      ({ s with
        calls := before ++
          { call with waiting := false, parked := false, writes := call.writes + 1 } :: after } :
              State).enqueue [agent (.unparked id)] (.call id (some op))
    else s.tell op (.error .callOver)

/-! ## `stop.rs` -/

def abortOp (s : State) (cause : Cause) : State :=
  { s with
    op := match s.op with
      | .context op _ => .context op true
      | .call op _ => .call op true
      | op => op
    log := s.log ++ match s.op with
      | .context op false | .call op false => [.effect (.abort op cause)]
      | _ => [] }

def abortSamples (s : State) (cause : Cause) : State :=
  ({ s with samples := s.samples.map fun x =>
      if !x.cut && !x.ended then { x with cut := true, by_ := s.interrupt.map (·.op) } else x } :
        State).sayAll
    ((s.samples.filter fun x => !x.cut && !x.ended).map fun x => .abort x.op cause)

def abortCalls (s : State) (cause : Cause) : State :=
  match s.op with
  | .dispatch op _ =>
    ({ s with calls := s.calls.map fun c => { c with cut := c.cut || !c.ended } } : State).sayAll
      ((s.calls.filter fun c => !c.cut && !c.ended).map fun c => .abortCall op c.id cause)
  | _ => s

/-- Tell everything the session runs to stop, unless it was told. -/
def abort (s : State) (cause : Cause) : State :=
  ((s.abortOp cause).abortSamples cause).abortCalls cause

def canBeInterrupted (s : State) : Bool :=
  s.stop.isNone && !s.failed &&
    match s.phase with
    | .new | .starting | .running => true
    | .finishing | .closing | .over => false

def interruptWork (s : State) (interrupt : Interrupt) : State :=
  if s.interrupt.isSome then s.tell interrupt.op (.ok .ignored)
  else ({ s with interrupt := some interrupt } : State).abort .cancelled

def interruptDelivery (s : State) (op delivery : Nat) (note : Option Msg) : State :=
  match checkNote note with
  | .error rule => s.tell op (invalid rule)
  | .ok _ =>
    if delivery = 0 ∨ delivery > s.queued then s.tell op (.error .unknownDelivery)
    else if ¬ s.canBeInterrupted ∨ delivery ≤ s.served ∨ s.marks.any (·.delivery = delivery) then
      s.tell op (.ok .ignored)
    else if delivery ≤ s.taken then s.interruptWork ⟨op, note⟩
    else { s with marks := s.marks ++ [⟨delivery, ⟨op, note⟩⟩] }

def forgetInterrupt (s : State) : State :=
  { s with
    interrupt := none
    log := s.log ++ s.interrupt.toList.map fun x => .effect (.reply x.op (.ok .ignored)) }

/-- No operation will report the interrupts there are. -/
def forgetInterrupts (s : State) : State :=
  ({ s.forgetInterrupt with marks := [], untold := [] } : State).sayAll
    (s.marks.map fun m => .reply m.interrupt.op (.ok .ignored))

/-- An operation waits for the report of `interrupt`, or a sample it cut has yet to end. -/
def isToBeTold (s : State) (interrupt : Nat) : Bool :=
  decide (s.op = .reporting interrupt ∧ s.telling ≠ []) ||
    s.samples.any fun x => !x.ended && decide (x.by_ = some interrupt)

/-- Forget the interrupts nobody is left to be told of. -/
def forgetUntold (s : State) : State := { s with untold := s.untold.filter s.isToBeTold }

/-! ## `inbox.rs` -/

def waitsForInput (s : State) : Bool := s.waits.any (·.how = .ready)

/-- The policy goes on, with or without a delivery. -/
def wake (s : State) : State := { s with resting := false, roused := [] }

def endWaits (s : State) (error : Error) : State :=
  ({ (if s.waitsForInput then s.wake else s) with waits := [] } : State).sayAll
    (s.waits.map fun w => .reply w.op (.error error))

/-- Tell a wait that a delivery is queued. -/
def rouse (s : State) (w : Wait) : State :=
  ({ s with roused := s.roused ++ if s.resting ∧ w.how = .ready then [w.op] else [] } : State).tell
    w.op (.ok .ready)

def deliver (s : State) : State :=
  if s.inboxClosed ∨ s.queued = maxDelivery then s.say (.refused .closed)
  else s.waits.foldl rouse
    (({ s with queued := s.queued + 1, waits := [] } : State).say (.queued (s.queued + 1)))

def closeInbox (s : State) : State :=
  if s.inboxClosed then s else ({ s with inboxClosed := true } : State).endWaits .closed

/-- Why the agent may not receive, if it may not. -/
def refuses (s : State) (how : Receive) : Option Error :=
  if s.phase ≠ .running then some .closed
  else if how = .take then none
  else if s.failed then some .journal
  else s.stop.map .stopped

/-- The policy is in an operation it has not dropped, or between the two of a step. -/
def isEngaged (s : State) : Bool :=
  (match s.op with
    | .none => s.stepping && s.landed.isSome
    | .reporting _ => decide (s.telling ≠ [])
    | _ => !s.dropped) ||
  decide (s.samples ≠ []) || s.pending.any (!·.dropped)

/-- An interrupt is pending that a wait for input reports. -/
def keepsInterrupt (s : State) : Bool := s.inboxClosed && s.interrupt.isSome

/-- The current work is over, and an interrupt no operation reported with it. -/
def rest (s : State) : State := ({ s with resting := true, served := s.taken } :
    State).forgetInterrupt

/-- The policy is about to wait for input. True if `op` learns of an interrupt instead, once
nothing else is in progress. -/
def endWork (s : State) (op : Nat) : Bool × State :=
  if s.isEngaged then (false, s)
  else if s.keepsInterrupt then (true, { s with waits := s.waits ++ [⟨op, .ready⟩] })
  else (false, s.rest)

/-- The wait `w` learns of the interrupt that is pending, or of the one being reported. -/
def reportToWait (s : State) (w : Wait) : State :=
  if s.interrupt.isSome then s.report w.op false else { s with telling := s.telling ++ [w.op] }

/-- Report the interrupt to the waits that are there for it, once nothing is in progress. -/
def reportToWaits (s : State) : State :=
  if s.keepsInterrupt ∧ s.op = .none then s.waits.foldl reportToWait { s with waits := [] } else s

/-- What the delivery taken does to the interrupt of a delivery. -/
def takeMark (s : State) (m : Mark) : State :=
  if m.delivery = s.taken then s.interruptWork m.interrupt else { s with marks := s.marks ++ [m] }

def takeDelivery (s : State) (op : Nat) : State :=
  s.marks.foldl takeMark
    (({ s.wake with taken := s.taken + 1, marks := [] } : State).tell op
      (.ok (.took (s.taken + 1))))

def receiveQueued (s : State) (op : Nat) (how : Receive) : State :=
  if s.taken < s.queued then
    if how = .take then s.takeDelivery op
    else (if how = .ready then { s with roused := [] } else s).rouse ⟨op, how⟩
  else if s.inboxClosed then (if how = .ready then s.wake else s).tell op (.error .closed)
  else if how = .take then s.tell op (.ok .empty)
  else { s with waits := s.waits ++ [⟨op, how⟩] }

def receive (s : State) (op : Nat) (how : Receive) : State :=
  match s.refuses how with
  | some error => s.tell op (.error error)
  | none =>
    if how = .ready then
      let (told, s) := s.endWork op
      if told then s else s.receiveQueued op how
    else s.receiveQueued op how

/-! ## `ops.rs` -/

def push (s : State) (op : Nat) (messages : List Msg) : State :=
  match checkAll s.history messages with
  | .error (at_, rule) => s.tell op (.error (.invalid at_ rule))
  | .ok _ =>
    if messages = [] then s.tell op (.ok .completed)
    else s.writeLast op (give op messages) (.ok .completed) false

/-- The checkpoint with these messages that carries on the history. -/
def carryOn (s : State) (messages : List Msg) : Entry :=
  .checkpoint ⟨messages, s.history.turns, s.history.reply, s.history.interrupted⟩

def checkpoint (s : State) (op : Nat) (messages : List Msg) : State :=
  match s.history.next (s.carryOn messages) with
  | .error rule => s.endOp op (invalid rule)
  | .ok _ => s.writeLast op [⟨s.carryOn messages, .given op⟩] (.ok .completed) false

def startContext (s : State) (op : Nat) : State :=
  if s.history.opened ≠ [] then s.tell op (invalid .unanswered)
  else ({ s with op := .context op false } : State).say (.run op)

def startCall (s : State) (op : Nat) : State :=
  if s.history.opened ≠ [] then s.tell op (invalid .unanswered)
  else if s.history.turns = maxTurns then s.tell op (invalid .turnOverflow)
  else ({ s with op := .call op false } : State).say (.run op)

def startSample (s : State) (op : Nat) : State :=
  ({ s with samples := s.samples ++ [⟨op, false, none, false⟩] } : State).say (.run op)

/-- Start a chain with `start`, unless something stopped the work. -/
def startChain (s : State) (op : Nat) (start : State → State) : State :=
  match s.stop with
  | some cause => s.tell op (.error (.stopped cause))
  | none => if s.interrupt.isSome then s.report op false else start s

def begin (s : State) (op : Nat) (request : Request) : State :=
  let s : State := { s with landed := none, stepping := decide (request = .step) }
  if s.failed then s.tell op (.error .journal)
  else match request with
    | .push messages => s.push op messages
    | .checkpoint messages => s.checkpoint op messages
    | .dispatch max =>
      if s.history.opened = [] then s.tell op (.ok .completed)
      else ({ s with op := .dispatch op max } : State).dispatch
    | .context => s.startChain op (·.startContext op)
    | .call | .step => s.startChain op (·.startCall op)
    | .sample => s.startChain op (·.startSample op)

/-- End the chain `op`. If nothing cut it short, `next` says what follows. -/
def endChain (s : State) (op : Nat) (text : Bool) (next : State) : State :=
  if s.failed then s.endOp op (.error .journal)
  else match s.stop with
    | some cause => s.endOp op (.error (.stopped cause))
    | none => if s.interrupt.isSome then s.report op text else next

def contextEnded (s : State) (op : Nat) (how : ContextEnd) : State :=
  match s.op with
  | .context running _ =>
    if running = op then
      s.endChain op false <|
        match how with
        | .same => s.endOp op (.ok .completed)
        | .replace messages => s.checkpoint op messages
        | .failed => s.endOp op (.error .failed)
    else s
  | _ => s

/-- The sample `op`, if there is one, and the state without it. -/
def removeSample (s : State) (op : Nat) : Option Sample × State :=
  (s.samples.foldl (fun found x => if x.op = op then some x else found) none,
    { s with samples := s.samples.filter (·.op ≠ op) })

/-- The chain of sample `op` is running. -/
def isSampling (s : State) (op : Nat) : Bool :=
  match s.samples.find? (·.op = op) with
  | some x => !x.ended
  | none => false

/-- Sample `op`, which `interrupt` cut, has ended. It learns of that interrupt alone. -/
def sampleInterrupted (s : State) (op interrupt : Nat) : State :=
  if s.interrupt.map (·.op) = some interrupt then s.report op false
  else if s.op = .reporting interrupt then { s with telling := s.telling ++ [op] }
  else ({ s with untold := St.without s.untold interrupt } : State).tell op (.error .interrupted)

def sampleEnded (s : State) (op : Nat) (reply : Option Msg) : State :=
  if ¬ s.isSampling op then s
  else match s.removeSample op with
    | (none, s) => s
    | (some sample, s) =>
      if s.failed then s.tell op (.error .journal)
      else match s.stop with
        | some cause => s.tell op (.error (.stopped cause))
        | none => match sample.by_ with
          | some interrupt => s.sampleInterrupted op interrupt
          | none => match reply with
            | none => s.tell op (.error .failed)
            | some m => match St.new.next (.message m true) with
              | .error rule => s.tell op (invalid rule)
              | .ok _ =>
                ({ s with samples := s.samples ++ [⟨op, false, none, true⟩] } : State).enqueue
                  [⟨.record, .given op⟩] (.sampled op)

def replied (s : State) (op : Nat) : Option Msg → State
  | none => s.endOp op (.error .failed)
  | some m => match s.history.next (.message m true) with
    | .error rule => s.endOp op (invalid rule)
    | .ok _ => s.writeLast op [⟨.message m true, .given op⟩] (.ok .completed) true

def modelEnded (s : State) (op : Nat) (reply : Option Msg) (text : Bool) : State :=
  match s.op with
  | .call running _ =>
    if running = op then s.endChain op text (s.replied op reply) else s.sampleEnded op reply
  | _ => s.sampleEnded op reply

/-- Leave the open calls to be answered, as nobody will dispatch them. -/
def abandon (s : State) (op : Nat) : State :=
  { s with landed := none, op := .dispatch op 0, dropped := true }

def isDispatch : Request → Bool
  | .dispatch _ => true
  | _ => false

/-- Forget `op` where nothing but its reply depends on it. Whether it was found. -/
def dropWaiting (s : State) (op : Nat) : Bool × State :=
  let (found, s) := s.removeSample op
  if found.isSome then (true, s)
  else if op ∈ s.telling then (true, { s with telling := St.without s.telling op })
  else
    (s.waits.any (·.op = op) || s.pending.any (fun p => p.op = op ∧ ¬ p.dropped),
      { s with
        waits := s.waits.filter (·.op ≠ op)
        pending := (s.pending.map fun p => if p.op = op then { p with dropped :=
            true } else p).filter
          fun p => !p.dropped || isDispatch p.request })

/-- The last wait for input takes the rest with it. -/
def wakeIfNoneWaits (s : State) : State :=
  if s.roused = [] ∧ ¬ s.waitsForInput then s.wake else s

def dropOp (s : State) (op : Nat) : State :=
  let (found, s) := s.dropWaiting op
  if found then (s.tell op (.error .dropped)).wakeIfNoneWaits
  else if op ∈ s.roused then
    ({ s with roused := St.without s.roused op } : State).wakeIfNoneWaits
  else match s.op with
    | .context running _ | .call running _ =>
      if running = op then s.endOp op (.error .dropped) else s
    | .dispatch running _ =>
      if running = op ∧ ¬ s.dropped then
        (({ s with dropped := true } : State).tell op (.error .dropped)).abortCalls .cancelled
      else s
    | .writing running =>
      if running = op ∧ ¬ s.dropped then ({ s with dropped := true } : State).tell op
          (.error .dropped)
      else s
    | .none => if s.landed = some op then s.abandon op else s
    | .reporting _ => s

/-! ## `start.rs` -/

def spawn (s : State) (op : Nat) (seed : List Msg) : State :=
  if s.phase ≠ .new then s.tell op (.error .closed)
  else match s.stop with
    | some cause => s.tell op (.error (.stopped cause))
    | none => match checkAll s.history seed with
      | .error (at_, rule) => s.tell op (.error (.invalid at_ rule))
      | .ok _ =>
        ({ s with phase := .starting } : State).enqueue (agent (.spawned false) :: give op seed)
            (.spawned op)

/-- The history `journal` gives, and what is left to do, provided `seed` may follow it. -/
def planResume (s : State) (op : Nat) (journal : List Entry) (seed : List Msg) :
    Except (Nat × Rule) (St × Resume) :=
  match replay journal with
  | .error e => .error e
  | .ok history =>
    let answer := history.opened.filter fun c => !(s.keepParked && decide (c ∈ history.parked))
    match if answer = [] then .ok history else history.next (results answer) with
    | .error rule => .error (0, rule)
    | .ok answered => match checkAll answered seed with
      | .error e => .error e
      | .ok _ => .ok (history, ⟨op, seed, answer, answer⟩)

def startResume (s : State) (op : Nat) (journal : List Entry) (seed : List Msg) : State :=
  if s.phase ≠ .new then s.tell op (.error .closed)
  else match s.stop with
    | some cause => s.tell op (.error (.stopped cause))
    | none => match s.planResume op journal seed with
      | .error (at_, rule) => s.tell op (.error (.invalid at_ rule))
      | .ok (history, resume) =>
        ({ s with phase := .starting, history := history, resume := some resume } : State).sayAll
          (resume.recovering.map .recover)

def recovered (s : State) (call : Nat) : State :=
  match s.resume with
  | none => s
  | some resume =>
    { s with resume := some { resume with recovering := St.without resume.recovering call } }

/-- What a resume appends once nothing is recovering. -/
def resumeItems (resume : Resume) : List Item :=
  agent (.spawned true) ::
    (if resume.answer = [] then [] else [⟨results resume.answer, .recovered⟩]) ++
    give resume.op resume.seed

def finishResume (s : State) : State :=
  match s.resume with
  | none => s
  | some resume =>
    if resume.recovering ≠ [] then s
    else ({ s with resume := none } : State).enqueue (resumeItems resume) (.resumed resume.op)

def run (s : State) (op : Nat) : State := ({ s with phase := .running } : State).tell op
    (.ok .completed)

/-! ## `write.rs` -/

def record (s : State) (op : Nat) : State :=
  if s.phase ≠ .running ∧ s.phase ≠ .finishing then s.tell op (.error .closed)
  else if s.failed then s.tell op (.error .journal)
  else s.enqueue [⟨.record, .given op⟩] (.recorded op)

/-- Queue the last write. -/
def finish (s : State) : State :=
  ({ s with phase := .closing } : State).enqueue
    ((if s.failed then [] else s.answers) ++ [agent (.finished s.stop)]) .finished

def over (s : State) (journaled : Bool) : State :=
  ({ s.forgetInterrupts with phase := .over, inboxClosed := true } : State).say (.over journaled)

def endReport (s : State) (error : Error) : State :=
  ({ s with op := .none, telling := [] } : State).sayAll (s.telling.map fun op =>
      .reply op (.error error))

/-- Reply to a sample, unless its future was dropped. -/
def endSample (s : State) (op : Nat) (reply : Reply) : State :=
  let (found, s) := s.removeSample op
  if found.isSome then s.tell op reply else s

def tellSome (s : State) (op : Option Nat) (reply : Reply) : State :=
  match op with
  | some op => s.tell op reply
  | none => s

/-- End what waited for a write that will not be made. -/
def unwritten (s : State) : Then → State
  | .done op _ _ => s.endOp op (.error .journal)
  | .sampled op => s.endSample op (.error .journal)
  | .recorded op => s.tell op (.error .journal)
  | .call call op => (s.tellSome op (.error .journal)).wroteForCall call
  | .reported interrupt => (s.tell interrupt (.ok .ignored)).endReport .journal
  | .spawned _ | .resumed _ | .finished => s

/-- What follows a failed write: the queued ones are lost too, and all work stops. -/
def loseRest (s : State) : State :=
  let s := s.queue.foldl (fun s w => s.unwritten w.next) { s with queue := [] }
  let s := ((s.abort .cancelled).forgetInterrupts).endWaits .journal
  if s.phase = .closing then s.finish else s

def lose (s : State) (next : Then) : State :=
  let s : State := { s with failed := true }
  match next with
  | .finished => s.over false
  | .resumed op => (s.tell op (.error .journal)).over false
  | .spawned op => ({ s with phase := .closing } : State).tell op (.error .journal) |>.loseRest
  | next => (s.unwritten next).loseRest

/-- Hand the journal the oldest queued write, if it is idle. False if the write breaks a rule. -/
def writeNext (s : State) : Bool × State :=
  if s.writing.isSome then (true, s)
  else match s.queue with
    | [] => (true, s)
    | w :: queue => match afterAll s.history w.items with
      | .ok after =>
        (true, ({ s with writing := some ⟨after, w.next⟩, queue := queue } : State).say
            (.write w.items))
      | .error _ => (false, ({ s with queue := queue } : State).lose w.next)

/-- Begin `next`, or leave it waiting. -/
def beginNext (s : State) (next : Pending) : State :=
  if (s.op = .none ∧ (s.samples = [] ∨ next.request = .sample)) ∧ s.pending = [] then
    if ¬ next.dropped then s.begin next.op next.request
    else if ¬ s.failed then (s.abandon next.op).dispatch
    else s
  else { s with pending := s.pending ++ [next] }

def beginPending (s : State) : State := s.pending.foldl beginNext { s with pending := [] }

def advance (s : State) : State :=
  let s := s.finishResume.dispatch.forgetUntold.reportToWaits.beginPending
  let s := if ¬ s.isEngaged ∧ s.waitsForInput ∧ ¬ s.keepsInterrupt then s.rest else s
  if s.phase = .finishing ∧ s.childrenClosed ∧ s.op = .none then s.finish else s

def settle (s : State) : State :=
  let (written, s) := s.advance.writeNext
  if written then s else s.advance.writeNext.2

def durable (s : State) : State :=
  match s.writing with
  | none => s
  | some writing =>
    let s : State := { s with history := writing.after, writing := none }
    match writing.next with
    | .spawned op | .resumed op => s.run op
    | .done op reply landed =>
      if landed ∧ s.history.opened ≠ [] then
        if s.dropped then s.abandon op else { s.endOp op reply with landed := some op }
      else s.endOp op reply
    | .sampled op => s.endSample op (.ok .completed)
    | .recorded op => s.tell op (.ok .completed)
    | .call call op => (s.tellSome op (.ok .completed)).wroteForCall call
    | .reported interrupt =>
      ({ s.tell interrupt (.ok .reported) with
        untold := if s.telling = [] then s.untold else St.without s.untold interrupt } :
          State).endReport .interrupted
    | .finished => s.over true

def writeFailed (s : State) (refused : Bool) : State :=
  match s.writing with
  | none => s
  | some writing =>
    let s : State := { s with writing := none }
    match refused, writing.next with
    | true, .spawned op => (s.tell op (.error .alreadyJournaled)).over false
    | true, .resumed op => (s.tell op (.error .stale)).over false
    | _, next => s.lose next

/-- What waits to begin once all of it is dropped: the dispatches, which still answer the calls. -/
def dropAll (l : List Pending) : List Pending :=
  (l.filter fun p => isDispatch p.request).map fun p => { p with dropped := true }

def returned (s : State) : State :=
  if s.phase ≠ .running then s
  else
    let s := ({ s with phase := .finishing, landed := none, inboxClosed := true } :
      State).endWaits .closed
    let s := ({ s with pending := dropAll s.pending, samples := [], telling := [] } : State).sayAll
      ((s.pending.filter (!·.dropped)).map (fun p => .reply p.op (.error .dropped)) ++
        s.samples.map (fun x => .reply x.op (.error .dropped)) ++
        s.telling.map fun op => .reply op (.error .dropped))
    let s := match s.op with
      | .context op _ | .call op _ | .dispatch op _ | .writing op => s.dropOp op
      | .none | .reporting _ => s
    let s := s.forgetInterrupts
    s.say (.closeChildren (s.stop.getD .parentFinished))

/-! ## `stop.rs` -/

def stopped (s : State) (cause : Cause) : State :=
  if s.stop.isSome ∨ s.phase = .closing ∨ s.phase = .over then s
  else
    let s := ((({ s with stop := some cause } : State).say (.stopped cause)).abort
        cause).forgetInterrupts
    let s := s.endWaits (.stopped cause)
    match s.resume with
    | none => s
    | some resume =>
      ((({ s with resume := none } : State).say .stopRecovery).tell resume.op
          (.error (.stopped cause))).over
        false

/-! ## `kernel.rs` -/

def take (s : State) : Input → State
  | .spawn op seed => s.spawn op seed
  | .resume op journal seed => s.startResume op journal seed
  | .recovered call => s.recovered call
  | .begin op request =>
    if s.phase = .running then
      { s.wake with pending := s.pending ++ [⟨op, request, false⟩] }
    else s.tell op (.error .closed)
  | .drop op => s.dropOp op
  | .contextEnded op how => s.contextEnded op how
  | .modelEnded op reply text => s.modelEnded op reply text
  | .callEnded dispatch call how => s.callEnded dispatch call how
  | .record op => s.record op
  | .park op dispatch call => s.park op dispatch call
  | .unpark op dispatch call => s.unpark op dispatch call
  | .deliver => s.deliver
  | .closeInbox => s.closeInbox
  | .receive op how => s.receive op how
  | .interrupt op note =>
    match checkNote note with
    | .error rule => s.tell op (invalid rule)
    | .ok _ =>
      if s.resting ∨ s.phase = .new ∨ ¬ s.canBeInterrupted ∨ s.untold ≠ [] then
        s.tell op (.ok .ignored)
      else s.interruptWork ⟨op, note⟩
  | .interruptDelivery op delivery note => s.interruptDelivery op delivery note
  | .stop cause => s.stopped cause
  | .written .durable => s.durable
  | .written .failed => s.writeFailed false
  | .written .refused => s.writeFailed true
  | .returned => s.returned
  | .childrenClosed => if s.phase = .finishing then { s with childrenClosed := true } else s

/-- Note the ticket of `i`, if it brings one; `none` if it is not new. -/
def admit (s : State) (i : Input) : Option State :=
  match i.ticket with
  | none => some s
  | some op => if op ≤ s.ticket then none else some { s with ticket := op }

def step (s : State) (i : Input) : State :=
  let s : State := { s with log := s.log ++ [.input i] }
  match s.admit i with
  | none => s.say (.refused .usedTicket)
  | some s => (s.take i).settle

end State
end Machine
