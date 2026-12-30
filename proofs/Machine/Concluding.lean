import Machine.Reasoning

/-!
# Every reply names what decided it
-/

namespace Machine

open History

theorem brought_more {log : List Event} {t : Nat} {j : Input} (h : brought log t = some j)
    (es : List Event) : brought (log ++ es) t = some j := by
  rw [brought_append, h]; rfl

theorem NoBegin.more {log : List Event} {t : Nat} (k : NoBegin (brought log) t)
    (es : List Event) : NoBegin (brought (log ++ es)) t :=
  k.imp fun _ h => ⟨brought_more h.1 es, h.2⟩

namespace State

variable {i : Input} {n m : Nat} {s s' u : State} {h h' : Option Held}

theorem AskedFor.more {log : List Event} {t : Nat} {P Q : Request → Prop}
    (k : AskedFor (brought log) t P) (es : List Event) (f : ∀ q, P q → Q q) :
    AskedFor (brought (log ++ es)) t Q :=
  k.imp fun q h => ⟨brought_more h.1 es, f q h.2⟩

/-- What passes without an action, and answers no operation, decides nothing. -/
theorem Decides.extend (k : Decides .deliver s none) {es : List Event} (hl : u.log = s.log ++ es)
    (mute : ∀ e ∈ es, e.isMute = true)
    (hr : ∀ t r, .effect (.reply t r) ∈ es → NoBegin (brought s.log) t)
    (queue : u.queue = s.queue) (writing : u.writing = s.writing)
    (dropped : u.dropped = s.dropped) (telling : u.telling = s.telling)
    (failed : u.failed = s.failed) (phase : u.phase = s.phase) (history : u.history = s.history)
    (calls : s.calls = [] → u.calls = [])
    (dispatch : ∀ t max, u.op = .dispatch t max → s.op = .dispatch t max)
    (op : ∀ t, u.op.ticket = some t → u.op ≠ .writing t →
      s.op.ticket = some t ∧ s.op ≠ .writing t)
    (samples : ∀ x ∈ u.samples, ∃ y ∈ s.samples, y.op = x.op)
    (fallen : Failed u.log → i.fails = true ∨ Failed s.log)
    (ended : ∀ t, i.ends t → u.Chains t ∨ (∃ x, h = some x ∧ x.op = t) → ChainEnded u.log t)
    (held : ∀ x, h = some x → NoBegin (brought u.log) x.op ∨ (∃ q, i = .begin x.op q)) :
    Decides i u h := by
  have said : ∀ {v t r}, u.Says v t r → s.Says v t r := by
    unfold Says; rw [dropped, telling]; exact fun h => h
  have thens : u.thens = s.thens := by simp only [State.thens, queue, writing]
  refine ⟨by rw [writing, history]; exact k.still, fun t max h1 h2 => ?_, fun h => ?_, ?_,
    fun t h1 h2 h3 => ?_, fun x hx => ?_, ended,
    fun x hx => (held x hx).imp id .inl, queue ▸ k.last, fun t ht => ?_, fun v hv t r hs => ?_,
    fun v hv t r hs => ?_, fun past t r rest hs => ?_⟩
  · rw [hl, history]
    exact (k.found t max (dispatch t max h1) (dropped ▸ h2)).imp
      (fun ⟨c, h⟩ => ⟨c, List.mem_append_left _ h⟩) fun h => ⟨calls h.1, h.2⟩
  · rw [failed, phase]
    exact (fallen h).imp id fun h => (k.fallen h).resolve_left (by simp [Input.fails])
  · rw [failed, writing]; exact k.lost
  · obtain ⟨h1, h2⟩ := op t h1 h2
    rw [hl]; exact (k.op t h1 h2 (dropped ▸ h3)).more es fun _ => id
  · obtain ⟨y, hy, h1⟩ := samples x hx
    rw [hl, ← h1]; exact (k.samples y hy).more es fun _ => id
  · rw [hl]
    exact (k.sampled t (thens ▸ ht)).more es fun _ h => h.append fun _ h => h.elim
  · rw [hl]
    exact (k.queue v (queue ▸ hv) t r (said hs)).imp (·.more es) fun h => h.more es fun _ h =>
      h.append fun _ h => h.append fun e he => Event.isMute.mute (mute e he) t
  · rw [hl]
    exact (k.writing v (writing ▸ hv) t r (said hs)).imp (·.more es) fun h => h.more es fun _ h =>
      h.append fun _ h => h.append fun e he => Event.isMute.mute (mute e he) t
  · rw [hl] at hs
    rcases split_append hs with ⟨more, h1, -⟩ | ⟨mid, rfl, h1⟩
    · exact k.log past t r more h1
    · exact .inl ((hr t r (h1 ▸ by simp)).more mid)

theorem failed_snoc {log : List Event} {i : Input} (h : Failed (log ++ [.input i])) :
    i.fails = true ∨ Failed log := by
  obtain ⟨es, how, h1, h2⟩ := h
  by_cases hi : ∃ d, i = .written d
  · obtain ⟨d, rfl⟩ := hi
    rcases answered_input.mp h1 with h1 | ⟨rfl, -⟩
    · exact .inr ⟨es, how, h1, h2⟩
    · cases d <;> first | exact absurd rfl h2 | exact .inl rfl
  · exact .inr ⟨es, how, (answered_other fun d h => hi ⟨d, by simpa using h⟩).mp h1, h2⟩

theorem Decides.arrive (k : Decides .deliver s none) (o : Outside s) (c : Chained s)
    (hs : ¬ s.Stale i) : Decides i (s.arrive i) i.held := by
  refine k.extend (es := [.input i]) rfl (by simp [Event.isMute]) (by simp) rfl rfl rfl rfl rfl rfl
    rfl id (fun _ _ h => h) (fun t h1 h2 => ⟨h1, h2⟩) (fun x hx => ⟨x, hx, rfl⟩) failed_snoc
    (fun t ht hc => ?_) fun x hx => ?_
  · rcases hc with hc | ⟨x, hx, -⟩
    · exact ⟨s.log, i, [], rfl, by simp, c.chains t hc, ht⟩
    · cases i <;> first | exact ht.elim | cases hx
  · have own := (o.placed.arrive o.ledger.posted hs).own
    cases i <;> cases hx <;> first
      | exact .inr ⟨_, rfl⟩
      | exact .inl ⟨_, own _ rfl, by simp⟩

theorem Decides.turn (k : Decides i s none)
    (hf : Failed s.log → s.failed = true ∨ s.phase = .over) : Decides .deliver s none :=
  { k with
    fallen := fun h => .inr (hf h)
    ended := fun _ h => h.elim
    held := by simp }

theorem Turns.act (tu : Turns s h) (sr : SamplesRan s) (w : Within i s h) (w' : Within i s' h')
    (hg : i.goesOn = true) (a : Act i n m s h s' h') : Turns s' h' := by
  rcases a.carries w w'.ledger.answers (Input.reports_drops (Input.goesOn_reports hg))
    (by rintro op r rfl; cases hg) with v | ⟨p, v, -⟩
  · exact tu.move v (w.fits w').dated (w.fits w').one
  · exact tu.turn v a.ticket w.sound w.placed w.ledger.answers (fun _ => sr) w.apart

/-- What holds from one action to the next. While operations may begin, more is known. -/
structure Weighs (i : Input) (s : State) (h : Option Held) : Prop where
  logged : i ≠ .deliver → ∃ past rest, s.log = past ++ .input i :: rest ∧ ∀ e ∈ rest, e.isEffect
  goes : i.goesOn = true → SamplesRan s ∧ Turns s h ∧ Tracked s h
  decides : Decides i s h

theorem Weighs.act (k : Weighs i s h) (w : Within i s h) (w' : Within i s' h')
    (a : Act i n m s h s' h') : Weighs i s' h' := by
  have hn : i.goesOn = true → i.endsCall = false := fun h => by
    cases i <;> simp [Input.goesOn, Input.endsCall] at h ⊢
  have go : i.goesOn = true → SamplesRan s' ∧ Turns s' h' ∧ Tracked s' h' := fun hg => by
    obtain ⟨sr, tu, tr⟩ := k.goes hg
    exact ⟨sr.act w.placed (fun op h => (Input.ends_begins h hg).elim) a, tu.act sr w w' hg a,
      tr.act w.sound w.queued (fun h => by
        obtain ⟨_, _, h, -⟩ := k.logged h; rw [h]; simp) (hn hg) a⟩
  refine ⟨fun h => ?_, go, k.decides.act w w' (fun hg => ?_) k.logged a⟩
  · obtain ⟨es, hl, he⟩ := a.returns
    obtain ⟨past, rest, h1, h2⟩ := k.logged h
    exact ⟨past, rest ++ es, by rw [hl, h1]; simp, fun e hm =>
      (List.mem_append.mp hm).elim (h2 e) (he e)⟩
  · exact ⟨(k.goes hg).2.1, (k.goes hg).2.2, (go hg).2.1⟩

/-- What holds between two steps. -/
structure Concluding (s : State) : Prop where
  turning : Turning s
  tracked : Tracked s none
  chained : Chained s
  decides : Decides .deliver s none

theorem Concluding.new (keepParked : Bool) : Concluding (.new keepParked) := by
  refine ⟨.new _, .new _, .new _, ?_⟩
  constructor <;> simp [State.new, State.thens, Op.ticket, Input.ends]
  rintro ⟨es, how, ⟨past, rest, h, -⟩, -⟩
  simp at h

theorem Decides.meet (k : Decides .deliver s none) (o : Outside s) (hs : ¬ s.Stale i)
    (hi : i.isInterrupt = true) (a : Met i (s.arrive i) u) : Decides .deliver u none := by
  have own := (o.placed.arrive o.ledger.posted hs).own
  have hf : i.fails = false := by cases i <;> first | rfl | cases hi
  have ka : Decides .deliver (s.arrive i) none := by
    refine k.extend (es := [.input i]) rfl (by simp [Event.isMute]) (by simp) rfl rfl rfl rfl rfl
      rfl rfl id (fun _ _ h => h) (fun t h1 h2 => ⟨h1, h2⟩) (fun x hx => ⟨x, hx, rfl⟩)
      (fun h => .inr ?_) (fun t ht => ht.elim) (by simp)
    exact (failed_snoc h).resolve_left (by simp [hf])
  have back : ∀ {es : List Event}, (∀ e ∈ es, e.isEffect) → Failed ((s.arrive i).log ++ es) →
      Input.deliver.fails = true ∨ Failed (s.arrive i).log := fun he h =>
    .inr ((failed_effects he).mp h)
  cases a with
  | @told op r ht hr =>
    refine ka.extend (es := [.effect (.reply op r)]) rfl (by simp [Event.isMute]) ?_ rfl rfl rfl
      rfl rfl rfl rfl id (fun _ _ h => h) (fun t h1 h2 => ⟨h1, h2⟩) (fun x hx => ⟨x, hx, rfl⟩)
      (back (by simp [Event.isEffect])) (fun t ht => ht.elim) (by simp)
    intro t r' h
    obtain ⟨rfl, rfl⟩ : t = op ∧ r' = r := by simpa using h
    exact ⟨i, own t ht, by rintro q rfl; cases hi⟩
  | noted =>
    exact ka.extend (es := []) (by simp) (by simp) (by simp) rfl rfl rfl rfl rfl rfl
      rfl id (fun _ _ h => h) (fun t h1 h2 => ⟨h1, h2⟩) (fun x hx => ⟨x, hx, rfl⟩) (fun h => .inr h)
      (fun t ht => ht.elim) (by simp)
  | accepted =>
    simp only [abort, abortSamples, abortOp, abortCalls_eq, sayAll, List.append_assoc]
    refine ka.extend rfl ?_ ?_ rfl rfl rfl rfl rfl rfl rfl ?_ ?_ ?_ ?_ (back ?_)
      (fun t ht => ht.elim) (by simp)
    · grind [Event.isMute]
    · grind
    · intro h; grind
    · grind
    · grind [Op.ticket]
    · grind
    · grind [Event.isEffect]

theorem Concluding.arrive (k : Concluding s) (hs : ¬ s.Stale i) :
    Weighs i (s.arrive i) i.held := by
  have o := k.turning.outside
  refine ⟨fun _ => ⟨s.log, [], rfl, by simp⟩, fun hg => ?_, k.decides.arrive o k.chained hs⟩
  have hh : i.held = none := by cases i <;> first | rfl | cases hg
  rw [hh]
  exact ⟨fun x hx => (k.turning.samples x hx).append _,
    k.turning.turns.input o.ledger.answers i (Stale.grows hs),
    k.tracked.input i _ (by cases i <;> first | rfl | cases hg) (by simp)⟩

theorem Concluding.take (k : Concluding s) (g : Good s) (c : i.Counted) (hs : ¬ s.Stale i) :
    Weighs .deliver ((s.arrive i).take i) none := by
  have o := k.turning.outside
  refine ⟨by simp, fun _ => ⟨k.turning.samples.take o g c hs, k.turning.take g c hs,
    k.tracked.take g c hs⟩, ?_⟩
  by_cases hi : i.isInterrupt = true
  · exact k.decides.meet o hs hi (take_met _ hi)
  simp only [Bool.not_eq_true] at hi
  exact ((o.take_ind (P := Weighs i) g c hs hi (k.arrive hs) fun w w' _ p a =>
    p.act w w' a).2.decides).turn (o.ordered.take g c hs).disciplined.failed

theorem Concluding.step (k : Concluding s) (g : Good s) (c : i.Counted) :
    Concluding (s.step i) := by
  have o := k.turning.outside
  refine ⟨k.turning.step g c, k.tracked.step g c, k.chained.step o.ledger.answers g c, ?_⟩
  rcases step_eq s i with ⟨⟨op, ht, hop⟩, h⟩ | ⟨hs, h⟩ <;> rw [h]
  · refine k.decides.extend (es := [.input i, .effect (.refused .usedTicket)])
      (by simp [say]) (by simp [Event.isMute]) (by simp) rfl rfl rfl rfl rfl rfl
      rfl id (fun _ _ h => h) (fun t h1 h2 => ⟨h1, h2⟩) (fun x hx => ⟨x, hx, rfl⟩)
      (fun h => .inr ?_) (fun t ht => ht.elim) (by simp)
    have h : Failed ((s.log ++ [.input i]) ++ [.effect (.refused .usedTicket)]) := h
    refine (failed_snoc ((failed_effects (by simp [Event.isEffect])).mp h)).resolve_left ?_
    cases i <;> simp [Input.ticket, Input.fails] at ht ⊢
  · exact (((o.take g c hs).settle_ind (P := Weighs .deliver) (g.take c hs)
      (o.ordered.take g c hs) (k.take g c hs) fun w w' p a => p.act w w' a).2).decides

end State
end Machine
