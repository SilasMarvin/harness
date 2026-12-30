import Generated.Kernel
import History.Model

/-!
# Reading the kernel's values as the rules' values

Field by field: a `Vec<u64>` is a list of numbers, a `u32` a number. No function here decides
anything.
-/

open Aeneas Aeneas.Std
open harness_kernel

namespace History.View

def ids (l : List U64) : List Nat := l.map (·.val)

def role : rules.Role → Role
  | .System => .system
  | .User => .user
  | .Assistant => .assistant
  | .Tool => .tool

def message (m : rules.Message) : Msg := ⟨role m.role, ids m.uses.val, ids m.results.val⟩

def checkpoint (c : rules.Checkpoint) : Ckpt :=
  ⟨c.messages.val.map message, c.turns.val, c.reply, c.interrupted⟩

def cause : rules.Cause → Cause
  | .Cancelled => .cancelled
  | .ParentFinished => .parentFinished
  | .ShutDown => .shutDown

def entry : rules.Entry → Entry
  | .Spawned resumed => .spawned resumed
  | .Message m reply => .message (message m) reply
  | .Checkpoint c => .checkpoint (checkpoint c)
  | .Interrupted note => .interrupted note
  | .Parked call => .parked call.val
  | .Unparked call => .unparked call.val
  | .Record => .record
  | .Finished c => .finished (c.map cause)

def rule : rules.Rule → Rule
  | .Unanswered => .unanswered
  | .MisplacedCall => .misplacedCall
  | .DuplicateCall => .duplicateCall
  | .MisplacedResult => .misplacedResult
  | .OrphanResult => .orphanResult
  | .EmptyToolMessage => .emptyToolMessage
  | .NotAssistant => .notAssistant
  | .NotUser => .notUser
  | .TurnOverflow => .turnOverflow
  | .CannotPark => .cannotPark
  | .CannotUnpark => .cannotUnpark
  | .CheckpointOpen => .checkpointOpen
  | .CheckpointEmpty => .checkpointEmpty
  | .CheckpointTurns => .checkpointTurns
  | .CheckpointReply => .checkpointReply
  | .CheckpointInterrupted => .checkpointInterrupted

/-- A kernel `History`'s fields. -/
def history (h : rules.History) : St :=
  ⟨ids h.open.val, ids h.parked.val, h.turns.val, h.empty, h.reply, h.interrupted⟩

/-- What a function that returns `Result<History, Rule>` returned. -/
def result : core.result.Result rules.History rules.Rule → Except Rule St
  | .Ok h => .ok (history h)
  | .Err r => .error (rule r)

end History.View
