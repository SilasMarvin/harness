import Machine.Asks

/-!
# How an agent ends
-/

namespace Machine

open History

/-- The policy ran and returned, the kernel asked to close the children after that, and they
closed. -/
def AllClosed (log : List Event) : Prop := ∃ before mid cause after,
  log = before ++ .input .returned :: mid ++ .effect (.closeChildren cause) :: after ∧
    PolicyRuns before ∧ .input .childrenClosed ∈ after

/-- The journal failed the write of the spawn, so no policy ran. -/
def SpawnFailed (log : List Event) : Prop :=
  ∃ es, Answered log es .failed ∧ .spawned false ∈ es

/-- All that is to end before the agent does has ended: the policy, the children, the chains and the
calls. -/
structure AllEnded (log : List Event) : Prop where
  policy : AllClosed log ∨ SpawnFailed log
  chains : ∀ op, ¬ ChainRuns log op
  calls : running log = []

/-- `Finished` is durable. -/
def FinishDurable (log : List Event) : Prop :=
  ∃ es cause, Answered log es .durable ∧ .finished cause ∈ es

/-- Why an agent is over without a durable `Finished`. -/
inductive Unfinished (log : List Event) : Prop
  /-- The journal has records of the agent already. -/
  | refused {es : List Entry} : Answered log es .refused → .spawned false ∈ es → Unfinished log
  /-- The write of the finish failed. -/
  | failed {es : List Entry} {how : Written} {cause : Option Cause} : Answered log es how →
    how ≠ .durable → .finished cause ∈ es → Unfinished log
  /-- So did that of a resume. -/
  | lost {es : List Entry} {how : Written} : Answered log es how → how ≠ .durable →
    .spawned true ∈ es → Unfinished log
  /-- A resume was stopped before its write. -/
  | stopped {op : Nat} {journal : List Entry} {seed : List Msg} {cause : Cause} :
    .input (.resume op journal seed) ∈ log → .input (.stop cause) ∈ log →
    (∀ items, .effect (.write items) ∉ log) → Unfinished log

/-- Why the kernel says that the agent is over. -/
def Overs (log : List Event) (journaled : Bool) : Prop :=
  journaled = true ∧ FinishDurable log ∨ journaled = false ∧ Unfinished log

end Machine
