import Generated.Kernel
import History.Theorems
import Machine.Theorems

/-!
What the theorems rest on. `mise run prove` runs this file after the build. It fails if a theorem
listed here is missing, or if anything in the translation or the proofs uses an axiom beyond Lean's
three standard ones; `sorry` is such an axiom.
-/

open Lean Elab Command

/-- The theorems the README states. -/
def exported : List Name := [
  -- The history rules.
  -- 1. Every function returns.
  ``History.check_total, ``History.apply_total, ``History.restore_total, ``History.replay_total,
  -- 2. The rules are exact.
  ``History.check_exact, ``History.apply_exact, ``History.refused, ``History.restore_exact,
  ``History.applyAll_exact, ``History.reached_legal, ``History.reached_start,
  -- 3. What a history's fields say.
  ``History.open_means, ``History.parked_means, ``History.turns_means, ``History.is_empty_means,
  ``History.ends_in_reply_means, ``History.is_interrupted_means,
  -- 4. Replay and checkpoints.
  ``History.replay_legal, ``History.replay_legal_suffix, ``History.replay_ignores_before,
  ``History.replay_exact_without, ``History.replay_exact, ``History.replay_accepts_an_end,
  ``History.replay_refuses_at, ``History.replay_refuses_from,
  -- 5. New instructions.
  ``History.instructed_accepted, ``History.instructed_replays,
  -- 6. Consequences.
  ``History.reached_valid, ``History.one_result, ``History.result_has_use,
  ``History.only_tools_between, ``History.reply_after_answers, ``History.Valid.one_result,
  ``History.Valid.only_tools_between, ``History.no_turns_of_empty,
  -- The state machine.
  -- 1. `step` always returns.
  ``Machine.new_total, ``Machine.step_total,
  -- 2. Every write is legal.
  ``Machine.writes_legal, ``Machine.spawned_legal, ``Machine.resumed_legal,
  -- 3. When the kernel writes.
  ``Machine.writes_orderly,
  -- 4. The finish.
  ``Machine.stop_recorded, ``Machine.finish_closes,
  -- 5. One reply for each ticket.
  ``Machine.one_reply,
  -- 6. Interrupts.
  ``Machine.interrupt_reported, ``Machine.report_answered, ``Machine.interrupted_learns,
  ``Machine.one_interrupt, ``Machine.interrupt_answered, ``Machine.wait_answered,
  -- 7. Calls.
  ``Machine.call_starts, ``Machine.call_results, ``Machine.calls_limited,
  ``Machine.calls_in_order, ``Machine.dropped_answers, ``Machine.dropped_reply_answers,
  -- 8. Deliveries.
  ``Machine.deliveries_in_order,
  -- 9. Progress.
  ``Machine.nothing_stalls, ``Machine.no_lost_wakeup, ``Machine.nothing_starts,
  ``Machine.asks_bounded, ``Machine.stopped_ends, ``Machine.told_to_stop,
  ``Machine.interrupt_stops, ``Machine.dropped_told, ``Machine.told_once,
  -- 11. Operations.
  ``Machine.one_at_a_time, ``Machine.dropped_answers_first,
  ``Machine.dropped_reply_answers_first, ``Machine.reply_names,
  -- 12. What is done, and the end.
  ``Machine.completed_durable, ``Machine.finished_last, ``Machine.over_finished]

def standard : List Name := [``propext, ``Classical.choice, ``Quot.sound]

/-- Add `c` and everything it rests on to the state. -/
partial def visit (env : Environment) (c : Name) : StateM NameSet Unit := do
  unless (← get).contains c do
    modify (·.insert c)
    if let some info := env.find? c then
      info.type.getUsedConstants.forM (visit env)
      if let some value := info.value? (allowOpaque := true) then
        value.getUsedConstants.forM (visit env)
      if let .inductInfo type := info then type.ctors.forM (visit env)

/-- The axioms that any of `cs` rests on. -/
def axiomsOf (env : Environment) (cs : List Name) : List Name :=
  ((cs.forM (visit env)).run {}).2.toList.filter fun c => env.find? c matches some (.axiomInfo _)

run_cmd do
  let env ← getEnv
  let modules := (env.header.moduleNames.zip env.header.moduleData).toList
  let ours := (modules.filter fun m => [`Generated, `History, `Machine].contains m.1.getRoot).flatMap
    fun m => m.2.constNames.toList
  for c in exported do
    unless env.find? c matches some (.thmInfo _) do throwError "{c} is not a theorem"
    IO.println s!"{c}: {axiomsOf env [c]}"
  let used := axiomsOf env ours
  IO.println s!"all {ours.length} declarations: {used}"
  let extra := used.filter (!standard.contains ·)
  unless extra.isEmpty do
    let culprits := ours.filter fun c => (axiomsOf env [c]).any extra.contains
    throwError "{extra} used by {culprits}"
