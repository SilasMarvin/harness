import History.Rules

/-!
# A model of the kernel's history

The kernel's `History` over plain lists and numbers, as total functions. It follows the Rust code;
`History.Refine` shows that the translated code computes it, and `History.Exact` that it keeps the
rules.
-/

namespace History

/-- The rule an entry breaks. -/
inductive Rule where
  | unanswered | misplacedCall | duplicateCall | misplacedResult | orphanResult | emptyToolMessage
  | notAssistant | notUser | turnOverflow | cannotPark | cannotUnpark | checkpointOpen
  | checkpointEmpty | checkpointTurns | checkpointReply | checkpointInterrupted
deriving DecidableEq, Repr

/-- `History`'s fields. -/
@[ext] structure St where
  opened : List Nat
  parked : List Nat
  turns : Nat
  empty : Bool
  reply : Bool
  interrupted : Bool
deriving DecidableEq, Repr

namespace St

def new : St := ⟨[], [], 0, true, false, false⟩

/-- `ids` but `id`. -/
def without (ids : List Nat) (id : Nat) : List Nat := ids.filter (· ≠ id)

/-- Take each result from the open and the parked calls; `none` if one answers no open call. -/
def close : List Nat → List Nat → List Nat → Option (List Nat × List Nat)
  | [], opened, parked => some (opened, parked)
  | call :: rest, opened, parked =>
    if call ∈ opened then close rest (without opened call) (without parked call) else none

def answer (s : St) (results : List Nat) : Except Rule St :=
  if results = [] then .error .emptyToolMessage
  else match close results s.opened s.parked with
    | none => .error .orphanResult
    | some (opened, parked) => .ok ⟨opened, parked, s.turns, false, false, false⟩

def append (s : St) (m : Msg) (reply : Bool) : Except Rule St :=
  if m.role ≠ .assistant ∧ reply = true then .error .notAssistant
  else if m.role ≠ .assistant ∧ m.uses ≠ [] then .error .misplacedCall
  else if m.role = .tool then s.answer m.results
  else if s.opened ≠ [] then .error .unanswered
  else if m.results ≠ [] then .error .misplacedResult
  else if ¬ m.uses.Nodup then .error .duplicateCall
  else if m.role = .assistant then
    if s.turns = maxTurns then .error .turnOverflow
    else .ok ⟨m.uses, [], s.turns + 1, false, reply, false⟩
  else .ok ⟨m.uses, [], s.turns, false, reply, false⟩

/-- Append each message, none of them as a reply. -/
def appendAll : List Msg → St → Except Rule St
  | [], s => .ok s
  | m :: ms, s => match s.append m false with
    | .ok s' => appendAll ms s'
    | .error r => .error r

def endsInAssistant (ms : List Msg) : Prop := ∃ m, ms.getLast? = some m ∧ m.role = .assistant

instance (ms : List Msg) : Decidable (endsInAssistant ms) :=
  match h : ms.getLast? with
  | none => isFalse (by simp [endsInAssistant, h])
  | some m =>
    if hr : m.role = .assistant then isTrue ⟨m, h, hr⟩
    else isFalse (by simp [endsInAssistant, h, hr])

/-- What `restore` does once the messages are appended. -/
def finish (c : Ckpt) (s : St) : Except Rule St :=
  if s.opened ≠ [] then .error .checkpointOpen
  else if s.turns > c.turns then .error .checkpointTurns
  else if c.messages = [] ∧ c.turns ≠ 0 then .error .checkpointTurns
  else if c.reply = true ∧ ¬ endsInAssistant c.messages then .error .checkpointReply
  else .ok { s with turns := c.turns, reply := c.reply, interrupted := c.interrupted }

def restore (c : Ckpt) : Except Rule St :=
  match appendAll c.messages new with
  | .ok s => finish c s
  | .error r => .error r

def replace (s : St) (c : Ckpt) : Except Rule St :=
  if s.opened ≠ [] then .error .unanswered
  else if c.messages = [] ∧ s.empty = false then .error .checkpointEmpty
  else if c.turns ≠ s.turns then .error .checkpointTurns
  else if c.reply ≠ s.reply then .error .checkpointReply
  else if c.interrupted ≠ s.interrupted then .error .checkpointInterrupted
  else restore c

/-- The history after `e`. -/
def next (s : St) : Entry → Except Rule St
  | .spawned _ | .record | .finished _ => .ok s
  | .message m reply => s.append m reply
  | .checkpoint c => s.replace c
  | .interrupted _ =>
    if s.opened ≠ [] then .error .unanswered else .ok { s with interrupted := true }
  | .parked call =>
    if call ∉ s.opened ∨ call ∈ s.parked then .error .cannotPark
    else .ok { s with parked := s.parked ++ [call] }
  | .unparked call =>
    if call ∉ s.parked then .error .cannotUnpark
    else .ok { s with parked := without s.parked call }

/-- Take every entry; an error names the first that breaks a rule by its position, counted from
`pos`. -/
def run (pos : Nat) : List Entry → St → Except (Nat × Rule) St
  | [], s => .ok s
  | e :: es, s => match s.next e with
    | .ok s' => run (pos + 1) es s'
    | .error r => .error (pos, r)

end St
end History
