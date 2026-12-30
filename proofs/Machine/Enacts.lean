import Machine.Verdicts

/-!
# What makes a request done
-/

namespace Machine

open History

/-- The last input of `log` is `i`: what follows are effects. -/
def JustTook (log : List Event) (i : Input) : Prop := ∃ past rest,
  log = past ++ .input i :: rest ∧ ∀ e ∈ rest, e.isEffect

/-- With the last input of `log` the journal acknowledged the write of `items` as durable. -/
def JustDurable (log : List Event) (items : List Item) : Prop := ∃ past rest,
  log = past ++ .input (.written .durable) :: rest ∧ (∀ e ∈ rest, e.isEffect) ∧
    inFlight past = some items

/-- The messages as they are journaled that the ticket `op` brought. -/
def given (op : Nat) (messages : List Msg) : List Item :=
  messages.map fun m => ⟨.message m false, .given op⟩

/-- `items` are what is journaled for what `input` asks for with the ticket `op`. For a call to the
model and for a context update that depends on how the chain of `op` ended. -/
inductive Enacts (log : List Event) (op : Nat) : List Item → Input → Prop
  | spawn {seed : List Msg} :
    Enacts log op (⟨.spawned false, .agent⟩ :: given op seed) (.spawn op seed)
  /-- With an answer to the calls that the journal left open, if there is one. -/
  | resume {journal : List Entry} {seed : List Msg} {recovered : List Item} :
    (∀ item ∈ recovered, item.source = .recovered) →
    Enacts log op (⟨.spawned true, .agent⟩ :: recovered ++ given op seed) (.resume op journal seed)
  | push {messages : List Msg} : Enacts log op (given op messages) (.begin op (.push messages))
  | checkpoint {c : Ckpt} :
    Enacts log op [⟨.checkpoint c, .given op⟩] (.begin op (.checkpoint c.messages))
  | context {c : Ckpt} : .input (.contextEnded op (.replace c.messages)) ∈ log →
    Enacts log op [⟨.checkpoint c, .given op⟩] (.begin op .context)
  | call {m : Msg} {text : Bool} {request : Request} : request = .call ∨ request = .step →
    .input (.modelEnded op (some m) text) ∈ log →
    Enacts log op [⟨.message m true, .given op⟩] (.begin op request)
  /-- The record holds the usage. The reply is not journaled. -/
  | sample {m : Msg} {text : Bool} : .input (.modelEnded op (some m) text) ∈ log →
    Enacts log op [⟨.record, .given op⟩] (.begin op .sample)
  | record : Enacts log op [⟨.record, .given op⟩] (.record op)
  | park {dispatch call : Nat} : Enacts log op [⟨.parked call, .agent⟩] (.park op dispatch call)
  | unpark {dispatch call : Nat} :
    Enacts log op [⟨.unparked call, .agent⟩] (.unpark op dispatch call)

/-- What `input` asks for with the ticket `op` holds after `log`: the journal needs no write for it.
`base` is the journal the agent continues. -/
inductive Stands (base : List Entry) (log : List Event) (op : Nat) : Input → Prop
  | push : Stands base log op (.begin op (.push []))
  /-- The chain changed nothing. -/
  | context : JustTook log (.contextEnded op .same) → Stands base log op (.begin op .context)
  /-- Each call has a result in the journal. -/
  | dispatch {max : Nat} : openCalls (origin base) (later base ++ durable log) = [] →
    Stands base log op (.begin op (.dispatch max))
  /-- The call was parked when it started, and is in the journal. -/
  | park {dispatch call : Nat} : IsParked (later base ++ durable log) call →
    Stands base log op (.park op dispatch call)

end Machine
