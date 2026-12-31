import Machine.Interrupts

/-!
# What it is to drop a dispatch, or a call to the model
-/

namespace Machine

open History

/-- After `before`, the input `i` drops the dispatch `op`: that was asked for and has no answer, and
the driver drops it or the policy returned. -/
structure Abandons (before : List Event) (op : Nat) (i : Input) : Prop where
  dispatch : ∃ max, brought before op = some (.begin op (.dispatch max))
  taken : op ∈ admitted before
  unanswered : op ∉ replies before
  drops : i = .drop op ∨ i = .returned

/-- The entries `es` go on from `before`, and one that they add answers `call`. -/
def AnsweredSince (before : List Entry) (call : Nat) (es : List Entry) : Prop :=
  ∃ since, es = before ++ since ∧ ∃ e ∈ since, e.answers call

/-- The operation `op` ended well, and nothing happened to it since: the driver did not drop it, and
every other operation that was asked for had its answer before. -/
def JustEnded (log : List Event) (op : Nat) : Prop := ∃ past after,
  log = past ++ .effect (.reply op (.ok .completed)) :: after ∧ .input (.drop op) ∉ after ∧
    ∀ other request, brought log other = some (.begin other request) → other ∈ admitted log →
      other = op ∨ other ∈ replies past

/-- After `before`, the input `i` drops the call to the model `op`, which may be that of a step: the
driver drops it or the policy returns. The call has no answer yet, or its reply is durable and no
other operation came after it: so it is while a step waits for its dispatch. -/
structure AbandonsCall (before : List Event) (op : Nat) (i : Input) : Prop where
  call : brought before op = some (.begin op .call) ∨ brought before op = some (.begin op .step)
  taken : op ∈ admitted before
  current : op ∉ replies before ∨ JustEnded before op
  drops : i = .drop op ∨ i = .returned

end Machine
