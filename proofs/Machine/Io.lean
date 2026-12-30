import History.Model

/-!
# What the driver tells the kernel, and what the kernel asks of it

`io.rs` over plain lists and numbers. `Machine.View` reads the translated types as these.
-/

namespace Machine

open History

inductive ContextEnd where
  | same
  | replace (messages : List Msg)
  | failed
deriving DecidableEq, Repr

inductive CallEnd where
  | returned | stopped
deriving DecidableEq, Repr

inductive Receive where
  | ready | peek | take
deriving DecidableEq, Repr

inductive Written where
  | durable | failed | refused
deriving DecidableEq, Repr

inductive Request where
  | push (messages : List Msg)
  | checkpoint (messages : List Msg)
  | context
  | call
  | step
  | sample
  | dispatch (max : Nat)
deriving DecidableEq, Repr

inductive Input where
  | spawn (op : Nat) (seed : List Msg)
  | resume (op : Nat) (journal : List Entry) (seed : List Msg)
  | recovered (call : Nat)
  | begin (op : Nat) (request : Request)
  | drop (op : Nat)
  | contextEnded (op : Nat) (how : ContextEnd)
  | modelEnded (op : Nat) (reply : Option Msg) (text : Bool)
  | callEnded (dispatch call : Nat) (how : CallEnd)
  | record (op : Nat)
  | park (op dispatch call : Nat)
  | unpark (op dispatch call : Nat)
  | deliver
  | closeInbox
  | receive (op : Nat) (how : Receive)
  | interrupt (op : Nat) (note : Option Msg)
  | interruptDelivery (op delivery : Nat) (note : Option Msg)
  | stop (cause : Cause)
  | written (how : Written)
  | returned
  | childrenClosed
deriving DecidableEq, Repr

/-- The ticket an input brings, if it asks for a reply. -/
def Input.ticket : Input → Option Nat
  | .spawn op _ | .resume op _ _ | .begin op _ | .record op | .park op _ _ | .unpark op _ _
  | .receive op _ | .interrupt op _ | .interruptDelivery op _ _ => some op
  | _ => none

inductive Source where
  | agent
  | given (op : Nat)
  | cut (op : Nat)
  | returned (dispatch call : Nat)
  | recovered
  | cancelled
  | unknown
  | interrupt (op : Nat)
deriving DecidableEq, Repr

structure Item where
  entry : Entry
  source : Source
deriving DecidableEq, Repr

inductive Outcome where
  | completed
  | took (delivery : Nat)
  | ready
  | empty
  | reported
  | ignored
deriving DecidableEq, Repr

inductive Error where
  | invalid (at_ : Nat) (rule : Rule)
  | stopped (cause : Cause)
  | interrupted
  | failed
  | journal
  | alreadyJournaled
  | stale
  | closed
  | dropped
  | notKept
  | alreadyParked
  | callOver
  | unknownDelivery
  | usedTicket
deriving DecidableEq, Repr

inductive Reply where
  | ok (outcome : Outcome)
  | error (error : Error)
deriving DecidableEq, Repr

inductive Effect where
  | write (items : List Item)
  | reply (op : Nat) (reply : Reply)
  | refused (error : Error)
  | queued (delivery : Nat)
  | recover (call : Nat)
  | stopRecovery
  | run (op : Nat)
  | abort (op : Nat) (cause : Cause)
  | startCall (dispatch call : Nat)
  | abortCall (dispatch call : Nat) (cause : Cause)
  | stopped (cause : Cause)
  | closeChildren (cause : Cause)
  | over (journaled : Bool)
deriving DecidableEq, Repr

/-- What passes between the driver and the kernel. -/
inductive Event where
  | input (i : Input)
  | effect (e : Effect)
deriving DecidableEq, Repr

end Machine
