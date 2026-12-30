import Machine.Run

/-!
# Where the calls come from

Every call a state knows was asked for in a message that an input brought.
-/

namespace Machine

open History

def usesOf (ms : List Msg) : List Nat := ms.flatMap (·.uses)

/-- The calls an entry asks for. -/
def entryUses : Entry → List Nat
  | .message m _ => m.uses
  | .checkpoint c => usesOf c.messages
  | _ => []

@[simp] theorem mem_usesOf {ms : List Msg} {id : Nat} : id ∈ usesOf ms ↔ ∃ m ∈ ms, id ∈ m.uses := by
  simp [usesOf]

theorem append_opened {s s' : St} {m : Msg} {reply : Bool} (h : s.append m reply = .ok s') :
    ∀ id ∈ s'.opened, id ∈ s.opened ∨ id ∈ m.uses := by
  have closed : ∀ (results : List Nat) (opened parked o p : List Nat),
      St.close results opened parked = some (o, p) → ∀ id ∈ o, id ∈ opened := by
    intro results
    induction results with
    | nil => intro opened parked o p h; simp [St.close] at h; simp [h.1]
    | cons r rs ih =>
      intro opened parked o p h id hid
      simp only [St.close] at h
      split at h
      · have := ih _ _ _ _ h id hid
        exact (List.mem_filter.mp this).1
      · simp at h
  unfold St.append St.answer at h
  grind

theorem appendAll_opened {ms : List Msg} {s s' : St} (h : St.appendAll ms s = .ok s') :
    ∀ id ∈ s'.opened, id ∈ s.opened ∨ id ∈ usesOf ms := by
  induction ms generalizing s with
  | nil => simp only [St.appendAll, Except.ok.injEq] at h; subst h; exact fun id hid => .inl hid
  | cons m ms ih =>
    simp only [St.appendAll] at h
    split at h
    · rename_i s1 h1
      intro id hid
      have := ih h id hid
      have := append_opened h1 id
      simp only [mem_usesOf, List.mem_cons] at *
      grind
    · simp at h

theorem restore_opened {c : Ckpt} {s : St} (h : St.restore c = .ok s) :
    ∀ id ∈ s.opened, id ∈ usesOf c.messages := by
  unfold St.restore at h
  split at h
  · rename_i s1 h1
    have := appendAll_opened h1
    unfold St.finish at h
    have hn : St.new.opened = [] := rfl
    grind
  · simp at h

theorem next_opened {s s' : St} {e : Entry} (h : s.next e = .ok s') :
    ∀ id ∈ s'.opened, id ∈ s.opened ∨ id ∈ entryUses e := by
  cases e with
  | message m reply => exact append_opened h
  | checkpoint c =>
    simp only [St.next, St.replace] at h
    repeat' split at h
    all_goals first
      | (simp at h; done)
      | exact fun id hid => .inr (restore_opened h id hid)
  | _ => simp only [St.next] at h; grind

theorem all_opened {es : List Entry} {s s' : St} (h : St.all es s = .ok s') :
    ∀ id ∈ s'.opened, id ∈ s.opened ∨ ∃ e ∈ es, id ∈ entryUses e := by
  induction es generalizing s with
  | nil => simp only [St.all, Except.ok.injEq] at h; subst h; exact fun id hid => .inl hid
  | cons e es ih =>
    simp only [St.all] at h
    split at h
    · rename_i s1 h1
      intro id hid
      have := ih h id hid
      have := next_opened h1 id
      grind
    · simp at h

theorem run_opened {es : List Entry} {s s' : St} {pos : Nat} (h : St.run pos es s = .ok s') :
    ∀ id ∈ s'.opened, id ∈ s.opened ∨ ∃ e ∈ es, id ∈ entryUses e := by
  induction es generalizing s pos with
  | nil => simp only [St.run, Except.ok.injEq] at h; subst h; exact fun id hid => .inl hid
  | cons e es ih =>
    simp only [St.run] at h
    split at h
    · rename_i s1 h1
      intro id hid
      have := ih h id hid
      have := next_opened h1 id
      grind
    · simp at h

theorem newest_mem {es before after : List Entry} {c : Ckpt}
    (h : newest es = some (before, c, after)) : .checkpoint c ∈ es ∧ ∀ e ∈ after, e ∈ es := by
  induction es generalizing before with
  | nil => simp [newest] at h
  | cons e es ih =>
    simp only [newest] at h
    cases hn : newest es with
    | some x =>
      obtain ⟨b, c', a⟩ := x
      simp only [hn, Option.some.injEq, Prod.mk.injEq] at h
      obtain ⟨-, rfl, rfl⟩ := h
      have := ih hn
      exact ⟨by simp [this.1], fun e he => by simp [this.2 e he]⟩
    | none =>
      simp only [hn] at h
      split at h
      · simp only [Option.some.injEq, Prod.mk.injEq] at h
        obtain ⟨-, rfl, rfl⟩ := h
        exact ⟨by simp, fun e he => by simp [he]⟩
      · simp at h

theorem replay_opened {journal : List Entry} {s : St} (h : replay journal = .ok s) :
    ∀ id ∈ s.opened, ∃ e ∈ journal, id ∈ entryUses e := by
  unfold replay at h
  have hn : St.new.opened = [] := rfl
  split at h
  · intro id hid
    have := run_opened h id hid
    simpa [hn] using this
  · rename_i before c after hc
    have hm := newest_mem hc
    split at h
    · rename_i s1 h1
      intro id hid
      rcases run_opened h id hid with h | ⟨e, he, h⟩
      · exact ⟨_, hm.1, restore_opened h1 id h⟩
      · exact ⟨e, hm.2 e he, h⟩
    · simp at h

/-- The calls an input asks for. -/
def Input.uses : Input → List Nat
  | .spawn _ seed => usesOf seed
  | .resume _ journal seed => journal.flatMap entryUses ++ usesOf seed
  | .begin _ (.push ms) | .begin _ (.checkpoint ms) | .contextEnded _ (.replace ms) => usesOf ms
  | .modelEnded _ (some m) _ => m.uses
  | .interrupt _ (some m) | .interruptDelivery _ _ (some m) => m.uses
  | _ => []

/-- `K` holds of every call that the state, or the ticket in hand, may make open. -/
structure State.Known (K : Nat → Prop) (s : State) (h : Option Held) : Prop where
  opened : ∀ id ∈ s.history.opened, K id
  after : ∀ w, s.writing = some w → ∀ id ∈ w.after.opened, K id
  queue : ∀ w ∈ s.queue, ∀ x ∈ w.items, ∀ id ∈ entryUses x.entry, K id
  pending : ∀ p ∈ s.pending, ∀ m ∈ p.held.messages, ∀ id ∈ m.uses, K id
  held : ∀ x, h = some x → ∀ m ∈ x.messages, ∀ id ∈ m.uses, K id
  resume : ∀ r, s.resume = some r → ∀ m ∈ r.seed, ∀ id ∈ m.uses, K id
  interrupt : ∀ x, s.interrupt = some x → ∀ m, x.note = some m → ∀ id ∈ m.uses, K id
  marks : ∀ x ∈ s.marks, ∀ m, x.interrupt.note = some m → ∀ id ∈ m.uses, K id
  calls : ∀ c ∈ s.calls, K c.id

namespace State

variable {i : Input} {n m : Nat} {s s' : State} {h h' : Option Held} {K : Nat → Prop}

theorem give_uses {op : Nat} {ms : List Msg} {x : Item} (h : x ∈ give op ms) :
    ∃ m ∈ ms, entryUses x.entry = m.uses := by
  simp only [give, List.mem_map] at h
  obtain ⟨m, hm, rfl⟩ := h
  exact ⟨m, hm, rfl⟩

theorem resumeItems_uses {r : Resume} {x : Item} (h : x ∈ resumeItems r) :
    entryUses x.entry = [] ∨ ∃ m ∈ r.seed, entryUses x.entry = m.uses := by
  simp only [resumeItems, List.mem_append, List.mem_cons] at h
  rcases h with (rfl | h) | h
  · exact .inl rfl
  · split at h
    · simp at h
    · simp only [List.mem_singleton] at h; subst h; exact .inl rfl
  · exact .inr (give_uses h)

theorem reportItems_uses {x : Interrupt} {op : Nat} {text : Bool} {y : Item}
    (h : y ∈ s.reportItems x op text) :
    entryUses y.entry = [] ∨ ∃ m, x.note = some m ∧ entryUses y.entry = m.uses := by
  simp only [reportItems, List.mem_append, List.mem_map, List.mem_singleton] at h
  rcases h with ((h | ⟨c, -, rfl⟩) | h) | rfl
  · split at h
    · simp only [List.mem_singleton] at h; subst h; exact .inl rfl
    · simp at h
  · exact .inl rfl
  · split at h
    · rename_i m hm
      simp only [List.mem_singleton] at h; subst h; exact .inr ⟨m, hm, rfl⟩
    · simp at h
  · exact .inl rfl

theorem answers_uses {x : Item} (h : x ∈ s.answers) : entryUses x.entry = [] := by
  simp only [answers, List.mem_map] at h
  obtain ⟨c, -, rfl⟩ := h
  rfl

theorem checked_uses {h : Held} {items : List Item} {landed : Bool}
    (c : Checked i s h items landed) :
    ∀ x ∈ items, ∀ id ∈ entryUses x.entry, ∃ m ∈ h.messages, id ∈ m.uses := by
  intro x hx id hid
  cases c with
  | push => obtain ⟨m, hm, e⟩ := give_uses hx; exact ⟨m, hm, e ▸ hid⟩
  | checkpoint =>
    simp only [List.mem_singleton] at hx; subst hx
    simpa [carryOn, entryUses] using hid
  | reply _ hm =>
    simp only [List.mem_singleton] at hx; subst hx
    exact ⟨_, hm, hid⟩

theorem planResume_known {op : Nat} {journal : List Entry} {seed : List Msg} {history : St}
    {r : Resume} (h : s.planResume op journal seed = .ok (history, r)) :
    r.seed = seed ∧ ∀ id ∈ history.opened, ∃ e ∈ journal, id ∈ entryUses e := by
  unfold planResume at h
  split at h
  · simp at h
  rename_i history' hr
  have hk := replay_opened hr
  dsimp only at h
  generalize hx : (if (history'.opened.filter fun c =>
      !(s.keepParked && decide (c ∈ history'.parked))) = [] then Except.ok history'
      else history'.next (results (history'.opened.filter fun c =>
        !(s.keepParked && decide (c ∈ history'.parked))))) = x at h
  cases x <;> dsimp only at h
  · simp at h
  split at h
  · simp at h
  · simp only [Except.ok.injEq, Prod.mk.injEq] at h
    obtain ⟨rfl, rfl⟩ := h
    exact ⟨rfl, hk⟩

theorem afterAll_known {items : List Item} {after : St} (h : afterAll s.history items = .ok after) :
    ∀ id ∈ after.opened, id ∈ s.history.opened ∨ ∃ x ∈ items, id ∈ entryUses x.entry := by
  intro id hid
  rcases all_opened h id hid with h | ⟨e, he, h⟩
  · exact .inl h
  · obtain ⟨x, hx, rfl⟩ := List.mem_map.mp he
    exact .inr ⟨x, hx, h⟩

theorem Known.act_opened (k : s.Known K h) (a : Act i n m s h s' h') (hi : ∀ id ∈ i.uses, K id) :
    ∀ id ∈ s'.history.opened, K id := by
  acts a <;> first
    | exact k.opened
    | exact fun id h => k.after _ ‹_› id h
    | skip
  rename_i hj _ _ _ hp
  intro id hid
  obtain ⟨e, he, h⟩ := (planResume_known hp).2 id hid
  refine hi id ?_
  rw [hj]
  exact List.mem_append_left _ (List.mem_flatMap.mpr ⟨e, he, h⟩)

theorem Known.act_after (k : s.Known K h) (a : Act i n m s h s' h') :
    ∀ w, s'.writing = some w → ∀ id ∈ w.after.opened, K id := by
  acts a <;> first
    | exact k.after
    | (intro w hw; simp at hw; done)
    | skip
  rename_i w rest after _ _ hq ha
  intro w' hw' id hid
  simp only [Option.some.injEq] at hw'
  subst hw'
  rcases afterAll_known ha id hid with h | ⟨x, hx, h⟩
  · exact k.opened id h
  · exact k.queue w (by simp [hq]) x hx id h

theorem Known.act_queue (k : s.Known K h) (a : Act i n m s h s' h') :
    ∀ w ∈ s'.queue, ∀ x ∈ w.items, ∀ id ∈ entryUses x.entry, K id := by
  have old : ∀ {items : List Item} {next : Then},
      (∀ x ∈ items, ∀ id ∈ entryUses x.entry, K id) →
      ∀ w ∈ s.queue ++ [⟨items, next⟩], ∀ x ∈ w.items, ∀ id ∈ entryUses x.entry, K id := by
    intro items next h w hw
    rcases List.mem_append.mp hw with hw | hw
    · exact k.queue w hw
    · simp only [List.mem_singleton] at hw; subst hw; exact h
  have pop : ∀ {w : Write} {rest : List Write}, s.queue = w :: rest →
      ∀ w ∈ rest, ∀ x ∈ w.items, ∀ id ∈ entryUses x.entry, K id :=
    fun hq w hw => k.queue w (by simp [hq, hw])
  acts a <;> first
    | exact k.queue
    | exact pop ‹_›
    | skip
  all_goals refine old fun x hx id hid => ?_
  all_goals first
    | (simp only [agent, results, List.mem_singleton] at hx; subst hx; simp [entryUses] at hid
       done)
    | skip

  case spawn =>
    rcases List.mem_cons.mp hx with rfl | hx
    · simp [agent, entryUses] at hid
    · obtain ⟨m, hm, e⟩ := give_uses hx
      exact k.held _ rfl m hm id (e ▸ hid)
  case resumeWrite =>
    rcases resumeItems_uses hx with e | ⟨m, hm, e⟩
    · simp [e] at hid
    · exact k.resume _ ‹_› m hm id (e ▸ hid)
  case writeLast hc =>
    obtain ⟨m, hm, h⟩ := checked_uses hc x hx id hid
    exact k.held _ rfl m hm id h
  case report =>
    rcases reportItems_uses hx with e | ⟨m, hm, e⟩
    · simp [e] at hid
    · exact k.interrupt _ ‹_› m hm id (e ▸ hid)
  case answerOpen => rw [answers_uses hx] at hid; simp at hid
  all_goals
    rcases List.mem_append.mp hx with hx | hx
    · split at hx <;> first
        | (simp at hx; done)
        | (rw [answers_uses hx] at hid; simp at hid)
    · simp only [agent, List.mem_singleton] at hx; subst hx; simp [entryUses] at hid

theorem Known.act_calls (k : s.Known K h) (a : Act i n m s h s' h') : ∀ c ∈ s'.calls, K c.id := by
  acts a <;> first
    | exact k.calls
    | (intro c hc; simp at hc; done)
    | skip
  all_goals have hk := k.calls
  case startOne ho _ _ =>
    intro c hc
    rcases List.mem_append.mp hc with hc | hc
    · exact hk c hc
    · simp only [List.mem_singleton] at hc; subst hc; exact k.opened _ (by simp [ho])
  all_goals grind [lessWrite]

theorem Known.act_rest (k : s.Known K h) (a : Act i n m s h s' h') (hi : ∀ id ∈ i.uses, K id) :
    (∀ p ∈ s'.pending, ∀ m ∈ p.held.messages, ∀ id ∈ m.uses, K id) ∧
    (∀ x, h' = some x → ∀ m ∈ x.messages, ∀ id ∈ m.uses, K id) ∧
    (∀ r, s'.resume = some r → ∀ m ∈ r.seed, ∀ id ∈ m.uses, K id) ∧
    (∀ x, s'.interrupt = some x → ∀ m, x.note = some m → ∀ id ∈ m.uses, K id) ∧
    ∀ x ∈ s'.marks, ∀ m, x.interrupt.note = some m → ∀ id ∈ m.uses, K id := by
  refine ⟨?_, ?_, ?_, ?_, ?_⟩
  · acts a <;> first
      | exact k.pending
      | (intro p hp; simp at hp; done)
      | skip
    all_goals have hk := k.pending
    case returned =>
      intro p hp
      obtain ⟨q, hq, -, rfl⟩ := mem_dropAll hp
      exact hk q hq
    case dropWaiting =>
      intro p hp
      obtain ⟨q, hq, rfl⟩ := List.mem_map.mp (List.mem_filter.mp hp).1
      have : ∀ op, (q.drop op).held.messages = q.held.messages := by
        intro op; unfold Pending.drop; split <;> rfl
      rw [this]
      exact hk q hq
    all_goals grind [Pending.held, Input.uses, mem_usesOf]
  · acts a <;> first
      | exact k.held
      | (intro p hp; simp at hp; done)
      | skip
    all_goals have hk := k.pending
    all_goals grind [Input.uses, mem_usesOf]
  · acts a <;> first
      | exact k.resume
      | (intro p hp; simp at hp; done)
      | skip
    all_goals have hk := k.resume
    all_goals have hh := k.held
    all_goals grind [planResume_known]
  · acts a <;> first
      | exact k.interrupt
      | (intro p hp; simp at hp; done)
      | skip
    all_goals have hk := k.marks
    all_goals have hh := k.held
    all_goals grind
  · acts a <;> first
      | exact k.marks
      | (intro p hp; simp at hp; done)
      | skip
    all_goals have hk := k.marks
    all_goals have hh := k.held
    all_goals grind

theorem Known.act (k : s.Known K h) (a : Act i n m s h s' h') (hi : ∀ id ∈ i.uses, K id) :
    s'.Known K h' := by
  obtain ⟨h1, h2, h3, h4, h5⟩ := k.act_rest a hi
  exact ⟨k.act_opened a hi, k.act_after a, k.act_queue a, h1, h2, h3, h4, h5, k.act_calls a⟩

theorem Known.acts (k : s.Known K h) (a : Acts i n m s h s' h') (hi : ∀ id ∈ i.uses, K id) :
    s'.Known K h' := by
  induction a with
  | refl => exact k
  | snoc _ a ih => exact (ih k).act a hi
  | weaken _ _ _ ih => exact ih k

theorem Known.arrive (k : s.Known K none) (hi : ∀ id ∈ i.uses, K id) :
    (s.arrive i).Known K i.held where
  opened := k.opened
  after := k.after
  queue := k.queue
  pending := k.pending
  held := by
    intro x hx m hm id hid
    refine hi id ?_
    cases i with
    | resume op journal seed =>
      simp only [Input.held, Option.some.injEq] at hx; subst hx
      exact List.mem_append_right _ (mem_usesOf.mpr ⟨m, hm, hid⟩)
    | begin op request =>
      cases request <;> simp only [Input.held, Pending.held, Option.some.injEq] at hx <;>
        subst hx <;> simp_all [Input.uses]
      all_goals exact ⟨m, hm, hid⟩
    | interrupt op note =>
      cases note <;> simp only [Input.held, Option.some.injEq] at hx <;> subst hx <;>
        simp_all [Input.uses]
    | interruptDelivery op delivery note =>
      cases note <;> simp only [Input.held, Option.some.injEq] at hx <;> subst hx <;>
        simp_all [Input.uses]
    | _ =>
      simp only [Input.held, Option.some.injEq, reduceCtorEq] at hx <;> subst hx <;>
        simp_all [Input.uses]
      try exact ⟨m, hm, hid⟩
  resume := k.resume
  interrupt := k.interrupt
  marks := k.marks
  calls := k.calls

theorem Known.step (k : s.Known K none) (g : Good s) (c : i.Counted) (hi : ∀ id ∈ i.uses, K id) :
    (s.step i).Known K none := by
  rcases step_eq s i with ⟨-, h⟩ | ⟨hs, h⟩ <;> rw [h]
  · exact ⟨k.opened, k.after, k.queue, k.pending, k.held, k.resume, k.interrupt, k.marks, k.calls⟩
  · have ka := k.arrive hi
    have kt : ((s.arrive i).take i).Known K none := by
      rcases g.walk hs with
        ⟨-, a⟩ | ⟨u, h, n, m, a, -, -, -, b⟩
      · exact ka.acts a hi
      · exact (ka.act a hi).acts b hi
    exact kt.acts (walk_settle (g.take c hs)) (by simp [Input.uses])

end State
end Machine
