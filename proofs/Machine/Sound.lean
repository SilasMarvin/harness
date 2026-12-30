import Machine.Act

/-!
# What holds of a state between any two actions
-/

namespace Machine

open History

namespace State

/-- No operation, call or wait is in progress, and none waits to begin. -/
structure Idle (s : State) : Prop where
  op : s.op = .none
  pending : s.pending = []
  samples : s.samples = []
  calls : s.calls = []
  telling : s.telling = []
  waits : s.waits = []
  landed : s.landed = none

theorem idle_iff {s : State} : s.Idle ↔ s.op = .none ∧ s.pending = [] ∧ s.samples = [] ∧
    s.calls = [] ∧ s.telling = [] ∧ s.waits = [] ∧ s.landed = none :=
  ⟨fun ⟨a, b, c, d, e, f, g⟩ => ⟨a, b, c, d, e, f, g⟩, fun ⟨a, b, c, d, e, f, g⟩ =>
      ⟨a, b, c, d, e, f, g⟩⟩

/-- The finish is last, and records alone come before it. -/
def Closes : List Then → Prop
  | [] => False
  | t :: ts => if t = .finished then ts = [] else t.isRecord ∧ Closes ts

theorem closes_append {ts : List Then} : Closes (ts ++ [.finished]) ↔ ∀ t ∈ ts, t.isRecord := by
  induction ts with
  | nil => simp [Closes]
  | cons t ts ih => by_cases h : t = .finished <;> simp [Closes, h, ih, Then.isRecord]

theorem Closes.starts {ts : List Then} (c : Closes ts) : ∀ t ∈ ts, t.isStart = false := by
  induction ts with
  | nil => simp
  | cons t ts ih =>
    unfold Closes at c
    split at c
    · subst t c; simp [Then.isStart]
    · intro u hu
      rcases List.mem_cons.mp hu with rfl | hu
      · have := c.1; cases u <;> simp_all [Then.isRecord, Then.isStart]
      · exact ih c.2 u hu

/-- What holds in each phase. -/
def InPhase (s : State) : Phase → Prop
  | .new => s.Idle ∧ s.thens = [] ∧ s.resume = none ∧ s.interrupt = none ∧ s.failed = false ∧
      s.history = .new ∧ s.taken = 0 ∧ s.resting = false
  | .starting => s.Idle ∧ s.failed = false ∧ s.taken = 0 ∧ s.resting = false ∧
      (s.resume.isSome ∧ s.thens = [] ∨ s.resume = none ∧ ∃ t, s.thens = [t] ∧ t.isStart)
  | .running => s.resume = none ∧ ∀ t ∈ s.thens, t.isStart = false ∧ t ≠ .finished
  | .finishing => s.resume = none ∧ (∀ t ∈ s.thens, t.isStart = false ∧ t ≠ .finished) ∧
      (∀ p ∈ s.pending, p.dropped = true) ∧ s.samples = [] ∧ s.telling = [] ∧ s.waits = [] ∧
      s.landed = none ∧
      s.inboxClosed = true ∧ (s.op = .none ∨ (∃ x, s.op = .reporting x) ∨ s.dropped = true)
  | .closing => s.Idle ∧ s.resume = none ∧
      (Closes s.thens ∨ s.failed = true ∧ ∀ t ∈ s.thens, t.isRecord)
  | .over => s.Idle ∧ s.resume = none ∧ s.thens = [] ∧ s.interrupt = none ∧ s.marks = [] ∧
      s.inboxClosed = true

/-- The operation in progress has its last write queued or in flight. -/
def ending : Op → Bool
  | .writing _ | .reporting _ => true
  | _ => false

structure Sound (s : State) : Prop where
  phase : s.InPhase s.phase
  /-- A dropped operation goes on for its calls or its write. -/
  dropped : s.dropped = true → (∃ op max, s.op = .dispatch op max) ∨ ∃ op, s.op = .writing op
  /-- Samples run beside nothing but a report. -/
  samples : s.samples ≠ [] → s.op = .none ∨ ∃ x, s.op = .reporting x
  /-- An interrupt cuts the samples it finds. -/
  uncut : s.canBeInterrupted = true → ∀ x ∈ s.samples, x.ended = false → x.by_ = none →
    x.cut = false ∧ s.interrupt = none ∧ s.op = .none
  landed : s.landed.isSome → s.op = .none ∧ s.samples = []
  calls : s.calls ≠ [] → ∃ op max, s.op = .dispatch op max
  telling : s.telling ≠ [] → ∃ x, s.op = .reporting x
  /-- Only a dropped dispatch still waits to begin. -/
  kept : ∀ p ∈ s.pending, p.dropped = true → isDispatch p.request
  /-- An operation has one last write. -/
  ends : s.thens.countP (·.isEnd) = if ending s.op then 1 else 0
  done : ∀ op r l, .done op r l ∈ s.thens → s.op = .writing op
  reported : ∀ op, .reported op ∈ s.thens → s.op = .reporting op
  /-- A call runs once. -/
  callsDistinct : (s.calls.map (·.id)).Nodup
  /-- The writes of a call are counted. -/
  callWrites : ∀ c ∈ s.calls, c.writes = s.thens.countP (·.isFor c.id)
  writesCalled : ∀ id op, .call id op ∈ s.thens → id ∈ s.calls.map (·.id)
  /-- An ended call waits for its writes. -/
  callEnded : ∀ c ∈ s.calls, c.ended = true → 0 < c.writes
  /-- No call is open while a chain runs. -/
  chain : ∀ op cut, s.op = .context op cut ∨ s.op = .call op cut → s.history.opened = []
  turn : ∀ op cut, s.op = .call op cut → s.history.turns ≠ maxTurns
  /-- Nothing of the work that ended was missed. -/
  rested : s.resting = true → s.served = s.taken
  /-- Nothing runs that the policy waits for, and it was told of no interrupt. -/
  idles : s.resting = true → (s.op.ticket = none ∨ s.dropped = true) ∧ s.samples = [] ∧
    (∀ p ∈ s.pending, p.dropped = true) ∧ s.interrupt = none
  roused : s.roused ≠ [] → s.resting = true
  /-- A record changes nothing. -/
  records : ∀ w ∈ s.queue, w.next.isRecord → ∃ source, w.items = [⟨.record, source⟩]
  recording : ∀ w, s.writing = some w → w.next.isRecord → w.after = s.history

theorem Sound.idle_of {s : State} (k : Sound s) {t : Then} (h : t ∈ s.thens)
    (ht : t.isStart = true ∨ t = .finished) : s.Idle := by
  have hp := k.phase
  cases h1 : s.phase <;> rw [h1] at hp <;> simp only [InPhase] at hp
  case running => have := hp.2 t h; simp_all
  case finishing => have := hp.2.1 t h; simp_all
  all_goals exact hp.1

theorem Sound.idle_writing {s : State} (k : Sound s) (w : Writing) (h : s.writing = some w)
    (hw : w.next.isStart = true ∨ w.next = .finished) : s.op = .none :=
  (k.idle_of (by simp [thens, h]) hw).op

theorem Sound.dispatch_of {s : State} (k : Sound s) {id : Nat} {op : Option Nat}
    (h : .call id op ∈ s.thens) : ∃ op max, s.op = .dispatch op max :=
  k.calls fun hc => by simpa [hc] using k.writesCalled id op h

theorem lessWrite_ids (calls : List Call) (id : Nat) :
    ((lessWrite calls id).map (·.id)).Sublist (calls.map (·.id)) := by
  have : (calls.map fun c => if c.id = id then { c with writes := c.writes - 1 } else c).map
      (·.id) = calls.map (·.id) := by
    rw [List.map_map]
    apply List.map_congr_left
    intro c _
    simp only [Function.comp]
    split <;> rfl
  rw [← this]
  exact List.filter_sublist.map _

end State
end Machine
