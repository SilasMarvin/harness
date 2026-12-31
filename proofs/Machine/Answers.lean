import History.Consequences
import Machine.Owed
import Machine.Size

/-!
# Every ticket is answered once
-/

namespace Machine

open History

namespace State

variable {i : Input} {n m : Nat} {s s' : State} {h h' : Option Held}

theorem admitted_snoc (log : List Event) (e : Event) : admitted (log ++ [e]) = match e with
    | .input i => match i.ticket with
      | some op => if (admitted log).getLastD 0 < op then admitted log ++ [op] else admitted log
      | none => admitted log
    | _ => admitted log := by
  simp [admitted]
  rfl

theorem admitted_effects {log es : List Event} (h : ∀ e ∈ es, e.isEffect) :
    admitted (log ++ es) = admitted log := by
  induction es generalizing log with
  | nil => simp
  | cons e es ih =>
    rw [List.append_cons, ih fun x hx => h x (by simp [hx]), admitted_snoc]
    have := h e (by simp)
    cases e <;> simp_all [Event.isEffect]

/-- The tickets of a run, each once. -/
theorem admitted_distinct (log : List Event) :
    (admitted log).Nodup ∧ ∀ op ∈ admitted log, op ≤ (admitted log).getLastD 0 := by
  induction log using snoc_induction with
  | nil => simp [admitted]
  | snoc log e ih =>
    obtain ⟨h1, h2⟩ := ih
    rw [admitted_snoc]
    repeat' split
    all_goals first
      | exact ⟨h1, h2⟩
      | skip
    rename_i op _ hop
    constructor
    · refine List.nodup_append.mpr ⟨h1, by simp, ?_⟩
      intro a ha b hb
      have := h2 a ha
      simp only [List.mem_singleton] at hb
      omega
    · intro a ha
      simp only [List.getLastD_concat]
      rcases List.mem_append.mp ha with ha | ha
      · have := h2 a ha; omega
      · simp at ha; omega

/-- Every ticket the kernel took is answered or owed, and not both. -/
structure Answers (s : State) (h : Option Held) : Prop where
  ticket : s.ticket = (admitted s.log).getLastD 0
  all : ∀ t, (s.owed h ++ replies s.log).count t = (admitted s.log).count t

theorem _root_.Machine.Act.ticket (a : Act i n m s h s' h') : s'.ticket = s.ticket := by
  acts a

theorem Answers.act (k : Answers s h) (q : Sound s) (a : Act i n m s h s' h') :
    Answers s' h' := by
  obtain ⟨es, hl, he⟩ := a.returns
  have ha : admitted s'.log = admitted s.log := by rw [hl, admitted_effects he]
  refine ⟨by rw [a.ticket, ha]; exact k.ticket, fun t => ?_⟩
  rw [ha, ← k.all t]
  refine owed_act a q (fun t => ?_) t
  have h1 := k.all t
  have h2 := List.nodup_iff_count.mp (admitted_distinct s.log).1 t
  rw [List.count_append] at h1
  omega

theorem input_held (i : Input) : i.held.toList.map Held.op = i.ticket.toList := by
  cases i <;> rfl

theorem Answers.arrive (k : Answers s none) (hs : ¬ s.Stale i) : Answers (s.arrive i) i.held := by
  have ho : ∀ t, ((s.arrive i).owed i.held).count t =
      i.ticket.toList.count t + (s.owed none).count t := by
    intro t
    rw [← input_held]
    unfold owed
    simp only [List.count_append, Nat.add_assoc, Option.toList_none, List.map_nil,
      List.count_nil, Nat.zero_add]
    rfl
  have hr : replies (s.arrive i).log = replies s.log := by simp [State.arrive, replies]
  have ha : admitted (s.arrive i).log = admitted s.log ++ i.ticket.toList := by
    show admitted (s.log ++ [.input i]) = _
    rw [admitted_snoc]
    cases ht : i.ticket with
    | none => simp [ht]
    | some op =>
      simp only [ht]
      rw [ite_eq_left (by
        rw [← k.ticket]; exact Nat.lt_of_not_le fun hc => hs ⟨op, ht, hc⟩)]
      rfl
  refine ⟨?_, fun t => ?_⟩
  · show i.ticket.getD s.ticket = _
    rw [ha]
    cases ht : i.ticket with
    | none => simpa using k.ticket
    | some op => simp
  · have := k.all t
    rw [ha, List.count_append, List.count_append, ho, hr, ← this, List.count_append]
    omega

/-- What holds once an input has been taken. -/
theorem Answers.take (k : Answers s none) (g : Good s) (c : i.Counted) (hs : ¬ s.Stale i) :
    Answers ((s.arrive i).take i) none := by
  have ka := k.arrive hs
  refine g.take_ind (P := Answers) c hs (fun _ => ka) ?_ fun g _ p a => p.act g.sound a
  intro d w n m t h hi _ a _
  subst hi
  exact ka.act (g.sound.arrive _ _) a

/-- What holds between two steps. -/
theorem Answers.step (k : Answers s none) (g : Good s) (c : i.Counted) :
    Answers (s.step i) none := by
  rcases step_eq s i with ⟨⟨op, ht, hop⟩, h⟩ | ⟨hs, h⟩ <;> rw [h]
  · have ha : admitted (s.log ++ [.input i]) = admitted s.log := by
      rw [admitted_snoc]
      simp only [ht]
      rw [ite_eq_right (by rw [← k.ticket]; omega)]
    have k' : Answers { s with log := s.log ++ [.input i] } none :=
      ⟨ha ▸ k.ticket, fun t => by
        have := k.all t
        rw [ha, ← this]
        simp [replies]
        rfl⟩
    exact k'.act (i := i) (g.sound.arrive _ s.ticket) (.refused .usedTicket)
  · exact (g.take c hs).settle_held (P := Answers) (k.take g c hs) fun g p a => p.act g.sound a

theorem Answers.new (keepParked : Bool) : Answers (.new keepParked) none :=
  ⟨rfl, fun _ => rfl⟩

/-- An agent that is over owes nothing. -/
theorem Sound.owes_none (k : Sound s) (h : s.phase = .over) : s.owed none = [] := by
  have hp := k.phase
  rw [h] at hp
  obtain ⟨⟨h1, h2, h3, -, h4, h5, -⟩, h6, h7, h8, h9, -⟩ := hp
  simp [owed, h1, h2, h3, h4, h5, h6, h7, h8, h9]

end State
end Machine
