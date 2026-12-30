import Machine.Interrupts

/-!
# When an operation begins, and what it does
-/

namespace Machine

open History

/-- The kernel took the ticket `op`, which `request` asked for an operation with. -/
def Operation (log : List Event) (op : Nat) (request : Request) : Prop :=
  brought log op = some (.begin op request) ∧ op ∈ admitted log

def IsOperation (log : List Event) (op : Nat) : Prop := ∃ request, Operation log op request

/-- The item is written for the operation `op`: a message it brought or returned, what it had said
when it was cut, or what one of its calls returned. A record is not: that of a sample's usage may be
written long after the sample. -/
def Item.IsOf (op : Nat) (item : Item) : Prop := item.entry ≠ .record ∧ match item.source with
  | .given other | .cut other | .returned other _ => other = op
  | _ => False

/-- The event is of the operation `op`: its chain or one of its calls is started or told to stop,
something is written for it, or it is answered. -/
def Event.IsOf (op : Nat) : Event → Prop
  | .effect (.run other) | .effect (.abort other _) | .effect (.startCall other _)
  | .effect (.abortCall other _ _) | .effect (.reply other _) => other = op
  | .effect (.write items) => ∃ item ∈ items, item.IsOf op
  | _ => False

/-- The event shows that the operation `op` has begun: its chain is started, or one of its calls,
or messages of it are written. An operation that does none of these shows it by its reply. Two
replies do not, as one that never began may get them: that it was dropped, and that the agent does
not run. -/
def Event.Begins (op : Nat) : Event → Prop
  | .effect (.run other) | .effect (.startCall other _) => other = op
  | .effect (.write items) => ∃ item ∈ items, item.entry ≠ .record ∧ item.source = .given op
  | .effect (.reply other r) => other = op ∧ r ≠ .error .dropped ∧ r ≠ .error .closed
  | _ => False

end Machine
