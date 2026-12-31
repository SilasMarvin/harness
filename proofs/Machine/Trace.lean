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

/-- The journal's entries that were acknowledged as durable. -/
abbrev durable (log : List Event) : List Entry := (book log).durable

/-- Every entry handed to the journal, whether or not it became durable. -/
def handed (log : List Event) : List Entry := log.flatMap fun
  | .effect (.write items) => items.map (·.entry)
  | _ => []

/-- The write that the journal has not answered, if there is one. -/
def inFlight (log : List Event) : Option (List Item) := log.foldl (init := none) fun last e =>
  match e with
  | .effect (.write items) => some items
  | .input (.written _) => none
  | _ => last

/-- The journal answered the write of `es` with `how`. -/
def Answered (log : List Event) (es : List Entry) (how : Written) : Prop :=
  ∃ past rest, log = past ++ .input (.written how) :: rest ∧ (book past).flight = some es

/-- A write failed. -/
def Failed (log : List Event) : Prop := ∃ es how, Answered log es how ∧ how ≠ .durable

/-- The journal may be another agent's by now: the write that failed was that of a resume, or that
of a spawn, refused because the agent is journaled already. -/
def Superseded (log : List Event) : Prop := ∃ es how, Answered log es how ∧
  (how ≠ .durable ∧ .spawned true ∈ es ∨ how = .refused ∧ .spawned false ∈ es)

/-- The tickets the kernel took, oldest first. It refuses one that is not greater than all
before it. -/
def admitted (log : List Event) : List Nat := log.foldl (init := []) fun taken e =>
  match e with
  | .input i => match i.ticket with
    | some op => if taken.getLastD 0 < op then taken ++ [op] else taken
    | none => taken
  | _ => taken

/-- The tickets that were answered, oldest first. -/
def replies (log : List Event) : List Nat := log.filterMap fun
  | .effect (.reply op _) => some op
  | _ => none

/-- The cause of the stop that the kernel recorded, if it did. -/
def recorded (log : List Event) : Option Cause := log.findSome? fun
  | .effect (.stopped cause) => some cause
  | _ => none

/-- `P past items` holds of each write, with `past` what happened before it. -/
def EachWrite (P : List Event → List Item → Prop) (log : List Event) : Prop :=
  ∀ past items rest, log = past ++ .effect (.write items) :: rest → P past items

/-- When something may be written, and what. -/
structure Orderly (past : List Event) (items : List Item) : Prop where
  /-- No other write is unacknowledged. -/
  alone : (book past).flight = none
  /-- The agent has not finished. -/
  unfinished : ∀ cause, .finished cause ∉ handed past
  /-- If the write finishes it, that is the last entry. -/
  last : ∀ before cause after, items.map (·.entry) = before ++ .finished cause :: after → after = []
  /-- After a failed write there is nothing but the finish. -/
  failed : Failed past → ∃ cause, items.map (·.entry) = [.finished cause]
  /-- If another may run the agent, not even that. -/
  ours : ¬ Superseded past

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

/-- `es` may follow the journal `base`, as far as it shows: from its newest checkpoint on. -/
def Extends (base es : List Entry) : Prop := LegalFrom (origin base) (later base ++ es)

/-- `base` is the journal the agent continues: that of a resume, or none for a new agent. The
`Spawned` that is written says which it is. -/
inductive Continues (log : List Event) : List Entry → Prop
  | spawned : .spawned true ∉ handed log → Continues log []
  | resumed {op : Nat} {base : List Entry} {seed : List Msg} :
    .input (.resume op base seed) ∈ log → .spawned false ∉ handed log → Continues log base

/-- The item reports the interrupt with ticket `op`. -/
def Item.reports (op : Nat) : Item → Bool
  | ⟨.interrupted _, .interrupt other⟩ => other = op
  | _ => false

/-- How many items that were handed to the journal report the interrupt `op`. -/
def reports (op : Nat) (log : List Event) : Nat :=
  (log.flatMap fun
    | .effect (.write items) => items
    | _ => []).countP (·.reports op)

/-- `items` report the interrupt `op`, after the journal `base` that the agent continues and the
entries `durable`. -/
structure Reports (base durable : List Entry) (op : Nat) (items : List Item) : Prop where
  last : ∃ front note, items = front ++ [⟨.interrupted note, .interrupt op⟩]
  /-- Each call that was open is answered in the same write. -/
  answers : ∀ call ∈ openCalls (origin base) (later base ++ durable),
    ∃ item ∈ items, item.entry.answers call
  closed : openCalls (origin base) (later base ++ (durable ++ items.map (·.entry))) = []

/-- The calls that run, each with its dispatch: those that were started and have not ended. -/
def running (log : List Event) : List (Nat × Nat) := log.foldl (init := []) fun calls e =>
  match e with
  | .effect (.startCall dispatch call) => calls ++ [(dispatch, call)]
  | .input (.callEnded dispatch call _) => calls.filter (· ≠ (dispatch, call))
  | _ => calls

/-- The calls that `dispatch` started, oldest first. -/
def started (dispatch : Nat) (log : List Event) : List Nat := log.filterMap fun
  | .effect (.startCall other call) => if other = dispatch then some call else none
  | _ => none

/-- The operations whose chains were told to stop, oldest first. -/
def aborted (log : List Event) : List Nat := log.filterMap fun
  | .effect (.abort op _) => some op
  | _ => none

/-- The calls that were told to stop, each with its dispatch, oldest first. -/
def abortedCalls (log : List Event) : List (Nat × Nat) := log.filterMap fun
  | .effect (.abortCall dispatch call _) => some (dispatch, call)
  | _ => none

/-- How many deliveries were queued. -/
def queued (log : List Event) : Nat := log.countP fun
  | .effect (.queued _) => true
  | _ => false

/-- How many deliveries were taken. -/
def taken (log : List Event) : Nat := log.countP fun
  | .effect (.reply _ (.ok (.took _))) => true
  | _ => false

/-- The input brings the message `m` under the ticket `op`: with a request, or as what its chain
returned. -/
inductive Input.Brings (op : Nat) (m : Msg) : Input → Prop
  | spawn {seed : List Msg} : m ∈ seed → Brings op m (.spawn op seed)
  | resume {journal : List Entry} {seed : List Msg} : m ∈ seed →
    Brings op m (.resume op journal seed)
  | push {messages : List Msg} : m ∈ messages → Brings op m (.begin op (.push messages))
  | checkpoint {messages : List Msg} : m ∈ messages →
    Brings op m (.begin op (.checkpoint messages))
  | context {messages : List Msg} : m ∈ messages →
    Brings op m (.contextEnded op (.replace messages))
  | reply {text : Bool} : Brings op m (.modelEnded op (some m) text)
  | note : Brings op m (.interrupt op (some m))
  | noteOf {delivery : Nat} : Brings op m (.interruptDelivery op delivery (some m))

/-- Where a result for `call` may come from, after `past`. -/
inductive ResultFrom (past : List Event) (call : Nat) : Source → Prop
  /-- The call was running and returned. -/
  | returned {dispatch : Nat} {before after : List Event} :
    past = before ++ .input (.callEnded dispatch call .returned) :: after →
    (dispatch, call) ∈ running before → ResultFrom past call (.returned dispatch call)
  /-- The agent gave a message with it. -/
  | given {op : Nat} {i : Input} {m : Msg} : .input i ∈ past → i.Brings op m → call ∈ m.results →
    ResultFrom past call (.given op)
  /-- The kernel answers the call itself. -/
  | cancelled : ResultFrom past call .cancelled
  | unknown : ResultFrom past call .unknown
  | recovered : ResultFrom past call .recovered

/-- What a write that finishes the agent says. `base` is the journal the agent continues. -/
structure Finishing (keepParked : Bool) (base : List Entry) (past : List Event)
    (items : List Item) : Prop where
  /-- It names the stop that was recorded. -/
  cause : ∀ c, .finished c ∈ items.map (·.entry) → c = recorded past
  /-- Unless a write failed, it leaves no call open but those the agent keeps parked. -/
  closed : (∃ c, .finished c ∈ items.map (·.entry)) → ¬ Failed past →
    ∀ call ∈ openCalls (origin base) (later base ++ durable past ++ items.map (·.entry)),
      IsParked (later base ++ durable past ++ items.map (·.entry)) call ∧ keepParked = true ∧
        (recorded past = none ∨ recorded past = some .shutDown)

end Machine
