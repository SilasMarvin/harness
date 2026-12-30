import History.Exact
import Machine.Sound

/-!
# What each write holds, and what it does to the calls
-/

namespace Machine

open History

/-- An entry of a write that neither starts nor finishes the agent. -/
def Plain (e : Entry) : Prop := (∀ b, e ≠ .spawned b) ∧ ∀ c, e ≠ .finished c

/-- The entries of a write that is for `next`. -/
def Shape (next : Then) (es : List Entry) : Prop :=
  match next with
  | .spawned _ => ∃ rest, es = .spawned false :: rest ∧ ∀ e ∈ rest, Plain e
  | .resumed _ => ∃ rest, es = .spawned true :: rest ∧ ∀ e ∈ rest, Plain e
  | .finished => ∃ before cause, es = before ++ [.finished cause] ∧ ∀ e ∈ before, Plain e
  | .sampled _ | .recorded _ => es = [.record]
  | .call id _ => es = [.parked id] ∨ es = [.unparked id] ∨ es = [results [id]]
  | .done _ _ _ | .reported _ => es ≠ [] ∧ ∀ e ∈ es, Plain e

def Write.entries (w : Write) : List Entry := w.items.map (·.entry)

/-- The history after all of `ws`, if each may follow those before it. -/
def Chain (h : St) : List Write → St → Prop
  | [], last => last = h
  | w :: ws, last => ∃ next, St.all w.entries h = .ok next ∧ Chain next ws last

theorem all_append {a b : List Entry} {h : St} :
    St.all (a ++ b) h = match St.all a h with
      | .ok t => St.all b t
      | .error r => .error r := by
  induction a generalizing h with
  | nil => rfl
  | cons e a ih => simp only [List.cons_append, St.all]; split <;> simp_all

theorem chain_snoc {ws : List Write} {w : Write} {h last next : St} (c : Chain h ws last)
    (hw : St.all w.entries last = .ok next) : Chain h (ws ++ [w]) next := by
  induction ws generalizing h with
  | nil => cases c; exact ⟨next, hw, rfl⟩
  | cons v ws ih => obtain ⟨t, h1, h2⟩ := c; exact ⟨t, h1, ih h2⟩

/-- `x` is open, and parked, in `t` just as in `h`. -/
def SameCall (x : Nat) (h t : St) : Prop :=
  (x ∈ t.opened ↔ x ∈ h.opened) ∧ (x ∈ t.parked ↔ x ∈ h.parked)

theorem SameCall.same {x : Nat} {h : St} : SameCall x h h := ⟨Iff.rfl, Iff.rfl⟩

theorem SameCall.trans {x : Nat} {a b c : St} (h : SameCall x a b) (k : SameCall x b c) :
    SameCall x a c := ⟨k.1.trans h.1, k.2.trans h.2⟩

theorem all_one {e : Entry} {h t : St} (k : St.all [e] h = .ok t) : h.next e = .ok t := by
  simp only [St.all] at k
  split at k <;> simp_all

theorem result_next {id : Nat} {h t : St} : h.next (results [id]) = .ok t ↔
    id ∈ h.opened ∧
      t = ⟨St.without h.opened id, St.without h.parked id, h.turns, false, false, false⟩ := by
  by_cases hi : id ∈ h.opened <;>
    simp [results, St.next, St.append, St.answer, St.close, hi, eq_comm]

/-- A record leaves the history as it is. -/
theorem Shape.record {next : Then} {es : List Entry} {h t : St} (k : Shape next es)
    (hr : next.isRecord = true) (ha : St.all es h = .ok t) : t = h := by
  cases next <;> simp only [Then.isRecord, Bool.false_eq_true] at hr <;>
    (cases k; simpa [St.all, St.next, eq_comm] using ha)

/-- A write for a call changes nothing about the others. -/
theorem Shape.call {id x : Nat} {op : Option Nat} {es : List Entry} {h t : St}
    (k : Shape (.call id op) es) (hx : x ≠ id) (ha : St.all es h = .ok t) : SameCall x h t := by
  rcases k with rfl | rfl | rfl <;> have ha := all_one ha
  · simp only [St.next] at ha
    split at ha <;> simp only [Except.ok.injEq, reduceCtorEq] at ha
    subst ha
    simp [SameCall, hx]
  · simp only [St.next] at ha
    split at ha <;> simp only [Except.ok.injEq, reduceCtorEq] at ha
    subst ha
    simp [SameCall, mem_without, hx]
  · obtain ⟨-, rfl⟩ := result_next.mp ha
    simp [SameCall, mem_without, hx]

/-- The write is a record, or about a call. -/
def Then.inDispatch : Then → Bool
  | .call _ _ | .sampled _ | .recorded _ => true
  | _ => false

theorem Shape.same {next : Then} {es : List Entry} {h t : St} {x : Nat} (k : Shape next es)
    (hd : next.inDispatch = true) (hx : next.isFor x = false) (ha : St.all es h = .ok t) :
    SameCall x h t := by
  cases next <;> simp only [Then.inDispatch, Bool.false_eq_true] at hd
  case call id op => exact k.call (by simpa [Then.isFor, eq_comm] using hx) ha
  all_goals exact k.record rfl ha ▸ .same

theorem Chain.same {ws : List Write} {h t : St} {x : Nat} (c : Chain h ws t)
    (hs : ∀ w ∈ ws, Shape w.next w.entries) (hd : ∀ w ∈ ws, w.next.inDispatch = true)
    (hx : ∀ w ∈ ws, w.next.isFor x = false) : SameCall x h t := by
  induction ws generalizing h with
  | nil => cases c; exact .same
  | cons w ws ih =>
    simp only [List.forall_mem_cons] at hs hd hx
    obtain ⟨m, h1, h2⟩ := c
    exact (hs.1.same hd.1 hx.1 h1).trans (ih h2 hs.2 hd.2 hx.2)

theorem Chain.records {ws : List Write} {h t : St} (c : Chain h ws t)
    (hs : ∀ w ∈ ws, Shape w.next w.entries) (hr : ∀ w ∈ ws, w.next.isRecord = true) : t = h := by
  induction ws generalizing h with
  | nil => exact c
  | cons w ws ih =>
    simp only [List.forall_mem_cons] at hs hr
    obtain ⟨m, h1, h2⟩ := c
    rw [ih h2 hs.2 hr.2, hs.1.record hr.1 h1]

namespace State

/-- The history once the write in flight is durable. -/
def now (s : State) : St := (s.writing.map (·.after)).getD s.history

end State
end Machine
