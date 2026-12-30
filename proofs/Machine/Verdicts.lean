import Machine.Size
import Machine.Turns

/-!
# What a reply names, and when that was decided
-/

namespace Machine

open History

/-- The event is not of the work of the operation `op`, and not a write. -/
def Event.Mute (op : Nat) : Event → Prop
  | .effect (.run other) | .effect (.startCall other _) => other ≠ op
  | .effect (.write _) => False
  | _ => True

/-- `op` starts nothing in `log`, and records alone are written. -/
def Waits (op : Nat) (log : List Event) : Prop := ∀ e ∈ log, e.Mute op ∨
  ∃ items, e = .effect (.write items) ∧ items.map (·.entry) = [.record]

/-- The items are more than a record, and none is what a call returned. -/
def IsLast (items : List Item) : Prop := (∃ item ∈ items, item.entry ≠ .record) ∧
  ∀ item ∈ items, ∀ dispatch call, item.source ≠ .returned dispatch call

/-- In `log` the last write of `op` was handed to the journal, after records at most, and `op` did
nothing else. -/
def WritesLast (op : Nat) (log : List Event) : Prop := ∃ before items after,
  log = before ++ .effect (.write items) :: after ∧ Waits op before ∧
    IsLast items ∧ ∀ e ∈ after, e.Mute op

/-- `log` is all that passed between the end of `op` and its reply: that came at once, or once the
last write of `op` was answered. -/
def Concludes (op : Nat) (log : List Event) : Prop :=
  (∀ e ∈ log, e.isEffect ∧ e.Mute op) ∨ WritesLast op log

/-- The chain of `op` ended with the last input of `log`. -/
def ChainEnded (log : List Event) (op : Nat) : Prop := ∃ past i rest,
  log = past ++ .input i :: rest ∧ (∀ e ∈ rest, e.isEffect) ∧ ChainRuns past op ∧ i.ends op

/-- The calls that `op` started ended. -/
def CallsEnded (log : List Event) (op : Nat) : Prop :=
  (∃ call, .effect (.startCall op call) ∈ log) ∧ ∀ call, (op, call) ∉ running log

/-- The turn of `op` came, and it started nothing: the operations before it were answered, or are
samples as `op` is. -/
def TurnCame (log : List Event) (op : Nat) : Prop :=
  .effect (.run op) ∉ log ∧ (∀ call, .effect (.startCall op call) ∉ log) ∧
    ∀ earlier < op, ∀ request, Operation log earlier request → earlier ∈ replies log ∨
      request = .sample ∧ Operation log op .sample

/-- The journal is writing a record, or nothing. -/
def RecordAloft (log : List Event) : Prop :=
  ∀ entries, (book log).flight = some entries → entries = [.record]

/-- What the reply to `op` says was decided once `before` had passed, and `after` is what passed
from then on until the reply: the chain of `op` ended, or its calls did and what they returned is
durable, or its turn came and it started nothing. In the last case it is not told `Completed`. -/
def Decided (before after : List Event) (op : Nat) (reply : Reply) : Prop :=
  ChainEnded before op ∨
    (CallsEnded before op ∨ TurnCame before op ∧ reply ≠ .ok .completed) ∧
      RecordAloft before ∧ Concludes op after

/-- A call was open in the journal when the turn of `op` came. `base` is the journal the agent
continues. -/
def FoundOpen (base : List Entry) (log : List Event) (op : Nat) : Prop := ∃ before after,
  log = before ++ after ∧ TurnCame before op ∧
    openCalls (origin base) (later base ++ durable before) ≠ []

/-- An operation before `op` was dropped, and none but samples has begun since, so what it left may
still be written. -/
def Leaving (log : List Event) (op : Nat) : Prop := ∃ earlier < op,
  .input (.drop earlier) ∈ log ∧ ∀ next, earlier < next → ∀ request, Operation log next request →
    request ≠ .sample → ∀ event ∈ log, ¬ event.Begins next

/-- The write of `items` after `before` answers no call for `op`: it answers none, or it is the
report of an interrupt, or an operation before `op` left it. -/
def Spares (before : List Event) (items : List Item) (op : Nat) : Prop :=
  (∀ item ∈ items, ∀ call, ¬ item.entry.answers call) ∨
    (∃ item ∈ items, ∃ note, item.entry = .interrupted note) ∨ Leaving before op

/-- No call is open in the journal, nor was one when the turn of `op` came: what was written since
then answered none for `op`. -/
structure FoundNone (base : List Entry) (log : List Event) (op : Nat) : Prop where
  closed : openCalls (origin base) (later base ++ durable log) = []
  since : ∀ before items rest, log = before ++ .effect (.write items) :: rest →
    IsOperation before op → TurnCame before op → Spares before items op

/-- The operation `op` was asked for with the last input of `log`. -/
def JustAsked (log : List Event) (op : Nat) (request : Request) : Prop := ∃ past rest,
  log = past ++ .input (.begin op request) :: rest ∧ ∀ e ∈ rest, e.isEffect

/-- `reply` says the first of these that applies to `op` after `log`: the stop, the interrupt, and
its own result. -/
inductive Names (log : List Event) (op : Nat) : Reply → Prop
  | stop {cause : Cause} : recorded log = some cause → Names log op (.error (.stopped cause))
  | interrupt {by_ : Nat} : recorded log = none → Accepted log by_ ∨ Cut log by_ op →
    Names log op (.error .interrupted)
  | own {reply : Reply} : recorded log = none → (∀ by_, ¬ Accepted log by_) → reply.isOwn = true →
    Names log op reply

end Machine
