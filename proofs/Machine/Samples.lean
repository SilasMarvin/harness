import Machine.Cleared
import Machine.Turns

/-!
# A sample was asked for as one, and ran
-/

namespace Machine

open History

namespace State

variable {i : Input} {n m op : Nat} {s s' t u : State} {h h' : Option Held}

/-- The ticket was brought for a sample, whose chain was started. -/
def IsSample (log : List Event) (t : Nat) : Prop :=
  brought log t = some (.begin t .sample) ∧ .effect (.run t) ∈ log

/-- So was that of each sample there is. -/
def SamplesRan (s : State) : Prop := ∀ x ∈ s.samples, IsSample s.log x.op

theorem IsSample.append {log : List Event} {t : Nat} (k : IsSample log t) (es : List Event) :
    IsSample (log ++ es) t :=
  ⟨by rw [brought_append, k.1]; rfl, List.mem_append_left _ k.2⟩

theorem SamplesRan.act (k : SamplesRan s) (p : Placed (brought s.log) i s h)
    (e : ∀ op, i.ends op → IsSample s.log op) (a : Act i n m s h s' h') : SamplesRan s' := by
  obtain ⟨es, hl, -⟩ := a.returns
  have up : ∀ {t}, IsSample s.log t → IsSample s'.log t := fun h => hl ▸ h.append es
  have h1 : ∀ x ∈ s.samples, IsSample s'.log x.op := fun x hx => up (k x hx)
  have h2 : ∀ op, i.ends op → IsSample s'.log op := fun op h => up (e op h)
  have h3 : ∀ x, h = some x → x.request = some .sample →
      brought s'.log x.op = some (.begin x.op .sample) := fun x hx hr => by
    rw [hl, brought_append, (p.asked x hx _ hr).1]; rfl
  clear up hl k e p
  unfold SamplesRan
  acts a
  case startSample x _ hr _ _ _ _ _ _ _ _ =>
    intro y hy
    rcases List.mem_append.mp hy with hy | hy
    · exact h1 y hy
    · cases List.mem_singleton.mp hy
      exact ⟨h3 x rfl hr, by simp⟩
  all_goals generalize IsSample _ = O at *
  all_goals first | exact h1 | try grind

/-- The end of a chain that is no sample's leaves the samples. -/
theorem SamplesRan.unended (k : SamplesRan s) (hi : i.ends op) (ho : ¬ IsSample s.log op) :
    (s.take i).samples = s.samples := by
  have h1 : ∀ x ∈ s.samples, x.op ≠ op := fun x hx h => ho (h ▸ k x hx)
  have h4 : s.isSampling op = false := by
    have : s.samples.find? (·.op = op) = none := by
      rw [List.find?_eq_none]; simpa using h1
    simp [isSampling, this]
  have ends : ∀ text (u : State), u.samples = s.samples →
      (s.endChain op text u).samples = s.samples := by
    intro text u hu
    unfold endChain
    repeat' split
    · rfl
    · rfl
    · unfold report; split <;> rfl
    · exact hu
  have checked : ∀ messages, (s.checkpoint op messages).samples = s.samples := by
    intro messages; unfold checkpoint; split <;> rfl
  unfold Input.ends at hi
  split at hi <;> try exact absurd hi id
  · cases hi
    simp only [take, contextEnded]
    split
    · split
      · refine ends _ _ ?_
        split
        · rfl
        · exact checked _
        · rfl
      · rfl
    · rfl
  · cases hi
    simp only [take, modelEnded, sampleEnded, h4]
    split
    · split
      · refine ends _ _ ?_
        unfold replied
        repeat' split
        all_goals rfl
      · simp
    · simp

theorem SamplesRan.meet (k : SamplesRan s) (a : Met i s u) : SamplesRan u := by
  obtain ⟨es, hl, -⟩ := (still_met a).log
  intro x hx
  rw [hl]
  refine IsSample.append ?_ es
  cases a with
  | told => exact k x hx
  | noted => exact k x hx
  | accepted =>
    simp only [abort, abortSamples, abortOp, abortCalls_eq, sayAll, List.mem_map] at hx
    obtain ⟨y, hy, rfl⟩ := hx
    have := k y hy
    split <;> exact this

theorem SamplesRan.take (k : SamplesRan s) (o : Outside s) (g : Good s) (c : i.Counted)
    (hs : ¬ s.Stale i) : SamplesRan ((s.arrive i).take i) := by
  have ka : ∀ es, ∀ x ∈ s.samples, IsSample (s.log ++ es) x.op := fun es x hx =>
    (k x hx).append es
  by_cases hi : i.isInterrupt = true
  · exact SamplesRan.meet (s := s.arrive i) (ka _) (take_met (s.arrive i) hi)
  simp only [Bool.not_eq_true] at hi
  by_cases he : ∀ op, i.ends op → IsSample (s.arrive i).log op
  · refine (o.take_ind (P := fun t _ => SamplesRan t ∧ ∀ op, i.ends op → IsSample t.log op)
      g c hs hi ⟨ka _, he⟩ ?_).2.1
    intro n m t t' h h' w _ _ p a
    obtain ⟨es, hl, -⟩ := a.returns
    exact ⟨p.1.act w.placed p.2 a, fun op h => hl ▸ (p.2 op h).append es⟩
  · obtain ⟨op, h1⟩ := Classical.not_forall.mp he
    obtain ⟨h1, h2⟩ := Classical.not_imp.mp h1
    obtain ⟨es, hl, -⟩ : ∃ es, ((s.arrive i).take i).log = (s.arrive i).log ++ es ∧
        ∀ e ∈ es, e.isEffect := by
      obtain ⟨n, m, a⟩ := take_acts g hs
      exact a.returns
    intro x hx
    rw [SamplesRan.unended (s := s.arrive i) (ka _) h1 h2] at hx
    rw [hl]
    exact (ka [.input i] x hx).append es

theorem SamplesRan.step (k : SamplesRan s) (o : Outside s) (g : Good s) (c : i.Counted) :
    SamplesRan (s.step i) := by
  rcases step_eq s i with ⟨-, h⟩ | ⟨hs, h⟩ <;> rw [h]
  · intro x hx
    simp only [say, List.append_assoc]
    exact (k x hx).append _
  · exact ((o.take g c hs).settle_ind (P := fun t _ => SamplesRan t) (g.take c hs)
      (o.ordered.take g c hs) (k.take o g c hs) fun w _ p a =>
        p.act w.placed (by simp [Input.ends]) a).2

theorem SamplesRan.new (keepParked : Bool) : SamplesRan (.new keepParked) := by
  simp [SamplesRan, State.new]

end State
end Machine
