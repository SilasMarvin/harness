import Machine.Stops

/-!
# After a stop or a failed write nothing starts
-/

namespace Machine

open History

/-- A chain or a call starts. -/
def Event.isBeginning : Event → Bool
  | .effect (.run _) | .effect (.startCall _ _) => true
  | _ => false

namespace State

variable {i : Input} {n m : Nat} {s s' : State} {h h' : Option Held}

/-- An action starts one thing at a time, and only while nothing stopped the work. -/
theorem _root_.Machine.Act.beginning (a : Act i n m s h s' h') (k : Sound s) :
    ∃ es, s'.log = s.log ++ es ∧ ((∀ e ∈ es, e.isBeginning = false) ∨
      (∃ e, es = [e]) ∧ s.stop = none ∧ s.failed = false ∧ s.phase ≠ .over ∧
        s'.writing = s.writing) := by
  have hp : ∀ op max, s.op = .dispatch op max → s.phase ≠ .over := by
    intro op max ho hp
    have := k.phase
    rw [hp] at this
    simp [this.1.op] at ho
  acts a
  case startOne ho hh _ _ _ =>
    simp only [halted, Bool.or_eq_false_iff, Option.isSome_eq_false_iff,
      Option.isNone_iff_eq_none] at hh
    exact ⟨_, rfl, .inr ⟨⟨_, rfl⟩, hh.1.2, hh.1.1.1, hp _ _ ho, trivial⟩⟩
  case startContext => exact ⟨_, rfl, .inr ⟨⟨_, rfl⟩, by simp [*]⟩⟩
  case startCall => exact ⟨_, rfl, .inr ⟨⟨_, rfl⟩, by simp [*]⟩⟩
  case startSample => exact ⟨_, rfl, .inr ⟨⟨_, rfl⟩, by simp [*]⟩⟩
  all_goals first
    | exact ⟨[], (List.append_nil _).symm, .inl (by simp)⟩
    | (refine ⟨_, by (try simp only [List.append_assoc]); rfl, .inl ?_⟩
       simp [Event.isBeginning]; done)
    | (refine ⟨_, by (try simp only [List.append_assoc]); rfl, .inl ?_⟩
       grind [Event.isBeginning])

/-- Whatever started, no stop was recorded and no write had failed by then. -/
structure Begins (s : State) : Prop where
  stop : s.stop = recorded s.log
  begins : ∀ past e rest, s.log = past ++ e :: rest → e.isBeginning = true →
    recorded past = none ∧ ¬ Failed past

theorem Begins.new (keepParked : Bool) : Begins (.new keepParked) := by
  constructor <;> simp [State.new, recorded]

theorem begins_append {log es : List Event} (he : ∀ e ∈ es, e.isBeginning = false)
    (k : ∀ past e rest, log = past ++ e :: rest → e.isBeginning = true →
      recorded past = none ∧ ¬ Failed past) :
    ∀ past e rest, log ++ es = past ++ e :: rest → e.isBeginning = true →
      recorded past = none ∧ ¬ Failed past := by
  intro past e rest h hb
  rcases split_append h with ⟨more, h1, -⟩ | ⟨mid, -, h2⟩
  · exact k past e more h1 hb
  · simp [he e (by simp [h2])] at hb

theorem Begins.step (k : Begins s) (o : Ordered s) (g : Good s) (c : i.Counted) :
    Begins (s.step i) := by
  have input : ∀ (i : Input) ticket,
      Begins { s with log := s.log ++ [.input i], ticket := ticket } := fun i _ =>
    ⟨by rw [recorded_append, ← k.stop]; simp [recorded],
      begins_append (by simp [Event.isBeginning]) k.begins⟩
  have stop : ∀ {j : Input} {n m : Nat} {t t' : State} {h h' : Option Held},
      t.stop = recorded t.log →
      Act j n m t h t' h' → t'.stop = recorded t'.log := by
    intro j n m t t' h h' ht a
    rcases a.stopping with ⟨h1, es, h2, h3⟩ | ⟨c, -, -, h1, -, h2, h3⟩
    · rw [h1, h2, recorded_append, recorded_none fun e he => (h3 e he).2, Option.or_none]
      exact ht
    · rw [h2, h3, recorded_append, ← ht, h1]; rfl
  refine (o.step_ind g c (fun ticket _ => input i ticket) ?_ ?_).2
  · intro d w n m t h hi hw a ht
    subst hi
    have ka : Begins (s.arrive (.written d)) := input _ _
    refine ⟨stop ka.stop a, ?_⟩
    obtain ⟨es, hl, he | ⟨-, -, -, -, h1⟩⟩ :=
      a.beginning (g.sound.arrive _ _ : Sound (s.arrive (.written d)))
    · exact hl ▸ begins_append he ka.begins
    · exact absurd (h1.symm.trans ht) (by simp [State.arrive, hw])
  · intro j n m t t' h h' g d _ p a
    refine ⟨stop p.stop a, ?_⟩
    obtain ⟨es, hl, he | ⟨⟨e, rfl⟩, h1, h2, h3, -⟩⟩ := a.beginning g.sound
    · exact hl ▸ begins_append he p.begins
    · intro past e' rest h hb
      rw [hl] at h
      rcases split_append h with ⟨more, h4, -⟩ | ⟨mid, h4, h5⟩
      · exact p.begins past e' more h4 hb
      · cases mid with
        | nil =>
          rw [h4, List.append_nil, ← p.stop]
          exact ⟨h1, fun hf => (d.failed hf).elim (by simp [h2]) h3⟩
        | cons x mid => simp at h5

end State
end Machine
