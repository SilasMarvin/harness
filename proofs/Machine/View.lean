import History.View
import Machine.Model

/-!
# Reading the kernel's state and its inputs and effects as the model's

Field by field, like `History.View`. No function here decides anything.
-/

open Aeneas Aeneas.Std
open harness_kernel

namespace Machine.View

open History (Msg)
open History.View (message entry cause rule history ids)

def receive : io.Receive → Receive
  | .Ready => .ready
  | .Peek => .peek
  | .Take => .take

def written : io.Written → Written
  | .Durable => .durable
  | .Failed => .failed
  | .Refused => .refused

def callEnd : io.CallEnd → CallEnd
  | .Returned => .returned
  | .Stopped => .stopped

def messages (ms : alloc.vec.Vec rules.Message) : List Msg := ms.val.map message

def contextEnd : io.ContextEnd → ContextEnd
  | .Same => .same
  | .Replace ms => .replace (messages ms)
  | .Failed => .failed

def request : io.Request → Request
  | .Push ms => .push (messages ms)
  | .Checkpoint ms => .checkpoint (messages ms)
  | .Context => .context
  | .Call => .call
  | .Step => .step
  | .Sample => .sample
  | .Dispatch max => .dispatch max.val

def input : io.Input → Input
  | .Spawn op seed => .spawn op.val (messages seed)
  | .Resume op journal seed => .resume op.val (journal.val.map entry) (messages seed)
  | .Recovered call => .recovered call.val
  | .Begin op r => .begin op.val (request r)
  | .Drop op => .drop op.val
  | .ContextEnded op how => .contextEnded op.val (contextEnd how)
  | .ModelEnded op reply text => .modelEnded op.val (reply.map message) text
  | .CallEnded dispatch call how => .callEnded dispatch.val call.val (callEnd how)
  | .Record op => .record op.val
  | .Park op dispatch call => .park op.val dispatch.val call.val
  | .Unpark op dispatch call => .unpark op.val dispatch.val call.val
  | .Deliver => .deliver
  | .CloseInbox => .closeInbox
  | .Receive op how => .receive op.val (receive how)
  | .Interrupt op note => .interrupt op.val (note.map message)
  | .InterruptDelivery op delivery note =>
    .interruptDelivery op.val delivery.val (note.map message)
  | .Stop c => .stop (cause c)
  | .Written how => .written (written how)
  | .Returned => .returned
  | .ChildrenClosed => .childrenClosed

def error : io.Error → Error
  | .Invalid e => .invalid e.at.val (rule e.rule)
  | .Stopped c => .stopped (cause c)
  | .Interrupted => .interrupted
  | .Failed => .failed
  | .Journal => .journal
  | .AlreadyJournaled => .alreadyJournaled
  | .Stale => .stale
  | .Closed => .closed
  | .Dropped => .dropped
  | .NotKept => .notKept
  | .AlreadyParked => .alreadyParked
  | .CallOver => .callOver
  | .UnknownDelivery => .unknownDelivery
  | .UsedTicket => .usedTicket

def outcome : io.Outcome → Outcome
  | .Completed => .completed
  | .Took delivery => .took delivery.val
  | .Ready => .ready
  | .Empty => .empty
  | .Reported => .reported
  | .Ignored => .ignored

def reply : core.result.Result io.Outcome io.Error → Reply
  | .Ok o => .ok (outcome o)
  | .Err e => .error (error e)

def source : io.Source → Source
  | .Agent => .agent
  | .Given op => .given op.val
  | .Cut op => .cut op.val
  | .Returned dispatch call => .returned dispatch.val call.val
  | .Recovered => .recovered
  | .Cancelled => .cancelled
  | .Unknown => .unknown
  | .Interrupt op => .interrupt op.val

def item (x : io.Item) : Item := ⟨entry x.entry, source x.source⟩

def items (xs : alloc.vec.Vec io.Item) : List Item := xs.val.map item

def effect : io.Effect → Effect
  | .Write xs => .write (items xs)
  | .Reply op r => .reply op.val (reply r)
  | .Refused e => .refused (error e)
  | .Queued delivery => .queued delivery.val
  | .Recover call => .recover call.val
  | .StopRecovery => .stopRecovery
  | .Run op => .run op.val
  | .Abort op c => .abort op.val (cause c)
  | .StartCall dispatch call => .startCall dispatch.val call.val
  | .AbortCall dispatch call c => .abortCall dispatch.val call.val (cause c)
  | .Stopped c => .stopped (cause c)
  | .CloseChildren c => .closeChildren (cause c)
  | .Over journaled => .over journaled

def effects (out : alloc.vec.Vec io.Effect) : List Effect := out.val.map effect

/-! ## The state -/

def phase : kernel.Phase → Phase
  | .New => .new
  | .Starting => .starting
  | .Running => .running
  | .Finishing => .finishing
  | .Closing => .closing
  | .Over => .over

def op : kernel.Op → Op
  | .None => .none
  | .Context op cut => .context op.val cut
  | .Call op cut => .call op.val cut
  | .Dispatch op max => .dispatch op.val max.val
  | .Writing op => .writing op.val
  | .Reporting op => .reporting op.val

def interrupt (x : kernel.Interrupt) : Interrupt := ⟨x.op.val, x.note.map message⟩

def call (c : kernel.Call) : Call :=
  ⟨c.id.val, c.cut, c.ended, c.parked, c.waiting, c.writes.val⟩

def next : kernel.Then → Then
  | .Spawned op => .spawned op.val
  | .Resumed op => .resumed op.val
  | .Done op r landed => .done op.val (reply r) landed
  | .Sampled op => .sampled op.val
  | .Recorded op => .recorded op.val
  | .Call call tell => .call call.val (tell.map (·.val))
  | .Reported op => .reported op.val
  | .Finished => .finished

def writing (w : kernel.Writing) : Writing := ⟨history w.after, next w.then⟩

def write (w : kernel.Write) : Write := ⟨items w.items, next w.then⟩

def mark (m : kernel.Mark) : Mark := ⟨m.delivery.val, interrupt m.interrupt⟩

def wait (w : kernel.Wait) : Wait := ⟨w.op.val, receive w.how⟩

def sample (x : kernel.Sample) : Sample := ⟨x.op.val, x.cut, x.by.map (·.val), x.ended⟩

def pending (p : kernel.Pending) : Pending := ⟨p.op.val, request p.request, p.dropped⟩

def resume (r : kernel.Resume) : Resume :=
  ⟨r.op.val, messages r.seed, ids r.answer.val, ids r.recovering.val⟩

/-- The kernel's state `s`, in a run whose earlier inputs and effects are `past`, after the effects
`out` of the step in progress. -/
def state (past : List Event) (s : kernel.State) (out : alloc.vec.Vec io.Effect) : State where
  keepParked := s.keep_parked
  phase := phase s.phase
  history := history s.history
  stop := s.stop.map cause
  failed := s.failed
  ticket := s.ticket.val
  resume := s.resume.map resume
  writing := s.writing.map writing
  queue := s.queue.val.map write
  op := op s.op
  dropped := s.dropped
  landed := s.landed.map (·.val)
  stepping := s.stepping
  pending := s.pending.val.map pending
  samples := s.samples.val.map sample
  calls := s.calls.val.map call
  queued := s.queued.val
  taken := s.taken.val
  inboxClosed := s.inbox_closed
  waits := s.waits.val.map wait
  resting := s.resting
  roused := ids s.roused.val
  served := s.served.val
  interrupt := s.interrupt.map interrupt
  untold := ids s.untold.val
  marks := s.marks.val.map mark
  telling := ids s.telling.val
  childrenClosed := s.children_closed
  log := past ++ (effects out).map .effect

end Machine.View
