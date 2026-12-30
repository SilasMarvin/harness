import Machine.Concluding

/-!
# Where an operation is whose turn came
-/

namespace Machine

open History

namespace State

variable {i : Input} {n m : Nat} {s s' u : State} {h h' : Option Held}

/-- The turn of `t` came and it is still to be answered. If it is the ticket in hand, `r` holds. -/
def Passed (r : Prop) (s : State) (h : Option Held) (t : Nat) : Prop :=
  s.op.ticket = some t ∧ s.dropped = false ∨ t ∈ s.telling ∨
    r ∧ ∃ x, h = some x ∧ x.op = t ∧ x.request = none

theorem _root_.Machine.Act.passes (a : Act i n m s h s' h') {t : Nat}
    (hq : ∀ x q, h = some x → x.request = some q → i.reports = true → s.op = .none)
    (he : ∀ x, h = some x → i.ends x.op → x.request = none)
    (hp : s'.Passed (i.reports = true) h' t) :
    s.Passed (i.reports = true) h t ∨ (∃ w ∈ s.waits, w.op = t) ∨ i.ends t ∧ s.Chains t ∨
      ∃ x q, h = some x ∧ x.op = t ∧ x.request = some q ∧ i.reports = true ∧
        (q.isAside = false ∨ q.isWrite = true ∨
          s'.log = s.log ∧ s.phase = .running ∧ s'.history = s.history ∧
            s.history.opened ≠ []) := by
  have h1 := @Input.goesOn_reports i
  have h2 : ∀ op, i.ends op → i.reports = true := fun op h => by
    cases i <;> first | rfl | exact h.elim
  have h3 : i.drops = true → i.reports = false := fun h => by
    cases i <;> simp [Input.drops] at h <;> rfl
  unfold Passed at *
  acts a
  case writeLast x _ _ hi _ hs _ _ ho _ _ c =>
    have hr : i.reports = true := hi.elim (fun h => h1 h.2) (h2 _)
    rcases hp with ⟨hp, hd⟩ | hp | ⟨-, _, hp, -⟩
    · cases hp
      cases hx : x.request with
      | none => exact .inl (.inr (.inr ⟨hr, x, rfl, rfl, hx⟩))
      | some q =>
        refine .inr (.inr (.inr ⟨x, q, rfl, rfl, hx, hr, .inr (.inl ?_)⟩))
        have hg : i.goesOn = true := hi.elim (·.2) fun h => by simp [he x rfl h] at hx
        cases c with
        | push h4 => cases hx.symm.trans h4; rfl
        | checkpoint h4 =>
          rcases h4 with h4 | rfl
          · cases hx.symm.trans h4; rfl
          · cases hg
        | reply h4 => subst h4; cases hg
    · exact .inl (.inr (.inl hp))
    · cases hp
  case report x _ _ hr hb _ _ _ _ _ _ _ =>
    rcases hp with ⟨hp, -⟩ | hp | ⟨-, _, hp, -⟩
    · cases hp
    · rcases List.mem_append.mp hp with hp | hp
      · exact .inl (.inr (.inl hp))
      · cases List.mem_singleton.mp hp
        cases hx : x.request with
        | none => exact .inl (.inr (.inr ⟨hr, x, rfl, rfl, hx⟩))
        | some q =>
          exact .inr (.inr (.inr ⟨x, q, rfl, rfl, hx, hr, .inl (by simpa [hx] using hb.2)⟩))
    · cases hp
  case tellAlso x _ hr _ _ _ ho _ =>
    rcases hp with hp | hp | ⟨-, _, hp, -⟩
    · exact .inl (.inl hp)
    · rcases List.mem_append.mp hp with hp | hp
      · exact .inl (.inr (.inl hp))
      · cases List.mem_singleton.mp hp
        cases hx : x.request with
        | none => exact .inl (.inr (.inr ⟨hr, x, rfl, rfl, hx⟩))
        | some q => cases ho.symm.trans (hq x q rfl hx hr)
    · cases hp
  case startContext x _ _ _ _ _ _ _ _ _ _ =>
    have hg := ‹i.goesOn = true›
    have hr := ‹x.request = some .context›
    rcases hp with ⟨hp, -⟩ | hp | ⟨-, _, hp, -⟩
    · cases hp
      exact .inr (.inr (.inr ⟨x, _, rfl, rfl, hr, h1 hg, .inl rfl⟩))
    · exact .inl (.inr (.inl hp))
    · cases hp
  case startCall x _ _ _ _ _ _ _ _ _ _ _ =>
    have hg := ‹i.goesOn = true›
    have hr := ‹x.request = some .call ∨ _›
    rcases hp with ⟨hp, -⟩ | hp | ⟨-, _, hp, -⟩
    · cases hp
      exact .inr (.inr (.inr (hr.elim (fun hr => ⟨x, _, rfl, rfl, hr, h1 hg, .inl rfl⟩)
        fun hr => ⟨x, _, rfl, rfl, hr, h1 hg, .inl rfl⟩)))
    · exact .inl (.inr (.inl hp))
    · cases hp
  case started hi _ _ _ =>
    rcases hp with hp | hp | ⟨hr, -⟩
    · exact .inl (.inl hp)
    · exact .inl (.inr (.inl hp))
    · rw [hi] at hr; cases hr
  case takeSample x _ hi hn hm hx =>
    rcases hp with hp | hp | ⟨hr, _, hp, rfl, -⟩
    · exact .inl (.inl hp)
    · exact .inl (.inr (.inl hp))
    · cases hp
      obtain ⟨_, _, rfl⟩ := hi
      exact .inr (.inr (.inl ⟨rfl, .inr (.inr ⟨x, hx, rfl, hn⟩)⟩))
  case returned =>
    rcases hp with ⟨hp, hd⟩ | hp | ⟨-, _, hp, -⟩
    · cases h4 : s.op <;> simp [h4, Op.ticket] at hp hd
    · cases hp
    · cases hp
  all_goals first
    | exact .inl hp
    | grind [Op.ticket, Input.drops, Pending.held, St.without]

/-- The operation in progress is over once its last write is, and so is a report. -/
theorem Sound.over_with (g : Sound s) : ∀ u ∈ s.thens,
    (∀ t r l, u = .done t r l → s.op = .writing t) ∧ ∀ x, u = .reported x → s.op = .reporting x :=
  fun _ hu => ⟨fun t r l h => g.done t r l (h ▸ hu), fun x h => g.reported x (h ▸ hu)⟩

theorem _root_.Machine.Act.stays_op (a : Act i n m s h s' h') (g : Sound s) {t : Nat}
    (ho : s.op.ticket = some t) (hd : s.dropped = false) :
    (∃ r, .effect (.reply t r) ∈ s'.log) ∨ s'.Passed True h' t := by
  have g1 := g.over_with
  unfold Passed at *
  clear g
  acts a
  case lost.journal next _ _ _ _ _ hw =>
    have g1 := g1 next (by simp [hw])
    clear hw
    cases next <;> grind [Op.ticket]
  case lost.illegal next _ _ _ _ _ _ _ hq _ =>
    have g1 := g1 next (by simp [hq])
    clear hq
    cases next <;> grind [Op.ticket]
  case lostQueued w _ _ _ _ hq =>
    have g1 := g1 w.next (by simp [hq])
    clear hq
    cases hn : w.next <;> grind [Op.ticket]
  all_goals first
    | exact .inr (.inl ⟨ho, hd⟩)
    | grind [Op.ticket]

theorem _root_.Machine.Act.stays_telling (a : Act i n m s h s' h') {t : Nat}
    (ht : t ∈ s.telling) : (∃ r, .effect (.reply t r) ∈ s'.log) ∨ s'.Passed True h' t := by
  unfold Passed at *
  acts a
  case reported => exact .inl ⟨_, List.mem_append_right _
    (List.mem_map_of_mem (List.mem_map.mpr ⟨t, ht, rfl⟩))⟩
  case returned => exact .inl ⟨_, List.mem_append_right _ (List.mem_append_left _
    (List.mem_append_right _ (List.mem_map.mpr ⟨t, ht, rfl⟩)))⟩
  case lost.journal next _ _ _ _ _ _ =>
    cases next <;> first
      | exact .inr (.inr (.inl ht))
      | exact .inl ⟨_, List.mem_append_right _ (List.mem_cons_of_mem _
          (List.mem_map.mpr ⟨t, ht, rfl⟩))⟩
  case lost.illegal next _ _ _ _ _ _ _ _ _ =>
    cases next <;> first
      | exact .inr (.inr (.inl ht))
      | exact .inl ⟨_, List.mem_append_right _ (List.mem_cons_of_mem _
          (List.mem_map.mpr ⟨t, ht, rfl⟩))⟩
  case lostQueued w _ _ _ _ _ =>
    cases w.next <;> first
      | exact .inr (.inr (.inl ht))
      | exact .inl ⟨_, List.mem_append_right _ (List.mem_cons_of_mem _
          (List.mem_map.mpr ⟨t, ht, rfl⟩))⟩
  all_goals first
    | exact .inr (.inr (.inl ht))
    | grind [St.without]

theorem _root_.Machine.Act.stays_held {x : Held} (a : Act i n m s (some x) s' h')
    (hx : x.request = none) (ht : i.ticket = some x.op → ∃ q, i = .begin x.op q)
    (he : ¬ i.ends x.op) :
    (∃ r, .effect (.reply x.op r) ∈ s'.log) ∨ s'.Passed True h' x.op := by
  unfold Passed at *
  generalize hh : some x = h at a
  acts a
  case interrupt =>
    cases hh
    rcases ‹_ ∧ s.untold = [] ∨ _› with ⟨rfl, -⟩ | ⟨_, rfl, -⟩ <;> simp [Input.ticket] at ht
  all_goals first
    | (cases hh; done)
    | (cases hh; exact .inl ⟨_, List.mem_append_right _ (List.mem_singleton.mpr rfl)⟩)
    | (cases hh; first
        | grind [Op.ticket, Pending.held]
        | (exfalso; simp_all [Input.ticket]; done))

theorem _root_.Machine.Act.stays (a : Act i n m s h s' h') (g : Sound s) {t : Nat}
    (ht : i.ticket = some t → ∃ q, i = .begin t q)
    (he : ∀ x, h = some x → x.op = t → ¬ i.ends t) (hs : s.Passed True h t) :
    t ∈ replies s'.log ∨ s'.Passed True h' t := by
  suffices (∃ r, .effect (.reply t r) ∈ s'.log) ∨ s'.Passed True h' t from
    this.imp (fun ⟨r, h⟩ => List.mem_filterMap.mpr ⟨_, h, rfl⟩) id
  rcases hs with ⟨h1, h2⟩ | h1 | ⟨-, x, rfl, rfl, h2⟩
  · exact a.stays_op g h1 h2
  · exact a.stays_telling h1
  · exact a.stays_held h2 ht (he x rfl rfl)

/-- A chain that starts is of an operation that has one. -/
theorem _root_.Machine.Act.chained (a : Act i n m s h s' h') {t : Nat}
    (ht : .effect (.run t) ∈ s'.log) : .effect (.run t) ∈ s.log ∨
      ∃ x q, h = some x ∧ x.op = t ∧ x.request = some q ∧ q.isAside = false := by
  acts a
  all_goals first
    | exact .inl ht
    | grind [Request.isAside]

end State
end Machine
