import Machine.Trace

/-!
# What the kernel asks of the driver, and what the driver still owes it
-/

namespace Machine

open History

/-- Some event of `log` is an `ask`, and no event after it is an `answer`. -/
def Open (ask answer : Event → Prop) (log : List Event) : Prop :=
  ∃ past e rest, log = past ++ e :: rest ∧ ask e ∧ ∀ x ∈ rest, ¬ answer x

/-- The operation that was asked for under the ticket `op`. The kernel refuses a ticket that it saw
before, so the first counts. -/
def asked (log : List Event) (op : Nat) : Option Request := log.findSome? fun
  | .input (.begin other request) => if other = op then some request else none
  | _ => none

/-- The event ends the chain of the operation `op`: the chain ended, as one for that request does,
or nobody waits for it any more. -/
def Event.EndsChain (log : List Event) (op : Nat) : Event → Prop
  | .input (.contextEnded other _) => other = op ∧ asked log op = some .context
  | .input (.modelEnded other _ _) => other = op ∧
      (asked log op = some .call ∨ asked log op = some .step ∨ asked log op = some .sample)
  | .input (.drop other) => other = op
  | .input .returned => True
  | _ => False

/-- The chain of the operation `op` was started, and has not ended. -/
def ChainRuns (log : List Event) (op : Nat) : Prop :=
  Open (· = .effect (.run op)) (·.EndsChain log op) log

/-- The driver dropped the operation `op` after it was asked for. -/
def WasDropped (log : List Event) (op : Nat) : Prop :=
  ∃ past rest, log = past ++ .input (.drop op) :: rest ∧ (asked past op).isSome

/-- The driver has answered all the kernel asked of it. -/
structure Answered.All (log : List Event) : Prop where
  /-- Every write was acknowledged, or failed. -/
  write : inFlight log = none
  /-- Every chain ended. -/
  chains : ∀ op, ¬ ChainRuns log op
  /-- Every call ended. -/
  calls : running log = []
  /-- Every recovery ended, or was called off. -/
  recoveries : ∀ call, ¬ Open (· = .effect (.recover call))
    (fun e => e = .input (.recovered call) ∨ e = .effect .stopRecovery) log
  /-- The children closed, if they were to. -/
  children : ¬ Open (fun e => ∃ cause, e = .effect (.closeChildren cause))
    (· = .input .childrenClosed) log

/-- The input asks to start the agent, under the ticket `op`. -/
def Input.Starts (op : Nat) : Input → Prop
  | .spawn other _ | .resume other _ _ => other = op
  | _ => False

/-- The agent was started, and its policy has not returned. -/
def PolicyRuns (log : List Event) : Prop := Open
  (fun e => ∃ op i, .input i ∈ log ∧ i.Starts op ∧ e = .effect (.reply op (.ok .completed)))
  (· = .input .returned) log

/-- The input is an interrupt, under the ticket `op`. -/
def Input.Interrupts (op : Nat) : Input → Prop
  | .interrupt other _ | .interruptDelivery other _ _ => other = op
  | _ => False

/-- The effect asks the driver for something it is to answer. -/
def Event.isAsk : Event → Bool
  | .effect (.write _) | .effect (.run _) | .effect (.startCall _ _) | .effect (.recover _)
  | .effect (.closeChildren _) => true
  | _ => false

def asks (log : List Event) : Nat := log.countP (·.isAsk)

/-- The input asks for an operation or a record, which may write something. -/
def Event.isRequest : Event → Bool
  | .input (.begin _ _) | .input (.record _) => true
  | _ => false

def requests (log : List Event) : Nat := log.countP (·.isRequest)

end Machine
