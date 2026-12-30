import Machine.Sound

/-!
# Every action keeps what `Sound` says about the calls
-/

namespace Machine.State

open History

variable {i : Input} {n m : Nat} {s s' : State} {h h' : Option Held}

theorem call_counted {ts : List Then} {id : Nat} {op : Option Nat} (h : .call id op ∈ ts) :
    0 < ts.countP (·.isFor id) := List.countP_pos_iff.mpr ⟨_, h, by simp [Then.isFor]⟩

theorem not_counted {ts : List Then} {id : Nat} (h : ∀ op, .call id op ∉ ts) :
    ts.countP (·.isFor id) = 0 := List.countP_eq_zero.mpr fun t ht => by
  cases t <;> simp [Then.isFor]
  rintro rfl
  exact h _ ht

theorem callsDistinct_act (a : Act i n m s h s' h') (k : Sound s) :
    (s'.calls.map (·.id)).Nodup := by
  have k1 := k.callsDistinct
  have k2 := fun id => (lessWrite_ids s.calls id).nodup k1
  acts a <;> grind

theorem callEnded_act (a : Act i n m s h s' h') (k : Sound s) :
    ∀ c ∈ s'.calls, c.ended = true → 0 < c.writes := by
  have k1 := k.callEnded
  acts a <;> grind [Then.isFor, mem_lessWrite]

theorem callWrites_act (a : Act i n m s h s' h') (k : Sound s) :
    ∀ c ∈ s'.calls, c.writes = s'.thens.countP (·.isFor c.id) := by
  have k1 := k.callWrites
  have k2 := k.callsDistinct
  have k3 : ∀ id, id ∉ s.calls.map (·.id) → s.thens.countP (·.isFor id) = 0 := fun id h =>
    not_counted fun op ho => h (k.writesCalled id op ho)
  acts a
  case startOne =>
    simp only [List.forall_mem_append, List.forall_mem_cons]
    grind
  case callEnded =>
    simp only [‹s.calls = _ ++ _ :: _›] at k1 k2
    simp only [List.mem_filter, and_imp, List.forall_mem_append, List.forall_mem_cons] at k1 ⊢
    grind
  case callReturned =>
    simp only [‹s.calls = _ ++ _ :: _›] at k1 k2
    simp only [List.mem_filter, and_imp, List.forall_mem_append, List.forall_mem_cons] at k1 ⊢
    grind [Then.isFor]
  all_goals grind [Then.isFor, mem_lessWrite]

theorem lessWrite_has {calls : List Call} {id x : Nat} : (∃ c ∈ lessWrite calls id, c.id = x) ↔
    ∃ c ∈ calls, c.id = x ∧ (c.ended = false ∨ (if x = id then 1 else 0) < c.writes) := by
  constructor
  · rintro ⟨c, hc, rfl⟩
    obtain ⟨d, hd, rfl, h⟩ := mem_lessWrite.mp hc
    exact ⟨d, hd, by grind⟩
  · rintro ⟨d, hd, rfl, h⟩
    exact ⟨_, mem_lessWrite.mpr ⟨d, hd, rfl, by grind⟩, by grind⟩

theorem writesCalled_act (a : Act i n m s h s' h') (k : Sound s) :
    ∀ id op, .call id op ∈ s'.thens → id ∈ s'.calls.map (·.id) := by
  have k1 := k.callWrites
  have k3 : ∀ id op, .call id op ∈ s.thens → ∃ c ∈ s.calls, c.id = id ∧ 0 < c.writes := by
    intro id op h
    obtain ⟨c, hc, rfl⟩ := List.mem_map.mp (k.writesCalled id op h)
    exact ⟨c, hc, rfl, k1 c hc ▸ call_counted h⟩
  have k4 : ∀ id op, .call id op ∈ s.thens → ∃ c ∈ s.calls, c.id = id ∧
      c.writes = s.thens.countP (·.isFor id) := by
    intro id op h
    obtain ⟨c, hc, rfl⟩ := List.mem_map.mp (k.writesCalled id op h)
    exact ⟨c, hc, rfl, k1 c hc⟩
  have k5 := @call_counted
  simp only [List.mem_map]
  acts a
  case callEnded =>
    simp only [‹s.calls = _ ++ _ :: _›] at k3
    simp only [List.mem_filter, List.mem_append, List.mem_cons, or_and_right, exists_or,
        exists_eq_left] at k3 ⊢
    grind
  case callReturned =>
    simp only [‹s.calls = _ ++ _ :: _›] at k3
    simp only [List.mem_filter, List.mem_append, List.mem_cons, or_and_right, exists_or,
        exists_eq_left] at k3 ⊢
    grind
  case park =>
    simp only [‹s.calls = _ ++ _ :: _›] at k3
    simp only [List.mem_append, List.mem_cons, or_and_right, exists_or, exists_eq_left] at k3 ⊢
    grind
  case unpark =>
    simp only [‹s.calls = _ ++ _ :: _›] at k3
    simp only [List.mem_append, List.mem_cons, or_and_right, exists_or, exists_eq_left] at k3 ⊢
    grind
  case parkAgain =>
    simp only [‹s.calls = _ ++ _ :: _›] at k3
    simp only [List.mem_append, List.mem_cons, or_and_right, exists_or, exists_eq_left] at k3 ⊢
    grind
  case abortCalls => cases s.op <;> simp <;> grind
  case called =>
    simp only [lessWrite_has]
    intro id op h
    have := k4 id op (by grind)
    grind [Then.isFor]
  case lost.journal next _ _ _ _ _ _ =>
    intro id op h
    have := k4 id op (by grind)
    cases next <;> simp only [lessWrite_has] <;> grind [Then.isFor]
  case lost.illegal next _ _ _ _ _ _ _ _ _ =>
    intro id op h
    have := k4 id op (by grind)
    cases next <;> simp only [lessWrite_has] <;> grind [Then.isFor]
  case lostQueued w _ _ _ _ _ =>
    obtain ⟨items, next⟩ := w
    intro id op h
    have := k4 id op (by grind)
    cases next <;> simp only [lessWrite_has] <;> grind [Then.isFor]
  all_goals grind [Then.isFor, mem_lessWrite]

end Machine.State
