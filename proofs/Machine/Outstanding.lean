import Machine.Asks

/-!
# What the driver answered, and what it still owes
-/

namespace Machine

/-- The event `x` settles what `ask` asked for: the driver said how it ended or that nobody waits
for it any more, or the kernel called it off. -/
def Event.Settles (log : List Event) (ask x : Event) : Prop := match ask with
  | .effect (.write _) => ∃ how, x = .input (.written how)
  | .effect (.run op) => x.EndsChain log op
  | .effect (.startCall dispatch call) => ∃ how, x = .input (.callEnded dispatch call how)
  | .effect (.recover call) => x = .input (.recovered call) ∨ x = .effect .stopRecovery
  | .effect (.closeChildren _) => x = .input .childrenClosed
  | _ => False

/-- After `log`, the input `i` settles something that was asked for and was not settled before. -/
def Input.Answers (log : List Event) (i : Input) : Prop :=
  ∃ past ask rest, log = past ++ ask :: rest ∧ ask.isAsk = true ∧ ask.Settles log (.input i) ∧
    ∀ x ∈ rest, ¬ ask.Settles log x

open Classical in
/-- How many of the inputs in `log` answered something, each after what is before it. -/
noncomputable def answers (log : List Event) : Nat := (List.range log.length).countP fun n =>
  decide (∃ i, log[n]? = some (.input i) ∧ i.Answers (log.take n))

end Machine
