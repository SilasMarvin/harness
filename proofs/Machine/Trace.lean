import Machine.Io
import History.Rules

/-!
# What a run did

Functions of the inputs given to a kernel and the effects it returned, in order. The theorems about
`step` are stated with them.
-/

namespace Machine

open History

/-- What the journal of a run holds: the entries acknowledged as durable, and those handed over and
not yet acknowledged. -/
structure Book where
  durable : List Entry
  flight : Option (List Entry)

def Book.after (b : Book) : Event → Book
  | .effect (.write items) => { b with flight := some (items.map (·.entry)) }
  | .input (.written .durable) => ⟨b.durable ++ b.flight.getD [], none⟩
  | .input (.written _) => { b with flight := none }
  | _ => b

def book (log : List Event) : Book := log.foldl Book.after ⟨[], none⟩

/-- The newest checkpoint, with what comes before and after it. -/
def newest : List Entry → Option (List Entry × Ckpt × List Entry)
  | [] => none
  | e :: es => match newest es with
    | some (before, c, after) => some (e :: before, c, after)
    | none => match e with
      | .checkpoint c => some ([], c, es)
      | _ => none

/-- The history a journal continues from: its newest checkpoint, or that of a new agent. -/
def origin (journal : List Entry) : Ckpt :=
  match newest journal with
  | none => .empty
  | some (_, c, _) => c

/-- The entries of a journal after its `origin`. -/
def later (journal : List Entry) : List Entry :=
  match newest journal with
  | none => journal
  | some (_, _, after) => after

end Machine
