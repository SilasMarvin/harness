/-!
# The history rules

What an agent's history may be, stated over a whole journal with ordinary lists and numbers. It is
written from `crates/harness-kernel`'s documentation. Nothing here refers to the Rust code or its
translation; `History.Theorems` relates the two.
-/

namespace History

/-! ## What a journal holds -/

inductive Role where
  | system | user | assistant | tool
deriving DecidableEq, Repr

/-- The shape of a message. -/
structure Msg where
  role : Role
  /-- The tool uses it holds, in order. -/
  uses : List Nat
  /-- The calls its tool results answer, in order. -/
  results : List Nat
deriving DecidableEq, Repr

/-- A history that replaces the one before it. -/
structure Ckpt where
  messages : List Msg
  /-- The agent's turns so far. -/
  turns : Nat
  /-- The last message is a model reply. -/
  reply : Bool
  /-- The agent was interrupted, and nothing has been appended since. -/
  interrupted : Bool
deriving DecidableEq, Repr

inductive Cause where
  | cancelled | parentFinished | shutDown
deriving DecidableEq, Repr

/-- One durable event of an agent. The rules read neither `resumed`, `note` nor `cause`, and they do
not say where `spawned` and `finished` come. -/
inductive Entry where
  | spawned (resumed : Bool)
  /-- `reply`: a model call of the agent produced the message. -/
  | message (m : Msg) (reply : Bool)
  | checkpoint (c : Ckpt)
  /-- `note`: the message before it is the interrupt's note. -/
  | interrupted (note : Bool)
  | parked (call : Nat)
  | unparked (call : Nat)
  | record
  | finished (cause : Option Cause)
deriving DecidableEq, Repr

/-- The largest number of turns that can be counted, `u32::MAX`. -/
def maxTurns : Nat := 4294967295

/-! ## Message lists -/

/-- The tool uses that no later message has a result for, in order. -/
def unanswered : List Msg → List Nat
  | [] => []
  | m :: later => m.uses.filter (fun call => ∀ l ∈ later, call ∉ l.results) ++ unanswered later

/-- `m` may follow the messages `before`. -/
structure Fits (before : List Msg) (m : Msg) : Prop where
  /-- While calls are open, only tool messages follow. -/
  waits : unanswered before ≠ [] → m.role = .tool
  /-- Tool uses appear only in assistant messages. -/
  usesPlaced : m.uses ≠ [] → m.role = .assistant
  /-- A message's tool uses have different ids. -/
  usesDistinct : m.uses.Nodup
  /-- Results appear only in tool messages, and a tool message has at least one. -/
  resultsPlaced : m.results ≠ [] ↔ m.role = .tool
  /-- Each result answers a call that is open. -/
  resultsAnswer : ∀ call ∈ m.results, call ∈ unanswered before
  /-- No two answer the same one. -/
  resultsDistinct : m.results.Nodup

/-- Every message may follow those before it. -/
def Valid (ms : List Msg) : Prop :=
  ∀ before m after, ms = before ++ m :: after → Fits before m

def assistants (ms : List Msg) : Nat := ms.countP (·.role = .assistant)

/-- A checkpoint that can be read without what came before it. -/
structure Standalone (c : Ckpt) : Prop where
  valid : Valid c.messages
  /-- It has no open calls. -/
  answered : unanswered c.messages = []
  /-- The agent has had at least the turns whose messages are kept, and no more than can be
  counted. -/
  turnsKept : assistants c.messages ≤ c.turns
  turnsBound : c.turns ≤ maxTurns
  /-- An empty history has had none. -/
  emptyTurns : c.messages = [] → c.turns = 0
  /-- If the history ends in a reply, its last message is an assistant message. -/
  replyKept : c.reply = true → ∃ m, c.messages.getLast? = some m ∧ m.role = .assistant

/-! ## Journals

`start` is the checkpoint a journal continues from; `Ckpt.empty` for a new agent. -/

/-- The history of a new agent. -/
def Ckpt.empty : Ckpt := ⟨[], 0, false, false⟩

/-- The history's messages: each message is appended, and a checkpoint replaces them all. -/
def messages (start : Ckpt) (es : List Entry) : List Msg :=
  es.foldl (init := start.messages) fun ms e =>
    match e with
    | .message m _ => ms ++ [m]
    | .checkpoint c => c.messages
    | _ => ms

def Entry.isMessage : Entry → Bool
  | .message _ _ => true
  | _ => false

def Entry.isCheckpoint : Entry → Bool
  | .checkpoint _ => true
  | _ => false

def Entry.isTurn : Entry → Bool
  | .message m _ => m.role = .assistant
  | _ => false

/-- The entry has a result for `call`. -/
def Entry.answers (call : Nat) : Entry → Prop
  | .message m _ => call ∈ m.results
  | _ => False

/-- The assistant messages appended over the agent's life. Checkpoints do not change it. -/
def turns (start : Ckpt) (es : List Entry) : Nat := start.turns + es.countP (·.isTurn)

/-- Some entry of `es` is a `mark`, and none after it is an `undo`. -/
def Since (mark undo : Entry → Prop) (es : List Entry) : Prop :=
  ∃ before e after, es = before ++ e :: after ∧ mark e ∧ ∀ a ∈ after, ¬ undo a

/-- The last message appended was a model reply. -/
def EndsInReply (start : Ckpt) (es : List Entry) : Prop :=
  Since (fun e => ∃ m, e = .message m true) (·.isMessage) es ∨
    start.reply = true ∧ ∀ e ∈ es, ¬ e.isMessage

/-- The agent was interrupted, and nothing has been appended since. -/
def IsInterrupted (start : Ckpt) (es : List Entry) : Prop :=
  Since (fun e => ∃ note, e = .interrupted note) (·.isMessage) es ∨
    start.interrupted = true ∧ ∀ e ∈ es, ¬ e.isMessage

/-- `call` was parked, and neither unparked nor answered since. -/
def IsParked (es : List Entry) (call : Nat) : Prop :=
  Since (· = .parked call) (fun e => e = .unparked call ∨ e.answers call) es

/-- The calls that are open after `es`, in order. -/
def openCalls (start : Ckpt) (es : List Entry) : List Nat := unanswered (messages start es)

/-- The rules: `e` may come after the entries `past`. -/
def Allowed (start : Ckpt) (past : List Entry) : Entry → Prop
  | .message m reply =>
    Fits (messages start past) m ∧
    -- A model reply is an assistant message.
    (reply = true → m.role = .assistant) ∧
    -- The turns can still be counted.
    (m.role = .assistant → turns start past < maxTurns)
  | .checkpoint c =>
    openCalls start past = [] ∧
    Standalone c ∧
    -- It is empty only if the history is.
    (c.messages = [] → messages start past = []) ∧
    -- It carries on the turn count, and whether the history ends in a reply or an interrupt.
    c.turns = turns start past ∧
    (c.reply = true ↔ EndsInReply start past) ∧
    (c.interrupted = true ↔ IsInterrupted start past)
  | .interrupted _ => openCalls start past = []
  | .parked call => call ∈ openCalls start past ∧ ¬ IsParked past call
  | .unparked call => IsParked past call
  | .spawned _ | .record | .finished _ => True

/-- Every entry may come after those before it. -/
def LegalFrom (start : Ckpt) (es : List Entry) : Prop :=
  ∀ past e rest, es = past ++ e :: rest → Allowed start past e

/-- A legal journal of an agent, from its first entry. -/
def Legal (es : List Entry) : Prop := LegalFrom .empty es

end History
