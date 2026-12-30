import Machine.Stops

/-!
# Deliveries are numbered, and taken in order
-/

namespace Machine

open History

/-- The events that say something of a delivery say the right thing after `past`. -/
def Event.Delivers (past : List Event) : Event → Prop
  | .effect (.queued n) => n = queued past + 1
  | .effect (.reply _ (.ok (.took n))) => n = taken past + 1 ∧ n ≤ queued past
  | .effect (.reply _ (.ok .ready)) => taken past < queued past
  | _ => True

theorem queued_append (a b : List Event) : queued (a ++ b) = queued a + queued b := by
  simp [queued]

theorem taken_append (a b : List Event) : taken (a ++ b) = taken a + taken b := by simp [taken]

/-- Whatever `log` says of deliveries is right. -/
def Delivered (log : List Event) : Prop :=
  ∀ past e rest, log = past ++ e :: rest → e.Delivers past

theorem Delivered.snoc {log : List Event} {e : Event} (k : Delivered log) (h : e.Delivers log) :
    Delivered (log ++ [e]) := by
  intro past x rest hl
  rcases State.split_append hl with ⟨more, h1, -⟩ | ⟨mid, h1, h2⟩
  · exact k past x more h1
  · cases mid with
    | nil => cases h2; rw [h1, List.append_nil]; exact h
    | cons y mid => simp at h2

/-- An event that says nothing of deliveries. -/
def Event.silent : Event → Bool
  | .effect (.queued _) | .effect (.reply _ (.ok (.took _))) | .effect (.reply _ (.ok .ready)) =>
    false
  | _ => true

theorem Delivered.silent {log es : List Event} (k : Delivered log) (h : ∀ e ∈ es, e.silent) :
    Delivered (log ++ es) ∧ queued (log ++ es) = queued log ∧ taken (log ++ es) = taken log := by
  induction es generalizing log with
  | nil => simp [k]
  | cons e es ih =>
    have he := h e (by simp)
    have h1 : e.Delivers log ∧ queued [e] = 0 ∧ taken [e] = 0 := by
      unfold Event.silent at he
      split at he
      · simp at he
      · simp at he
      · simp at he
      rename_i h1 h2 h3
      refine ⟨?_, ?_, ?_⟩
      · unfold Event.Delivers
        split
        · exact absurd rfl (h1 _)
        · exact absurd rfl (h2 _ _)
        · exact absurd rfl (h3 _)
        · trivial
      · rw [queued, List.countP_singleton]
        split
        · split at * <;> simp_all
        · rfl
      · rw [taken, List.countP_singleton]
        split
        · split at * <;> simp_all
        · rfl
    obtain ⟨h2, h3, h4⟩ := ih (k.snoc h1.1) fun x hx => h x (by simp [hx])
    rw [List.append_cons]
    refine ⟨h2, ?_, ?_⟩
    · rw [h3, queued_append, h1.2.1]; rfl
    · rw [h4, taken_append, h1.2.2]; rfl

/-- Several are told of one delivery that is there to take. -/
theorem Delivered.ready {log : List Event} (k : Delivered log) (h : taken log < queued log)
    (ops : List Nat) :
    Delivered (log ++ ops.map fun op => .effect (.reply op (.ok .ready))) ∧
      queued (log ++ ops.map fun op => .effect (.reply op (.ok .ready))) = queued log ∧
      taken (log ++ ops.map fun op => .effect (.reply op (.ok .ready))) = taken log := by
  induction ops generalizing log with
  | nil => simp [k]
  | cons op ops ih =>
    have h1 : queued (log ++ [.effect (.reply op (.ok .ready))]) = queued log := by
      simp [queued]
    have h2 : taken (log ++ [.effect (.reply op (.ok .ready))]) = taken log := by simp [taken]
    obtain ⟨h3, h4, h5⟩ := ih (k.snoc (e := .effect (.reply op (.ok .ready))) h)
      (by rw [h1, h2]; exact h)
    rw [List.map_cons, List.append_cons]
    exact ⟨h3, h4.trans h1, h5.trans h2⟩

theorem plain_silent {op : Nat} {r : Reply} (h : r.plain = true) :
    (Event.effect (.reply op r)).silent = true := by
  unfold Event.silent
  split
  · simp at *
  · rename_i he; cases he; simp [Reply.plain] at h
  · rename_i he; cases he; simp [Reply.plain] at h
  · rfl

namespace State

variable {i : Input} {n m : Nat} {s s' : State} {h h' : Option Held}

/-- The numbers in the state are those of the log. -/
structure Numbered (s : State) : Prop where
  queued : s.queued = Machine.queued s.log
  taken : s.taken = Machine.taken s.log
  behind : s.taken ≤ s.queued
  delivered : Delivered s.log
  /-- A write that ends an operation answers it with nothing of a delivery. -/
  due : ∀ op r l, .done op r l ∈ s.thens → r.plain = true

theorem Numbered.new (keepParked : Bool) : Numbered (.new keepParked) := by
  constructor <;> simp [State.new, Machine.queued, Machine.taken, Delivered, thens]

theorem Numbered.silent (k : Numbered s) {es : List Event} (hl : s'.log = s.log ++ es)
    (hq : s'.queued = s.queued) (ht : s'.taken = s.taken) (he : ∀ e ∈ es, e.silent)
    (hd : ∀ op r l, .done op r l ∈ s'.thens → r.plain = true) : Numbered s' := by
  obtain ⟨h1, h2, h3⟩ := k.delivered.silent he
  exact ⟨by rw [hq, hl, h2]; exact k.queued, by rw [ht, hl, h3]; exact k.taken,
    by rw [hq, ht]; exact k.behind, hl ▸ h1, hd⟩

theorem due_act (k : ∀ op r l, .done op r l ∈ s.thens → r.plain = true)
    (a : Act i n m s h s' h') : ∀ op r l, .done op r l ∈ s'.thens → r.plain = true := by
  acts a <;> grind [Reply.plain]

theorem Numbered.act (k : Numbered s) (a : Act i n m s h s' h') : Numbered s' := by
  have d := k.due
  have d' := due_act d a
  acts a
  case deliver =>
    have h1 : Machine.queued (s.log ++ [.effect (.queued (s.queued + 1))]) = s.queued + 1 := by
      rw [k.queued]; simp [Machine.queued]
    have h2 : Machine.taken (s.log ++ [.effect (.queued (s.queued + 1))]) = s.taken := by
      rw [k.taken]; simp [Machine.taken]
    have h3 : Delivered (s.log ++ [.effect (.queued (s.queued + 1))]) :=
      k.delivered.snoc (by simp only [Event.Delivers]; rw [← k.queued])
    have hb := k.behind
    obtain ⟨h4, h5, h6⟩ := h3.ready (by rw [h1, h2]; omega) (s.waits.map (·.op))
    simp only [List.map_map, Function.comp_def] at h4 h5 h6
    refine ⟨?_, ?_, Nat.le_succ_of_le hb, ?_, d'⟩ <;> dsimp only <;> rw [List.append_cons]
    · rw [h5, h1]
    · rw [h6, h2]
    · exact h4
  case ready =>
    have h1 : s.taken < s.queued := ‹_›
    obtain ⟨h4, h5, h6⟩ := k.delivered.ready (by rw [← k.queued, ← k.taken]; exact h1) [_]
    exact ⟨k.queued.trans h5.symm, k.taken.trans h6.symm, k.behind, h4, d'⟩
  case takeDelivery =>
    have h1 : s.taken < s.queued := ‹_›
    refine ⟨?_, ?_, h1, k.delivered.snoc ?_, d'⟩
    · rw [queued_append, ← k.queued]; simp [Machine.queued]
    · rw [taken_append, ← k.taken]; simp [Machine.taken]
    · simp only [Event.Delivers]
      rw [← k.queued, ← k.taken]
      exact ⟨rfl, h1⟩
  case tell hr _ =>
    exact k.silent (es := [_]) rfl rfl rfl (by simp [plain_silent hr]) d'
  case done hw =>
    have hr := plain_silent (op := ‹Nat›)
      (d _ _ _ (by simp only [thens, hw]; simp; exact .inl ⟨rfl, rfl, rfl⟩))
    refine k.silent rfl rfl rfl ?_ d'
    by_cases hd : s.dropped = true <;> simp [hd, hr]
  case landed hw _ =>
    have hr := plain_silent (op := ‹Nat›)
      (d _ _ _ (by simp only [thens, hw]; simp; exact .inl ⟨rfl, rfl, rfl⟩))
    refine k.silent rfl rfl rfl ?_ d'
    by_cases hd : s.dropped = true <;> simp [hd, hr]
  all_goals first
    | exact k
    | exact k.silent (es := []) (List.append_nil _).symm rfl rfl (by simp) d'
    | (refine k.silent (by (try simp only [List.append_assoc]); rfl) rfl rfl ?_ d'
       simp [Event.silent]; done)
    | (refine k.silent (by (try simp only [List.append_assoc]); rfl) rfl rfl ?_ d'
       grind [Event.silent, Reply.plain])

theorem Numbered.step (k : Numbered s) (g : Good s) (c : i.Counted) : Numbered (s.step i) := by
  have input : ∀ (i : Input) ticket,
      Numbered { s with log := s.log ++ [.input i], ticket := ticket } := fun i _ =>
    k.silent rfl rfl rfl (by simp [Event.silent]) k.due
  refine g.step_ind c (fun ticket _ => input i ticket) ?_ fun _ _ p a => p.act a
  intro d w n m t h hi _ a _
  subst hi
  exact Numbered.act (s := s.arrive (.written d)) (input _ _) a

end State
end Machine
