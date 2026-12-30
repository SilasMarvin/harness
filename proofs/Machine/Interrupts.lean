import Machine.Asks

/-!
# What the log says of interrupts
-/

namespace Machine

/-- The input that brought the ticket `op`. The kernel refuses a ticket that it saw before, so the
first counts. -/
def brought (log : List Event) (op : Nat) : Option Input := log.findSome? fun
  | .input i => if i.ticket = some op then some i else none
  | _ => none

/-- The interrupt `op` was accepted and is not answered yet. One of a delivery is accepted once that
is taken, and only noted before. -/
structure Accepted (log : List Event) (op : Nat) : Prop where
  taken : op ∈ admitted log
  unanswered : op ∉ replies log
  interrupt : (∃ note, brought log op = some (.interrupt op note)) ∨
    ∃ delivery note, brought log op = some (.interruptDelivery op delivery note) ∧
      delivery ≤ Machine.taken log

/-- `past` is the log before an input of `log`, or all of it: so what passed until a step was
over. -/
def Before (past log : List Event) : Prop := past = log ∨ ∃ i rest, log = past ++ .input i :: rest

/-- The last input of `log` made `op` an accepted interrupt. -/
def NewlyAccepted (log : List Event) (op : Nat) : Prop :=
  Accepted log op ∧ ∀ past i rest, log = past ++ .input i :: rest → ¬ Accepted past op

/-- The interrupt `by_` cut the operation `op`: its chain was told to stop while that interrupt had
no answer. -/
def Cut (log : List Event) (by_ op : Nat) : Prop :=
  ∃ past cause rest, log = past ++ .effect (.abort op cause) :: rest ∧ Accepted past by_

/-- An operation `op` that is told `Interrupted` after `past` learns of the interrupt `by_`, which
was reported: the one that cut it, or if none did, the one whose report is acknowledged just now. -/
def Learns (past : List Event) (op by_ : Nat) : Prop :=
  .effect (.reply by_ (.ok .reported)) ∈ past ∧
    (Cut past by_ op ∨ (∀ other, ¬ Cut past other op) ∧
      ∃ before after, past = before ++ .effect (.reply by_ (.ok .reported)) :: after ∧
        ∀ e ∈ after, ∃ other, e = .effect (.reply other (.error .interrupted)))

/-- Some operation was told of the interrupt `by_`. -/
def ToldOf (log : List Event) (by_ : Nat) : Prop :=
  ∃ past op rest, log = past ++ .effect (.reply op (.error .interrupted)) :: rest ∧
    Learns past op by_

/-- The policy is between the two operations of a step: that was answered, and nothing began or was
dropped since. -/
def Between (log : List Event) : Prop := ∃ op, asked log op = some .step ∧
  Open (fun e => ∃ reply, e = .effect (.reply op reply))
    (fun e => e = .input (.drop op) ∨ ∃ other request, e = .input (.begin other request)) log

end Machine
