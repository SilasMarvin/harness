import Machine.Parking

/-!
# What is told to be done is done
-/

namespace Machine

open History

/-- What was asked for with each ticket that was told `Completed` was done by then. -/
def Paid (base : List Entry) (log : List Event) : Prop := ∀ past t rest,
  log = past ++ .effect (.reply t (.ok .completed)) :: rest →
    ∃ j, brought past t = some j ∧ Fulfilled base past t j

theorem Paid.append {base : List Entry} {log es : List Event} (k : Paid base log)
    (h : ∀ t, .effect (.reply t (.ok .completed)) ∉ es) : Paid base (log ++ es) := by
  intro past t rest e
  rcases State.split_append e with ⟨more, h1, -⟩ | ⟨mid, -, h1⟩
  · exact k past t more h1
  · exact absurd (h1 ▸ by simp) (h t)

namespace State

variable {i : Input} {n m : Nat} {s s' u : State} {h h' : Option Held}

theorem _root_.Machine.Paid.act {base : List Entry} (k : Paid base s.log)
    (y : Paying i s h) (z : Parking s) (g : Weighs i s h) (w : Within i s h)
    (j : (∀ d, i ≠ .written d) → s.phase ≠ .new → Journaled base s) (a : Act i n m s h s' h') :
    Paid base s'.log := by
  obtain ⟨es, hl, hc⟩ := a.speaks w.placed
  intro past t rest h1
  rw [hl] at h1
  rcases split_append h1 with ⟨more, h2, -⟩ | ⟨mid, rfl, h2⟩
  · exact k past t more h2
  have hr : .effect (.reply t (.ok .completed)) ∈ es := h2 ▸ by simp
  have hc := hc.resolve_right (by
    rintro (⟨_, rfl, -⟩ | ⟨_, _, rfl, -⟩ | ⟨_, _, rfl, -⟩) <;> simp at hr)
  have hm : ∀ e ∈ mid, e.isEffect ∧ e.isMute = true := fun e he =>
    have := hc e (h2 ▸ List.mem_append_left _ he); ⟨this.1, this.2.1⟩
  have he := fun e h => (hm e h).1
  have hb : book (s.log ++ mid) = book s.log := book_quiet fun e he => by
    obtain ⟨h7, h8⟩ := hm e he
    cases e with
    | input => simp [Event.isEffect] at h7
    | effect e => cases e <;> first | rfl | simp [Event.isMute] at h8
  have pays : ∀ {items}, JustDurable s.log items → Pays s.log items t →
      ∃ j, brought (s.log ++ mid) t = some j ∧ Fulfilled base (s.log ++ mid) t j :=
    fun h3 ⟨j, h4, h5⟩ => ⟨j, brought_more h4 mid, .inl ⟨_, h3.append he, h5.append⟩⟩
  have closed : i.goesOn = true → s.phase ≠ .new → s.history.opened = [] →
      openCalls (origin base) (later base ++ Machine.durable (s.log ++ mid)) = [] :=
    fun hg hp ho => by
      unfold Machine.durable
      rw [hb, ← (j (by rintro d rfl; cases hg) hp).history.opened, ho]
  rcases a.completes hl hr with ⟨x, hx, rfl, hx'⟩ | ⟨rfl, v, hv, ho⟩ | ⟨d, c, rfl, hc, h3, h4, h5⟩
  · have hh := y.held x hx
    have asked := fun q hq => brought_more (w.placed.asked x hx q hq).1 mid
    have hp := (hx'.completed rfl).1
    cases hx'.through rfl with
    | started hi =>
      obtain ⟨items, h3, h4⟩ := hh.started hi
      exact pays h3 h4
    | context hi =>
      obtain ⟨past, rest, h3⟩ := g.logged (by simp [hi])
      exact ⟨_, brought_more (hh.context _ hi) mid,
        .inr (.context (JustTook.append ⟨past, rest, hi ▸ h3⟩ he))⟩
    | calls hg hq =>
      rcases hx'.judged (.inl hg) with ⟨-, h3⟩ | ⟨hf, ⟨_, -, h3, -⟩ |
        ⟨-, h3 | ⟨⟨_, h3⟩, -⟩ | ⟨-, h4, h5, h6⟩⟩⟩
      · cases h3
      · cases h3
      · simp [hq] at h3
      · simp [hq] at h3
      · obtain ⟨h7, max, h8⟩ := hh.calls hg hq hf h4 h5 h6
        exact ⟨_, brought_more h8 mid, .inr (.dispatch (closed hg hp h7))⟩
    | dispatch hg hq ho => exact ⟨_, asked _ hq, .inr (.dispatch (closed hg hp ho))⟩
    | push hg hq => exact ⟨_, asked _ hq, .inr .push⟩
  · obtain ⟨items, -, h3, h4⟩ := y.writing v hv
    exact pays (h3 rfl) (h4 t ho)
  · obtain ⟨op, max, ho⟩ := w.sound.calls (List.ne_nil_of_mem hc)
    have hp : s.phase ≠ .new := by
      rcases w.sound.phase_of (by simp [ho]) with h | h <;> simp [h]
    refine ⟨_, brought_more (w.placed.own t rfl) mid, .inr (.park ?_)⟩
    unfold Machine.durable
    rw [hb]
    exact ((j (by simp) hp).history.parked c.id).mp (z c hc h3 h4 h5).1

/-! ### From one step to the next -/

/-- What passes without an action. -/
theorem Paying.extend (k : Paying .deliver s none) {es : List Event} (hl : u.log = s.log ++ es)
    (queue : u.queue = s.queue) (writing : u.writing = s.writing) (resume : u.resume = s.resume)
    (dropped : u.dropped = s.dropped)
    (op : u.op = s.op ∨ (∃ t c d, u.op = .context t c ∧ s.op = .context t d) ∨
      ∃ t c d, u.op = .call t c ∧ s.op = .call t d)
    (samples : ∀ x ∈ u.samples, ∃ y ∈ s.samples, y.op = x.op)
    (flight : ∀ items, inFlight s.log = some items →
      ((∀ d, i ≠ .written d) → inFlight u.log = some items) ∧
        (i = .written .durable → JustDurable u.log items))
    (held : ∀ x, h = some x → Handed i u.log u x) : Paying i u h := by
  have owes : ∀ {v t}, u.Owes v t → s.Owes v t := by unfold Owes; rw [dropped]; exact fun h => h
  refine ⟨fun t cut h1 => ?_, fun t cut h1 => ?_, fun t max h1 h2 => ?_, fun x hx => ?_,
    fun r hr => ?_, held, fun v hv t h1 => ?_, fun v hv => ?_⟩
  · have : ∃ c, s.op = .context t c := by grind
    exact hl ▸ brought_more (k.context t _ this.choose_spec) es
  · have : ∃ c, s.op = .call t c := by grind
    exact hl ▸ (k.call t _ this.choose_spec).imp fun _ h => ⟨brought_more h.1 es, h.2⟩
  · have : s.op = .dispatch t max := by grind
    exact hl ▸ brought_more (k.dispatch t max this (dropped ▸ h2)) es
  · obtain ⟨y, hy, h1⟩ := samples x hx
    exact hl ▸ h1 ▸ brought_more (k.samples y hy) es
  · exact hl ▸ (k.resume r (resume ▸ hr)).imp fun _ h => brought_more h es
  · exact hl ▸ (k.queue v (queue ▸ hv) t (owes h1)).append
  · obtain ⟨items, h1, -, h2⟩ := k.writing v (writing ▸ hv)
    obtain ⟨h3, h4⟩ := flight items (h1 (by simp))
    exact ⟨items, h3, h4, fun t ht => hl ▸ (h2 t (owes ht)).append⟩

theorem Paying.new (keepParked : Bool) : Paying .deliver (.new keepParked) none := by
  constructor <;> simp [State.new]

theorem Paying.arrive (k : Paying .deliver s none) : Paying i (s.arrive i) i.held := by
  refine k.extend (es := [.input i]) rfl rfl rfl rfl rfl (.inl rfl) (fun x hx => ⟨x, hx, rfl⟩)
    (fun items h1 => ⟨fun hi => ?_, ?_⟩) fun x hx => ?_
  · simp only [State.arrive]
    rw [inFlight_aside, h1]
    cases i <;> simp [Event.aside]
    exact absurd rfl (hi _)
  · rintro rfl
    exact ⟨s.log, [], rfl, by simp, h1⟩
  · constructor <;> cases i <;> simp [Input.held, Input.goesOn] at hx ⊢

theorem Paying.meet (k : Paying .deliver s none) (hi : i.isInterrupt = true)
    (a : Met i (s.arrive i) u) : Paying .deliver u none ∧
      ∃ es, u.log = s.log ++ es ∧ ∀ t, .effect (.reply t (.ok .completed)) ∉ es := by
  have hf : ∀ items, inFlight s.log = some items → inFlight (s.arrive i).log = some items :=
    fun items h => by
      simp only [State.arrive]
      rw [inFlight_aside, h]
      cases i <;> simp [Event.aside]; cases hi
  cases a with
  | @told op r ht hr =>
    refine ⟨k.extend (es := [.input i, .effect (.reply op r)]) (by simp [tell, say, State.arrive])
      rfl rfl rfl rfl (.inl rfl) (fun x hx => ⟨x, hx, rfl⟩) (fun items h => ⟨fun _ => ?_, by simp⟩)
      (by simp), _, (by simp [tell, say, State.arrive]; rfl), ?_⟩
    · simp only [tell, say]
      rw [inFlight_aside (by simp [Event.aside])]
      exact hf items h
    · rcases hr with rfl | ⟨_, rfl⟩ | rfl <;> simp [invalid]
  | noted =>
    exact ⟨k.extend (es := [.input i]) rfl rfl rfl rfl rfl (.inl rfl) (fun x hx => ⟨x, hx, rfl⟩)
      (fun items h => ⟨fun _ => hf items h, by simp⟩) (by simp), _, rfl, by simp⟩
  | accepted =>
    simp only [abort, abortSamples, abortOp, abortCalls_eq, sayAll, List.append_assoc]
    refine ⟨k.extend (es := .input i :: _) (by simp [State.arrive]; rfl) rfl rfl rfl rfl ?_ ?_
      (fun items h => ⟨fun _ => ?_, by simp⟩) (by simp), .input i :: _,
        (by simp [State.arrive]; rfl), ?_⟩
    · have ho : (s.arrive i).op = s.op := rfl
      simp only [ho]
      cases s.op <;> simp
    · intro x hx
      obtain ⟨y, hy, rfl⟩ := List.mem_map.mp hx
      exact ⟨y, hy, by split <;> rfl⟩
    · rw [inFlight_aside]
      · exact hf items h
      · grind [Event.aside]
    · grind

theorem Parking.meet (k : Parking s) (a : Met i (s.arrive i) u) : Parking u := by
  have k : Parking (s.arrive i) := k
  cases a with
  | told => exact k
  | noted => exact k
  | accepted =>
    simp only [Parking, abort, abortSamples, abortOp, abortCalls_eq, sayAll] at k ⊢
    grind

end State
end Machine
