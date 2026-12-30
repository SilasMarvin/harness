import Machine.Known
import Machine.Load

/-!
# How large a state is after a run

No list of it is longer than the size of the run's inputs, times a constant.
-/

namespace Machine

open History

/-- The messages, and the calls they ask for. -/
def messagesSize (ms : List Msg) : Nat := (ms.map fun m => 1 + m.uses.length).sum

def entrySize : Entry → Nat
  | .message m _ => 1 + m.uses.length
  | .checkpoint c => 1 + messagesSize c.messages
  | _ => 1

/-- One for the input, for each message, for each entry of a journal and for each call that these
ask for. -/
def Input.size : Input → Nat
  | .spawn _ seed => 1 + messagesSize seed
  | .resume _ journal seed => 1 + (journal.map entrySize).sum + messagesSize seed
  | .begin _ (.push ms) | .begin _ (.checkpoint ms) | .contextEnded _ (.replace ms) =>
    1 + messagesSize ms
  | .modelEnded _ (some m) _ | .interrupt _ (some m) | .interruptDelivery _ _ (some m) =>
    1 + messagesSize [m]
  | _ => 1

/-- The size of the inputs in `log`. -/
def size : List Event → Nat
  | [] => 0
  | .input i :: log => i.size + size log
  | .effect _ :: log => size log

/-- The calls that the inputs in `log` ask for. -/
def uses : List Event → List Nat
  | [] => []
  | .input i :: log => i.uses ++ uses log
  | .effect _ :: log => uses log

/-- How many inputs `log` has. -/
def steps : List Event → Nat
  | [] => 0
  | .input _ :: log => steps log + 1
  | .effect _ :: log => steps log

theorem size_append (a b : List Event) : size (a ++ b) = size a + size b := by
  induction a with
  | nil => simp [size]
  | cons e a ih => cases e <;> simp [size, ih, Nat.add_assoc]

theorem uses_append (a b : List Event) : uses (a ++ b) = uses a ++ uses b := by
  induction a with
  | nil => simp [uses]
  | cons e a ih => cases e <;> simp [uses, ih]

theorem steps_append (a b : List Event) : steps (a ++ b) = steps a + steps b := by
  induction a with
  | nil => simp [steps]
  | cons e a ih => cases e <;> simp [steps, ih]; omega

theorem usesOf_le (ms : List Msg) : (usesOf ms).length + ms.length ≤ messagesSize ms := by
  induction ms with
  | nil => simp [usesOf, messagesSize]
  | cons m ms ih =>
    simp only [usesOf, messagesSize, List.flatMap_cons, List.length_append, List.map_cons,
      List.sum_cons, List.length_cons] at ih ⊢
    omega

theorem entryUses_le (es : List Entry) :
    (es.flatMap entryUses).length ≤ (es.map entrySize).sum := by
  induction es with
  | nil => simp
  | cons e es ih =>
    simp only [List.flatMap_cons, List.length_append, List.map_cons, List.sum_cons]
    have : (entryUses e).length ≤ entrySize e := by
      cases e <;> simp only [entryUses, entrySize, List.length_nil] <;> try omega
      rename_i c; have := usesOf_le c.messages; omega
    omega

theorem Input.uses_le (i : Input) : i.uses.length + 1 ≤ i.size := by
  have h1 := usesOf_le
  have h2 := entryUses_le
  unfold Input.uses Input.size
  split <;> simp_all [messagesSize] <;> grind

theorem uses_le (log : List Event) : (uses log).length + steps log ≤ size log := by
  induction log with
  | nil => simp [uses, steps, size]
  | cons e log ih =>
    cases e with
    | effect => simpa [uses, steps, size] using ih
    | input i => have := i.uses_le; simp [uses, steps, size]; omega

theorem logLoad_one (log : List Event) : logLoad 1 log = log.length := by
  induction log with
  | nil => rfl
  | cons e es ih => cases e with
    | input => simp [ih, Event.load, Nat.add_comm]
    | effect e => cases e <;> simp [ih, Event.load, Nat.add_comm]

namespace State

variable {i : Input} {n m : Nat} {s s' : State} {h h' : Option Held}
  {K : Nat → Prop}

theorem load_acts (κ : Nat) (hκ : κ = 0 ∨ κ = 1) (g : Good s) (a : Acts i n m s h s' h') :
    s'.load κ h' ≤ s.load κ h + n + 8 * κ * m := by
  induction a with
  | refl => omega
  | snoc a b ih =>
    have h1 := ih g
    have h2 := load_act κ hκ (g.acts a).sound (g.acts a).distinct b
    rw [Nat.mul_add]
    omega
  | weaken a h1 h2 ih =>
    have := ih g
    have := Nat.mul_le_mul_left (8 * κ) h2
    omega

/-- The messages that a resume has yet to append are fewer than `N` by two at least. -/
def Seeded (N : Nat) (s : State) : Prop := ∀ r, s.resume = some r → r.seed.length + 2 ≤ N

theorem Seeded.acts {N : Nat} (k : s.Seeded N) (a : Acts i n m s h s' h')
    (hi : ∀ op journal seed, i = .resume op journal seed → seed.length + 2 ≤ N) :
    s'.Seeded N := by
  induction a with
  | refl => exact k
  | snoc _ a ih =>
    have := ih k
    unfold Seeded at this ⊢
    acts a <;> grind [planResume]
  | weaken _ _ _ ih => exact ih k

def _root_.Machine.Event.isEffect : Event → Bool
  | .effect _ => true
  | .input _ => false

/-- An action returns effects and takes no input. -/
theorem _root_.Machine.Act.returns (a : Act i n m s h s' h') :
    ∃ es, s'.log = s.log ++ es ∧ ∀ e ∈ es, e.isEffect := by
  acts a
  all_goals first
    | exact ⟨[], (List.append_nil _).symm, by simp⟩
    | (refine ⟨_, by (try simp only [List.append_assoc]); rfl, ?_⟩
       simp [Event.isEffect]; done)
    | (refine ⟨_, by (try simp only [List.append_assoc]); rfl, ?_⟩; grind [Event.isEffect])

theorem _root_.Machine.Acts.returns (a : Acts i n m s h s' h') :
    ∃ es, s'.log = s.log ++ es ∧ ∀ e ∈ es, e.isEffect := by
  induction a with
  | refl => exact ⟨[], by simp, by simp⟩
  | snoc _ a ih =>
    obtain ⟨es, h1, h2⟩ := ih
    obtain ⟨es', h3, h4⟩ := a.returns
    exact ⟨es ++ es', by simp [h3, h1], by grind⟩
  | weaken _ _ _ ih => exact ih

/-- A step takes one input and returns effects. -/
theorem step_log (g : Good s) (c : i.Counted) :
    ∃ es, (s.step i).log = s.log ++ .input i :: es ∧ ∀ e ∈ es, e.isEffect := by
  rcases step_eq s i with ⟨-, h⟩ | ⟨-, h⟩ <;> rw [h]
  · exact ⟨[.effect (.refused .usedTicket)], by simp [State.say], by simp [Event.isEffect]⟩
  · have t : ∃ es, ((s.arrive i).take i).log = (s.arrive i).log ++ es ∧ ∀ e ∈ es, e.isEffect := by
      rcases walk_take (i := i) (g.sound.arrive _ _ : Sound (s.arrive i))
        (by simp [State.arrive, Fresh]) with ⟨-, a⟩ | ⟨u, h, n, m, a, -, -, -, b⟩
      · exact a.returns
      · obtain ⟨es, h1, h2⟩ := a.returns
        obtain ⟨es', h3, h4⟩ := b.returns
        exact ⟨es ++ es', (h3.trans (congrArg (· ++ es') h1)).trans (List.append_assoc ..),
            by grind⟩
    obtain ⟨es, h1, h2⟩ := t
    obtain ⟨es', h3, h4⟩ := (walk_settle (i := i) (g.take c)).returns
    exact ⟨es ++ es', by rw [h3, h1]; simp [State.arrive], by grind⟩

theorem effects_only {es : List Event} (h : ∀ e ∈ es, e.isEffect) :
    size es = 0 ∧ uses es = [] ∧ steps es = 0 := by
  induction es with
  | nil => exact ⟨rfl, rfl, rfl⟩
  | cons e es ih =>
    have := ih fun e he => h e (by simp [he])
    cases e with
    | input => exact absurd (h _ (List.mem_cons_self ..)) (by simp [Event.isEffect])
    | effect => exact this

theorem Known.mono {K' : Nat → Prop} (k : s.Known K h) (hk : ∀ id, K id → K' id) : s.Known K' h :=
  ⟨fun a b => hk _ (k.opened a b), fun a b c d => hk _ (k.after a b c d),
    fun a b c d e f => hk _ (k.queue a b c d e f), fun a b c d e f => hk _ (k.pending a b c d e f),
    fun a b c d e f => hk _ (k.held a b c d e f), fun a b c d e f => hk _ (k.resume a b c d e f),
    fun a b c d e f => hk _ (k.interrupt a b c d e f), fun a b c d e f =>
        hk _ (k.marks a b c d e f),
    fun a b => hk _ (k.calls a b)⟩

/-- What holds between two steps. -/
structure Kept (s : State) : Prop where
  good : Good s
  known : s.Known (· ∈ uses s.log) none
  seeded : s.Seeded (size s.log + 1)
  load : s.load 0 none ≤ 26 * steps s.log

theorem Kept.new (keepParked : Bool) : Kept (.new keepParked) where
  good := .new keepParked
  known := by constructor <;> simp [State.new, St.new]
  seeded := by simp [Seeded, State.new]
  load := by simp [State.new, State.load, State.held, Op.load, logLoad, callsLoad, unstarted]

theorem Input.seed_le {op : Nat} {seed : List Msg} {journal : List Entry} :
    seed.length + 1 ≤ (Input.spawn op seed).size ∧
      seed.length + 1 ≤ (Input.resume op journal seed).size := by
  have := usesOf_le seed
  constructor <;> simp only [Input.size] <;> omega

theorem Kept.step (k : Kept s) (c : i.Counted) : Kept (s.step i) := by
  obtain ⟨es, hl, he⟩ := step_log k.good c
  obtain ⟨e1, e2, e3⟩ := effects_only he
  have hs : size (s.step i).log = size s.log + i.size := by
    rw [hl, size_append]; simp [size, e1]
  have hu : uses (s.step i).log = uses s.log ++ i.uses := by
    rw [hl, uses_append]; simp [uses, e2]
  have ht : steps (s.step i).log = steps s.log + 1 := by
    rw [hl, steps_append]; simp [steps, e3]
  have hi : ∀ op journal seed, i = .resume op journal seed →
      seed.length + 2 ≤ size (s.step i).log + 1 := by
    rintro op journal seed rfl
    have := (Input.seed_le (op := op) (seed := seed) (journal := journal)).2
    omega
  have k0 : s.Seeded (size (s.step i).log + 1) := fun r hr => by have := k.seeded r hr; omega
  refine ⟨k.good.step c, ?_, ?_, ?_⟩
  · rw [hu]
    exact (k.known.mono fun id h => List.mem_append_left _ h).step k.good c
      fun id h => List.mem_append_right _ h
  · generalize size (s.step i).log + 1 = N at *
    rcases step_eq s i with ⟨-, h⟩ | ⟨-, h⟩ <;> rw [h]
    · exact k0
    · have ka : (s.arrive i).Seeded N := k0
      have kt : ((s.arrive i).take i).Seeded N := by
        rcases walk_take (i := i) (k.good.sound.arrive _ _ : Sound (s.arrive i))
          (by simp [State.arrive, Fresh]) with ⟨-, a⟩ | ⟨u, h, n, m, a, -, -, -, b⟩
        · exact ka.acts a hi
        · exact (ka.acts a.one hi).acts b hi
      exact kt.acts (walk_settle (k.good.take c)) hi
  · rw [ht]
    have hk := k.load
    have hh : State.held i.held ≤ 3 := by unfold State.held; split <;> omega
    have hw := logLoad_append 0 s.log
    rcases step_eq s i with ⟨-, h⟩ | ⟨-, h⟩ <;> rw [h]
    · simp only [State.load, State.say, logLoad_append, logLoad_cons, logLoad_nil, Event.load]
        at hk ⊢
      omega
    · have ka : (s.arrive i).load 0 i.held ≤ s.load 0 none + 4 := by
        simp only [State.load, State.arrive, logLoad_append, logLoad_cons, logLoad_nil, Event.load,
          State.held, Option.isSome_none] at hh ⊢
        simp
        omega
      have ks : Sound (s.arrive i) := k.good.sound.arrive _ _
      have kt : ((s.arrive i).take i).load 0 none ≤ (s.arrive i).load 0 i.held + 12 := by
        rcases walk_take (i := i) ks (by simp [State.arrive, Fresh]) with
          ⟨hw, a⟩ | ⟨u, h, n, m, a, -, hu, hn, b⟩
        · have := load_acts 0 (.inl rfl) (k.good.arrive c hw) a
          omega
        · have h1 := load_act 0 (.inl rfl) ks k.good.distinct a
          have h2 := load_acts 0 (.inl rfl) (k.good.first c a hu) b
          omega
      have := load_acts 0 (.inl rfl) (k.good.take c) (walk_settle (i := i) (k.good.take c))
      omega

/-- With inputs of the size `size`, a step that takes `i` has room for `26 * size`. -/
theorem Kept.room (k : Kept s) (c : i.Counted) :
    s.load 1 none + 8 * s.gives i + 26 ≤ 26 * (size s.log + i.size) + s.log.length := by
  have h1 : s.history.opened.length ≤ (uses s.log).length :=
    k.good.distinct.length_le_of_subset k.known.opened
  have h2 : s.calls.length ≤ (uses s.log).length := by
    rw [← s.calls.length_map (·.id)]
    refine k.good.sound.callsDistinct.length_le_of_subset fun id h => ?_
    obtain ⟨c, hc, rfl⟩ := List.mem_map.mp h
    exact k.known.calls c hc
  have h3 : s.gives i ≤ (uses s.log).length + i.uses.length := by
    unfold gives
    split
    · rename_i op journal seed
      unfold resuming
      split
      · rename_i history hr
        split
        · refine Nat.le_trans (List.Nodup.length_le_of_subset
            (replay_agrees c hr).2.openedDistinct fun id h => ?_) (Nat.le_add_left _ _)
          exact List.mem_append_left _ (List.mem_flatMap.mpr (replay_opened hr id h))
        · omega
      · omega
    · cases hw : s.writing with
      | none => simp
      | some w =>
        obtain ⟨base, j⟩ := k.good.journaled
        rcases j.flight with ⟨h, -⟩ | ⟨w', es, h, -, -, -, hm⟩
        · simp [hw] at h
        · rw [hw, Option.some.injEq] at h
          subst h
          have := hm.openedDistinct.length_le_of_subset (k.known.after w hw)
          simp only [Option.map_some, Option.getD_some]
          omega
    · omega
  have h4 : callsLoad s.history.opened s.calls ≤
      7 * s.history.opened.length + 7 * s.calls.length := by
    have h5 : unstarted s.history.opened s.calls ≤ s.history.opened.length := List.countP_le_length
    have h6 : (s.calls.map (·.load)).sum ≤ 7 * s.calls.length := by
      induction s.calls with
      | nil => simp
      | cons c cs ih =>
        have : c.load ≤ 7 := by unfold Call.load; split <;> (try split) <;> omega
        simp only [List.map_cons, List.sum_cons, List.length_cons]; omega
    unfold callsLoad
    omega
  have h5 := k.load
  have h6 := uses_le s.log
  have h7 := i.uses_le
  have h8 : logLoad 1 s.log = s.log.length := logLoad_one _
  unfold State.load at h5 ⊢
  omega

end State
end Machine
