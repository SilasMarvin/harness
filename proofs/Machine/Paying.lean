import Machine.Concluding
import Machine.Enacts
import Machine.Prompt

/-!
# What each write is for
-/

namespace Machine

open History

theorem JustTook.append {log es : List Event} {i : Input} (k : JustTook log i)
    (h : ∀ e ∈ es, e.isEffect) : JustTook (log ++ es) i := by
  obtain ⟨past, rest, rfl, h1⟩ := k
  exact ⟨past, rest ++ es, by simp, fun e he => (List.mem_append.mp he).elim (h1 e) (h e)⟩

theorem JustDurable.append {log es : List Event} {items : List Item} (k : JustDurable log items)
    (h : ∀ e ∈ es, e.isEffect) : JustDurable (log ++ es) items := by
  obtain ⟨past, rest, rfl, h1, h2⟩ := k
  exact ⟨past, rest ++ es, by simp, fun e he => (List.mem_append.mp he).elim (h1 e) (h e), h2⟩

theorem Enacts.append {log es : List Event} {op : Nat} {items : List Item} {j : Input}
    (k : Enacts log op items j) : Enacts (log ++ es) op items j := by
  cases k with
  | spawn => exact .spawn
  | resume h => exact .resume h
  | push => exact .push
  | checkpoint => exact .checkpoint
  | context h => exact .context (List.mem_append_left _ h)
  | call h1 h => exact .call h1 (List.mem_append_left _ h)
  | sample h => exact .sample (List.mem_append_left _ h)
  | record => exact .record
  | park => exact .park
  | unpark => exact .unpark

/-- What was asked for with the ticket `op` is done after `log`. -/
def Fulfilled (base : List Entry) (log : List Event) (op : Nat) (j : Input) : Prop :=
  (∃ items, JustDurable log items ∧ Enacts log op items j) ∨ Stands base log op j

namespace State

variable {i : Input} {n m : Nat} {s s' u : State} {h h' : Option Held}

/-- Once a write for `next` is durable, `t` is told that it is done. -/
def Owes (s : State) (next : Then) (t : Nat) : Prop :=
  next = .spawned t ∨ next = .resumed t ∨ (∃ l, next = .done t (.ok .completed) l) ∧
    s.dropped = false ∨ next = .sampled t ∨ next = .recorded t ∨ ∃ call, next = .call call (some t)

/-- The ticket `t` brought an input that `items` enact. -/
def _root_.Machine.Pays (log : List Event) (items : List Item) (t : Nat) : Prop :=
  ∃ j, brought log t = some j ∧ Enacts log t items j

theorem _root_.Machine.Pays.append {log es : List Event} {items : List Item} {t : Nat}
    (k : Pays log items t) : Pays (log ++ es) items t :=
  k.imp fun _ h => ⟨brought_more h.1 es, h.2.append⟩

/-- What is known of a ticket in hand that may be told that it is done. -/
structure Handed (i : Input) (log : List Event) (s : State) (x : Held) : Prop where
  started : i = .written .durable → ∃ items, JustDurable log items ∧ Pays log items x.op
  context : ∀ how, i = .contextEnded x.op how → brought log x.op = some (.begin x.op .context)
  /-- The reply in hand is that of a call to the model, and not of a sample. -/
  call : ∀ m text, i = .modelEnded x.op (some m) text → m ∈ x.messages →
    ∃ q, brought log x.op = some (.begin x.op q) ∧ (q = .call ∨ q = .step)
  sample : ∀ m text, i = .modelEnded x.op (some m) text → x.messages = [] →
    brought log x.op = some (.begin x.op .sample)
  calls : i.goesOn = true → x.request = none → s.failed = false → s.stop = none →
    s.interrupt = none → s.op = .none →
      s.history.opened = [] ∧ ∃ max, brought log x.op = some (.begin x.op (.dispatch max))

theorem Handed.append {log es : List Event} {x : Held} (k : Handed i log s x)
    (h : ∀ e ∈ es, e.isEffect) : Handed i (log ++ es) s x where
  started hi := (k.started hi).imp fun _ k => ⟨k.1.append h, k.2.append⟩
  context how hi := brought_more (k.context how hi) es
  call m text hi hm := (k.call m text hi hm).imp fun _ k => ⟨brought_more k.1 es, k.2⟩
  sample m text hi hm := brought_more (k.sample m text hi hm) es
  calls h1 h2 h3 h4 h5 h6 := (k.calls h1 h2 h3 h4 h5 h6).imp id fun ⟨max, k⟩ =>
    ⟨max, brought_more k es⟩

/-- What each operation in progress was asked for with, and what each write is for. -/
structure Paying (i : Input) (s : State) (h : Option Held) : Prop where
  context : ∀ t cut, s.op = .context t cut → brought s.log t = some (.begin t .context)
  call : ∀ t cut, s.op = .call t cut →
    ∃ q, brought s.log t = some (.begin t q) ∧ (q = .call ∨ q = .step)
  dispatch : ∀ t max, s.op = .dispatch t max → s.dropped = false →
    brought s.log t = some (.begin t (.dispatch max))
  samples : ∀ x ∈ s.samples, brought s.log x.op = some (.begin x.op .sample)
  resume : ∀ r, s.resume = some r →
    ∃ journal, brought s.log r.op = some (.resume r.op journal r.seed)
  held : ∀ x, h = some x → s.Handed i s.log x
  queue : ∀ w ∈ s.queue, ∀ t, s.Owes w.next t → Pays s.log w.items t
  writing : ∀ w, s.writing = some w → ∃ items,
    ((∀ d, i ≠ .written d) → inFlight s.log = some items) ∧
    (i = .written .durable → JustDurable s.log items) ∧ ∀ t, s.Owes w.next t → Pays s.log items t

theorem Paying.context_act (k : Paying i s h) (p : Placed (brought s.log) i s h)
    (a : Act i n m s h s' h') : ∀ t cut, s'.op = .context t cut →
      brought s.log t = some (.begin t .context) := by
  have k1 := k.context
  have k2 := fun x hx q hq => (p.asked x hx q hq).1
  clear k p
  generalize brought s.log = b at *
  acts a <;> first | exact k1 | grind

theorem Paying.call_act (k : Paying i s h) (p : Placed (brought s.log) i s h)
    (a : Act i n m s h s' h') : ∀ t cut, s'.op = .call t cut →
      ∃ q, brought s.log t = some (.begin t q) ∧ (q = .call ∨ q = .step) := by
  have k1 := k.call
  have k2 := fun x hx q hq => (p.asked x hx q hq).1
  clear k p
  generalize brought s.log = b at *
  acts a <;> first | exact k1 | grind

theorem Paying.dispatch_act (k : Paying i s h) (p : Placed (brought s.log) i s h)
    (a : Act i n m s h s' h') : ∀ t max, s'.op = .dispatch t max → s'.dropped = false →
      brought s.log t = some (.begin t (.dispatch max)) := by
  have k1 := k.dispatch
  have k2 := fun x hx q hq => (p.asked x hx q hq).1
  clear k p
  generalize brought s.log = b at *
  acts a <;> first | exact k1 | grind

theorem Paying.samples_act (k : Paying i s h) (p : Placed (brought s.log) i s h)
    (a : Act i n m s h s' h') : ∀ x ∈ s'.samples,
      brought s.log x.op = some (.begin x.op .sample) := by
  have k1 := k.samples
  have k2 := fun x hx q hq => (p.asked x hx q hq).1
  have k3 := fun x hx => (k.held x hx).sample
  clear k p
  generalize brought s.log = b at *
  acts a <;> first | exact k1 | grind

theorem Paying.resume_act (k : Paying i s h) (p : Placed (brought s.log) i s h)
    (a : Act i n m s h s' h') : ∀ r, s'.resume = some r →
      ∃ journal, brought s.log r.op = some (.resume r.op journal r.seed) := by
  have k1 := k.resume
  have k2 := p.own
  clear k p
  generalize brought s.log = b at *
  acts a
  case resume x journal _ r hi _ _ _ hr =>
    rintro _ ⟨⟩
    have h1 : r.op = x.op ∧ r.seed = x.messages := by
      unfold planResume at hr
      repeat' split at hr
      all_goals grind
    refine ⟨journal, ?_⟩
    rw [h1.1, h1.2, k2 x.op (by rw [hi]; rfl), hi]
  all_goals first | exact k1 | grind

theorem Paying.held_act (k : Paying i s h) (a : Act i n m s h s' h') :
    ∀ x, h' = some x → s'.Handed i s.log x := by
  have hw := k.writing
  obtain ⟨k1, k2, k3, k4, -, k6, -, -⟩ := k
  acts a
  case started op next hi hn _ hw' =>
    rintro _ ⟨⟩
    obtain ⟨items, -, h1, h2⟩ := hw _ hw'
    have h3 := h2 op (by unfold Owes; rcases hn with rfl | rfl <;> simp)
    subst hi
    exact ⟨fun _ => ⟨items, h1 rfl, h3⟩, by simp, by simp, by simp, by simp [Input.goesOn]⟩
  case dispatched op max hg ho _ hd hn =>
    rintro _ ⟨⟩
    refine ⟨?_, ?_, ?_, ?_, fun _ _ h1 h2 h3 _ => ⟨hn (by simp_all [halted]), max,
      k3 op max ho hd⟩⟩
    all_goals
      intros
      subst i
      simp [Input.goesOn] at hg
  all_goals first
    | exact fun x hx => k6 x hx
    | (intro x hx; cases hx; done)
    | (intro x hx; split at hx <;> cases hx; constructor <;> grind [Input.goesOn])
    | (intro x hx; cases hx; constructor <;> grind [Input.goesOn, Pending.held])
    | (intro x hx; obtain ⟨h1, h2, h3, h4, h5⟩ := k6 x hx
       exact ⟨h1, h2, h3, h4, fun a b c d e f => h5 a b c d e f⟩)

theorem Owes.back (d : s.dropped = true → s'.dropped = false → ∀ t, s'.op ≠ .writing t)
    (w : Sound s') {u : Then} (hu : u ∈ s'.thens) {t : Nat} (k : s'.Owes u t) : s.Owes u t := by
  rcases k with h | h | ⟨⟨l, h⟩, hd⟩ | h
  · exact .inl h
  · exact .inr (.inl h)
  · refine .inr (.inr (.inl ⟨⟨l, h⟩, ?_⟩))
    cases h1 : s.dropped
    · rfl
    · exact absurd (w.done _ _ _ (h ▸ hu)) (d h1 hd t)
  · exact .inr (.inr (.inr h))

theorem _root_.Machine.Act.undrops (a : Act i n m s h s' h') (g : Sound s) :
    s.dropped = true → s'.dropped = false → ∀ t, s'.op ≠ .writing t := by
  have := g.dropped
  acts a <;> grind

theorem Paying.queue_act (k : Paying i s h) (p : Placed (brought s.log) i s h)
    (hi : i ≠ .deliver → .input i ∈ s.log) (a : Act i n m s h s' h') :
    ∀ w ∈ s'.queue, w ∉ s.queue → ∀ t, s'.Owes w.next t → Pays s.log w.items t := by
  have new : ∀ {v : Write}, (∀ t, s'.Owes v.next t → Pays s.log v.items t) →
      ∀ w ∈ s.queue ++ [v], w ∉ s.queue → ∀ t, s'.Owes w.next t → Pays s.log w.items t := by
    intro v hv w hw hn
    obtain rfl := List.mem_singleton.mp ((List.mem_append.mp hw).resolve_left hn)
    exact hv
  have asked := fun x hx q hq => (p.asked x hx q hq).1
  have own := p.own
  have held := k.held
  have resumed := k.resume
  clear k p
  unfold Owes at new ⊢
  acts a
  case spawn x _ hi' _ _ _ =>
    refine new fun t ht => ?_
    obtain rfl : x.op = t := by simpa using ht
    exact ⟨_, own _ (by rw [hi']; rfl), by rw [hi']; exact .spawn⟩
  case resumeWrite r _ hr =>
    refine new fun t ht => ?_
    obtain rfl : r.op = t := by simpa using ht
    obtain ⟨journal, h1⟩ := resumed r hr
    refine ⟨_, h1, .resume (recovered := if r.answer = [] then [] else
      [⟨results r.answer, .recovered⟩]) ?_⟩
    split <;> simp
  case writeLast x _ _ _ _ _ _ _ _ _ _ c =>
    refine new fun t ht => ?_
    obtain rfl : x.op = t := by
      rcases ht with h | h | ⟨⟨_, h⟩, -⟩ | h | h | ⟨_, h⟩ <;> cases h
      rfl
    cases c with
    | push h1 => exact ⟨_, asked _ rfl _ h1, .push⟩
    | checkpoint h1 =>
      rcases h1 with h1 | rfl
      · exact ⟨_, asked _ rfl _ h1, .checkpoint (c := ⟨x.messages, _, _, _⟩)⟩
      · exact ⟨_, (held _ rfl).context _ rfl,
          .context (c := ⟨x.messages, _, _, _⟩) (hi (by simp))⟩
    | reply h1 h2 =>
      obtain ⟨q, h3, h4⟩ := (held _ rfl).call _ _ h1 h2
      exact ⟨_, h3, .call h4 (h1 ▸ hi (by simp [h1]))⟩
  case recordSample x _ _ _ _ _ _ _ _ hm =>
    refine new fun t ht => ?_
    obtain rfl : x.op = t := by simpa using ht
    obtain ⟨-, h1, m, text, h2⟩ := hm
    exact ⟨_, (held _ rfl).sample _ _ h2 h1, .sample (h2 ▸ hi (by simp [h2]))⟩
  case record x hi' _ _ =>
    refine new fun t ht => ?_
    obtain rfl : x.op = t := by simpa using ht
    exact ⟨_, own _ (by rw [hi']; rfl), by rw [hi']; exact .record⟩
  case park x _ _ _ _ _ _ hi' _ _ _ _ _ _ _ _ =>
    refine new fun t ht => ?_
    obtain rfl : x.op = t := by simpa using ht
    exact ⟨_, own _ (by rw [hi']; rfl), by rw [hi']; exact .park⟩
  case unpark x _ _ _ _ _ _ hi' _ _ _ _ _ _ =>
    refine new fun t ht => ?_
    obtain rfl : x.op = t := by simpa using ht
    exact ⟨_, own _ (by rw [hi']; rfl), by rw [hi']; exact .unpark⟩
  case report => exact new fun t ht => by simp at ht
  case callReturned => exact new fun t ht => by simp at ht
  case answerOpen r hr _ _ _ _ _ =>
    refine new fun t ht => ?_
    rcases ht with h | h | ⟨⟨_, h⟩, hd⟩ | h | h | ⟨_, h⟩ <;> cases h
    obtain ⟨_, -, h⟩ := hr.2.2 hd
    cases h
  case finish => exact new fun t ht => by simp at ht
  case finishAgain => exact new fun t ht => by simp at ht
  all_goals first
    | (intro w hw hn; exact absurd hw hn)
    | (intro w hw hn; exact absurd (by simp [*]) hn)

/-- Only what waited at the head of the queue is written, and by itself. -/
theorem _root_.Machine.Act.wrote (a : Act i n m s h s' h') {items : List Item}
    (hl : s'.log = s.log ++ [.effect (.write items)]) :
    i = .deliver ∧ h = none ∧ ∃ v rest, s.queue = v :: rest ∧ v.items = items := by
  acts a
  case write => simp at hl; grind
  all_goals
    simp only [List.append_assoc, List.append_cancel_left_eq, List.self_eq_append_right] at hl
    first
    | (simp at hl; done)
    | (have hm := hl ▸ List.mem_singleton.mpr rfl; grind)

theorem Paying.writing_act (k : Paying i s h) (g : Sound s) (g' : Sound s')
    (a : Act i n m s h s' h') : ∀ w, s'.writing = some w → ∃ items,
      ((∀ d, i ≠ .written d) → inFlight s'.log = some items) ∧
      (i = .written .durable → JustDurable s'.log items) ∧
      ∀ t, s'.Owes w.next t → Pays s'.log items t := by
  intro w hw
  have back := fun {t} => Owes.back (a.undrops g) g' (u := w.next) (t := t) (by simp [thens, hw])
  obtain ⟨es, hl, he⟩ := a.returns
  by_cases h1 : s'.writing = s.writing
  · obtain ⟨⟨es', hl', hq⟩, -⟩ := a.quiet h1
    obtain rfl := List.append_cancel_left (hl.symm.trans hl')
    obtain ⟨items, h2, h3, h4⟩ := k.writing w (h1 ▸ hw)
    refine ⟨items, fun hi => ?_, fun hi => hl ▸ (h3 hi).append he, fun t ht =>
      hl ▸ (h4 t (back ht)).append⟩
    rw [hl, inFlight_aside fun e he => quiet_aside (hq e he)]
    exact h2 hi
  · rcases a.moves h1 g.new_writing with ⟨v, rest, after, -, h2, -, h4, -, -, -, h7, -⟩ |
      ⟨-, h2, -⟩
    · obtain rfl := Option.some.inj (h4.symm.trans hw)
      refine ⟨v.items, fun _ => by rw [h7, inFlight_snoc], fun hi => ?_, fun t ht => ?_⟩
      · subst hi
        obtain ⟨h8, -⟩ := a.wrote h7
        cases h8
      · rw [h7]; exact (k.queue v (by simp [h2]) t (back ht)).append
    · simp [h2] at hw

theorem Paying.act (k : Paying i s h) (g : Sound s) (g' : Sound s')
    (p : Placed (brought s.log) i s h) (hi : i ≠ .deliver → .input i ∈ s.log)
    (a : Act i n m s h s' h') : Paying i s' h' := by
  obtain ⟨es, hl, he⟩ := a.returns
  have hb : brought s'.log = brought s.log := by rw [hl]; exact funext (brought_effects he)
  refine ⟨hb ▸ k.context_act p a, hb ▸ k.call_act p a, hb ▸ k.dispatch_act p a,
    hb ▸ k.samples_act p a, hb ▸ k.resume_act p a, fun x hx => hl ▸ (k.held_act a x hx).append he,
    fun w hw t ht => hl ▸ Pays.append ?_, k.writing_act g g' a⟩
  by_cases hq : w ∈ s.queue
  · exact k.queue w hq t (ht.back (a.undrops g) g' (by
      simp only [thens]; exact List.mem_append_right _ (List.mem_map_of_mem hw)))
  · exact k.queue_act p hi a w hw hq t ht

/-- What an action tells is done was done: it needed nothing, or its write is durable. -/
theorem _root_.Machine.Act.completes (a : Act i n m s h s' h') {es : List Event} {t : Nat}
    (hl : s'.log = s.log ++ es) (hr : .effect (.reply t (.ok .completed)) ∈ es) :
    (∃ x, h = some x ∧ x.op = t ∧ s.May i x (.ok .completed)) ∨
    (i = .written .durable ∧ ∃ w, s.writing = some w ∧ s.Owes w.next t) ∨
    ∃ d c, i = .park t d c.id ∧ c ∈ s.calls ∧ c.parked = true ∧ c.waiting = false ∧
      c.ended = false := by
  unfold Owes
  acts a
  all_goals
    simp only [List.append_assoc, List.append_cancel_left_eq, List.self_eq_append_right] at hl
    subst hl
    first
    | (simp at hr; done)
    | grind

end State
end Machine
