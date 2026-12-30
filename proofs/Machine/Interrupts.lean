import Machine.Asks

/-!
# What the log says of interrupts
-/

namespace Machine

open History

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

/-- An operation that the policy asked for has no answer. One that is dropped is answered `Dropped`
at once. -/
def InProgress (log : List Event) : Prop := ∃ op request,
  brought log op = some (.begin op request) ∧ op ∈ admitted log ∧ op ∉ replies log

/-- The policy is between the two operations of a step: that was answered `Completed` with some of
its calls left open, no operation was asked for since, and the step was not dropped. `base` is the
journal the agent continues. -/
def Between (log : List Event) : Prop := ∃ op before after base,
  brought log op = some (.begin op .step) ∧
    log = before ++ .effect (.reply op (.ok .completed)) :: after ∧
    Continues log base ∧ openCalls (origin base) (later base ++ durable log) ≠ [] ∧
    .input (.drop op) ∉ after ∧
    ∀ other request, brought log other = some (.begin other request) → other ∈ admitted log →
      other ∈ admitted before

/-- Another wait for input than `op` has no answer, and another interrupt than `interrupt` is
accepted: the wait is told of that. -/
def OtherTold (log : List Event) (op interrupt : Nat) : Prop := ∃ other older,
  other ≠ op ∧ brought log other = some (.receive other .ready) ∧ other ∈ admitted log ∧
    other ∉ replies log ∧ older ≠ interrupt ∧ Accepted log older

/-- The policy came to rest: it waits for input, the inbox is open, and no operation is in
progress. -/
def AtRest (log : List Event) : Prop :=
  (∃ op, brought log op = some (.receive op .ready) ∧ op ∈ admitted log ∧ op ∉ replies log) ∧
    ¬ InProgress log ∧ .input .closeInbox ∉ log

/-- The work an interrupt was to end is over without it: the policy returned, a stop was recorded, a
write failed, or the policy came to rest just now. -/
def WorkEnded (past : List Event) : Prop :=
  .input .returned ∈ past ∨ recorded past ≠ none ∨ Failed past ∨ AtRest past

end Machine
