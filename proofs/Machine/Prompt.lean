import Machine.Reports

/-!
# When a report is durable, its interrupt is answered
-/

namespace Machine

open History

namespace State

variable {i : Input} {n m : Nat} {s s' : State} {h h' : Option Held}

theorem _root_.Machine.Act.answers_first (a : Act (.written .durable) n m s h s' h') {after : St}
    {op : Nat} (hw : s.writing = some ⟨after, .reported op⟩) (hw' : s'.writing = none) :
    ∃ more, s'.log = s.log ++ .effect (.reply op (.ok .reported)) :: more := by
  acts a
  all_goals first
    | exact absurd (hw.symm.trans hw') (by simp)
    | (exfalso; simp_all [Then.isStart]; done)
    | (simp_all; done)

/-- What the state holds of the write in flight, and what followed each that was durable. -/
structure Prompt (s : State) : Prop where
  idle : s.writing = none → inFlight s.log = none
  aloft : ∀ w, s.writing = some w → ∃ items, inFlight s.log = some items ∧
    ∀ op, (∃ x ∈ items, x.reports op) → w.next = .reported op
  prompt : ∀ past rest items op, s.log = past ++ .input (.written .durable) :: rest →
    inFlight past = some items → (∃ x ∈ items, x.reports op) →
      ∃ more, rest = .effect (.reply op (.ok .reported)) :: more

theorem Prompt.new (keepParked : Bool) : Prompt (.new keepParked) := by
  constructor <;> simp [State.new, inFlight]

/-- Effects bring nothing new. -/
theorem prompt_append {log es : List Event} (he : ∀ e ∈ es, e.isEffect)
    (k : ∀ past rest items op, log = past ++ .input (.written .durable) :: rest →
      inFlight past = some items → (∃ x ∈ items, x.reports op) →
        ∃ more, rest = .effect (.reply op (.ok .reported)) :: more) :
    ∀ past rest items op, log ++ es = past ++ .input (.written .durable) :: rest →
      inFlight past = some items → (∃ x ∈ items, x.reports op) →
        ∃ more, rest = .effect (.reply op (.ok .reported)) :: more := by
  intro past rest items op e h1 h2
  rcases split_append e with ⟨more, h3, rfl⟩ | ⟨mid, -, h3⟩
  · obtain ⟨more', rfl⟩ := k past more items op h3 h1 h2
    exact ⟨more' ++ es, rfl⟩
  · have := he _ (h3 ▸ List.mem_append_right _ (List.mem_cons_self ..))
    simp [Event.isEffect] at this

theorem Prompt.act (k : Prompt s) (r : Reporting s) (q : Sound s)
    (hw : ∀ d, i = .written d → s.writing = none) (a : Act i n m s h s' h') : Prompt s' := by
  obtain ⟨es, hl, he⟩ := a.returns
  suffices h : (s'.writing = none → inFlight s'.log = none) ∧ ∀ w, s'.writing = some w →
      ∃ items, inFlight s'.log = some items ∧
        ∀ op, (∃ x ∈ items, x.reports op) → w.next = .reported op from
    ⟨h.1, h.2, hl ▸ prompt_append he k.prompt⟩
  by_cases h1 : s'.writing = s.writing
  · obtain ⟨⟨es, hl, hq⟩, -⟩ := a.quiet h1
    rw [h1, hl, inFlight_aside fun e he => quiet_aside (hq e he)]
    exact ⟨k.idle, k.aloft⟩
  · rcases a.moves h1 q.new_writing with ⟨w, rest, after, -, h2, -, h4, -, -, -, h7, -⟩ |
      ⟨-, -, -, -, -, w, h2, h3⟩
    · refine ⟨by simp [h4], fun v hv => ⟨w.items, by rw [h7, inFlight_snoc],
        fun op ⟨x, h5, h6⟩ => ?_⟩⟩
      obtain rfl := Option.some.inj (h4.symm.trans hv)
      have h8 := r.counted w (by simp [h2]) op
      have h9 : 0 < w.items.countP (·.reports op) := List.countP_pos_iff.mpr ⟨x, h5, h6⟩
      split at h8
      · assumption
      · omega
    · rcases h3 with ⟨h3, -⟩ | ⟨h3 | h3, -⟩ <;> simp [hw _ h3] at h2

theorem Prompt.input (k : Prompt s) (i : Input) (ticket : Nat)
    (hi : s.writing = none ∨ ∀ d, i ≠ .written d) :
    Prompt { s with log := s.log ++ [.input i], ticket := ticket } := by
  refine ⟨fun h => ?_, fun w hw => ?_, fun past rest items op e h1 h2 => ?_⟩
  · have := k.idle h
    simp only [inFlight_snoc]
    split <;> simp_all
  · have hi := hi.resolve_left (by simp [show s.writing = _ from hw])
    rw [inFlight_aside]
    · exact k.aloft w hw
    · cases i <;> simp [Event.aside]
      exact absurd rfl (hi _)
  · rcases split_append e with ⟨more, h3, rfl⟩ | ⟨mid, h3, h4⟩
    · obtain ⟨more', rfl⟩ := k.prompt past more items op h3 h1 h2
      exact ⟨more' ++ [.input i], rfl⟩
    · cases mid with
      | nil =>
        simp only [List.nil_append, List.cons.injEq, Event.input.injEq] at h4
        rw [h3, List.append_nil, k.idle (hi.resolve_right fun h => h _ h4.1)] at h1
        simp at h1
      | cons x mid => simp at h4

theorem Prompt.answer (k : Prompt s) (q : Sound s) {d : Written} {w : Writing}
    (hw : s.writing = some w) (a : Act (.written d) n m (s.arrive (.written d)) h s' h')
    (hw' : s'.writing = none) : Prompt s' := by
  have ks : Sound (s.arrive (.written d)) := q.arrive _ _
  rcases a.moves (fun h => absurd ((hw'.symm.trans h).trans hw) (by simp)) ks.new_writing with
    ⟨_, _, _, h, -⟩ | ⟨-, -, -, ⟨es, hl, hq⟩, -⟩
  · exact absurd (h.symm.trans hw) (by simp)
  refine ⟨fun _ => ?_, by simp [hw'], fun past rest items op e h1 h2 => ?_⟩
  · rw [hl, inFlight_aside fun e he => quiet_aside (hq e he), arrive, inFlight_snoc]
  have hl' : s'.log = s.log ++ .input (.written d) :: es := by rw [hl]; simp [arrive]
  rcases split_append (hl' ▸ e) with ⟨more, h3, rfl⟩ | ⟨mid, h3, h4⟩
  · obtain ⟨more', rfl⟩ := k.prompt past more items op h3 h1 h2
    exact ⟨more' ++ .input (.written d) :: es, rfl⟩
  · cases mid with
    | nil =>
      simp only [List.nil_append, List.cons.injEq, Event.input.injEq, Input.written.injEq] at h4
      obtain ⟨rfl, rfl⟩ := h4
      obtain rfl : past = s.log := by simpa using h3
      obtain ⟨items', h5, h6⟩ := k.aloft w hw
      obtain rfl := Option.some.inj (h1.symm.trans h5)
      obtain ⟨after, next⟩ := w
      obtain rfl : next = _ := h6 op h2
      obtain ⟨more, h7⟩ := a.answers_first (show (s.arrive _).writing = _ from hw) hw'
      exact ⟨more, List.append_cancel_left (hl.symm.trans h7)⟩
    | cons x mid =>
      simp only [List.cons_append, List.cons.injEq] at h4
      have := hq (.input (.written .durable)) (h4.2 ▸ by simp)
      simp [Event.quiet] at this

theorem Prompt.step (k : Prompt s) (r : Reported s) (g : Good s) (c : i.Counted) :
    Prompt (s.step i) :=
  (g.step_ind (P := fun t => Reported t ∧ Prompt t) c
    (fun ticket hw => ⟨r.input i ticket hw, k.input i ticket hw⟩)
    (fun _ hw a ht => ⟨r.answer g.sound hw a ht, k.answer g.sound hw a ht⟩)
    fun g hw p a => ⟨p.1.act g.sound hw a, p.2.act p.1.reporting g.sound hw a⟩).2

end State
end Machine
