import Machine.Stops

/-!
# Which calls run, and where their results come from
-/

namespace Machine

open History

theorem running_append (log : List Event) (e : Event) : running (log ++ [e]) = match e with
    | .effect (.startCall dispatch call) => running log ++ [(dispatch, call)]
    | .input (.callEnded dispatch call _) => (running log).filter (· ≠ (dispatch, call))
    | _ => running log := by
  simp [running]
  rfl

def Event.isStart : Event → Bool
  | .effect (.startCall _ _) => true
  | _ => false

theorem running_effects {log es : List Event} (h : ∀ e ∈ es, e.isEffect ∧ e.isStart = false) :
    running (log ++ es) = running log := by
  induction es generalizing log with
  | nil => simp
  | cons e es ih =>
    rw [List.append_cons, ih fun x hx => h x (by simp [hx]), running_append]
    have := h e (by simp)
    unfold Event.isEffect Event.isStart at this
    split at this <;> simp_all
    split <;> simp_all

theorem ResultFrom.append {past more : List Event} {call : Nat} {source : Source}
    (r : ResultFrom past call source) : ResultFrom (past ++ more) call source := by
  cases r with
  | returned h k => exact .returned (by rw [h, List.append_assoc]; rfl) k
  | given h k l => exact .given (List.mem_append_left _ h) k l
  | cancelled => exact .cancelled
  | unknown => exact .unknown
  | recovered => exact .recovered

namespace State

variable {i : Input} {n m : Nat} {s s' : State} {h h' : Option Held}

/-- The calls that run, as the state has them. -/
def live (s : State) : List (Nat × Nat) := match s.op with
  | .dispatch op _ => (s.calls.filter (!·.ended)).map fun c => (op, c.id)
  | _ => []

/-- The one action that starts a call. -/
theorem _root_.Machine.Act.calling (a : Act i n m s h s' h') :
    ∃ es, s'.log = s.log ++ es ∧ ((∀ e ∈ es, e.isEffect ∧ e.isStart = false) ∨
      ∃ op max id, s.op = .dispatch op max ∧ id ∈ s.history.opened ∧ id ∉ s.calls.map (·.id) ∧
        es = [.effect (.startCall op id)] ∧ s'.live = s.live ++ [(op, id)] ∧
        s'.writing = s.writing) := by
  acts a
  case startOne ho _ hl hn _ =>
    exact ⟨_, rfl, .inr ⟨_, _, _, ho, by simp [hl], hn, rfl, by simp [State.live, ho], trivial⟩⟩
  all_goals first
    | exact ⟨[], (List.append_nil _).symm, .inl (by simp)⟩
    | (refine ⟨_, by (try simp only [List.append_assoc]); rfl, .inl ?_⟩
       simp [Event.isEffect, Event.isStart]; done)
    | (refine ⟨_, by (try simp only [List.append_assoc]); rfl, .inl ?_⟩
       grind [Event.isEffect, Event.isStart])

/-- The input with the messages of `h` is in the log. -/
def Brought (s : State) (h : Held) : Prop :=
  ∀ m ∈ h.messages, ∃ i, .input i ∈ s.log ∧ i.Brings h.op m

/-- Where what waits came from. -/
structure Sourced (s : State) (h : Option Held) : Prop where
  held : ∀ x, h = some x → s.Brought x
  pending : ∀ p ∈ s.pending, s.Brought p.held
  seed : ∀ r, s.resume = some r → s.Brought ⟨r.op, r.seed, none, none⟩
  results : ∀ w ∈ s.queue, ∀ x ∈ w.items, ∀ call, x.entry.answers call →
    ResultFrom s.log call x.source

theorem Brought.append {t : State} {x : Held} (b : s.Brought x) {es : List Event}
    (h : t.log = s.log ++ es) : t.Brought x := fun m hm =>
  (b m hm).imp fun _ k => ⟨by rw [h]; exact List.mem_append_left _ k.1, k.2⟩

theorem brought_drop {p : Pending} {op : Nat} (h : s.Brought p.held) :
    s.Brought (p.drop op).held := by
  unfold Pending.drop
  split <;> exact h

theorem note_results {msg : Msg} (h : checkNote (some msg) = .ok ()) : msg.results = [] := by
  simp only [checkNote] at h
  split at h
  · simp at h
  · rename_i hr
    simp only [ne_eq, Decidable.not_not] at hr
    simp only [St.append, hr] at h
    grind

/-- What the kernel answers itself, or was given. -/
theorem sourced_checked {x : Held} {items : List Item} {landed : Bool}
    (c : Checked i s x items landed) (b : s.Brought x) : ∀ y ∈ items, ∀ call,
      y.entry.answers call → ResultFrom s.log call y.source := by
  have given : ∀ m ∈ x.messages, ∀ call ∈ m.results, ResultFrom s.log call (.given x.op) :=
    fun m hm call hc => (b m hm).elim fun _ k => .given k.1 k.2 hc
  cases c with
  | push =>
    intro y hy call hc
    obtain ⟨m, hm, rfl⟩ := List.mem_map.mp hy
    exact given m hm call hc
  | checkpoint => intro y hy call hc; cases List.mem_singleton.mp hy; exact hc.elim
  | reply _ hm => intro y hy call hc; cases List.mem_singleton.mp hy; exact given _ hm call hc

theorem sourced_give {x : Held} (b : s.Brought x) : ∀ y ∈ give x.op x.messages, ∀ call,
    y.entry.answers call → ResultFrom s.log call y.source := by
  intro y hy call hc
  obtain ⟨m, hm, rfl⟩ := List.mem_map.mp hy
  exact (b m hm).elim fun _ k => .given k.1 k.2 hc

theorem sourced_resume {r : Resume} (b : s.Brought ⟨r.op, r.seed, none, none⟩) :
    ∀ y ∈ resumeItems r, ∀ call,
    y.entry.answers call → ResultFrom s.log call y.source := by
  intro y hy call hc
  simp only [resumeItems, List.mem_append, List.mem_cons] at hy
  rcases hy with (rfl | hy) | hy
  · exact hc.elim
  · split at hy
    · simp at hy
    · cases List.mem_singleton.mp hy; exact .recovered
  · exact sourced_give b y hy call hc

theorem sourced_answers : ∀ y ∈ s.answers, ∀ call,
    y.entry.answers call → ResultFrom s.log call y.source := by
  intro y hy call _
  obtain ⟨c, -, rfl⟩ := List.mem_map.mp hy
  simp only [answerSource]
  split
  · exact .unknown
  · exact .cancelled

theorem sourced_report {x : Interrupt} (hn : checkNote x.note = .ok ()) (op : Nat) (text : Bool) :
    ∀ y ∈ s.reportItems x op text, ∀ call, y.entry.answers call →
      ResultFrom s.log call y.source := by
  intro y hy call hc
  simp only [reportItems, List.mem_append] at hy
  rcases hy with ((hy | hy) | hy) | hy
  · split at hy
    · cases List.mem_singleton.mp hy; simp [Entry.answers] at hc
    · simp at hy
  · obtain ⟨c, -, rfl⟩ := List.mem_map.mp hy; exact .cancelled
  · split at hy
    · rename_i m hm
      cases List.mem_singleton.mp hy
      rw [hm] at hn
      simp [Entry.answers, note_results hn] at hc
    · simp at hy
  · cases List.mem_singleton.mp hy; exact hc.elim

theorem planned {op : Nat} {journal : List Entry} {seed : List Msg} {x : St × Resume}
    (h : s.planResume op journal seed = .ok x) : x.2.op = op ∧ x.2.seed = seed := by
  unfold planResume at h
  repeat' split at h
  all_goals grind

/-- A call that ends is dealt with by itself. -/
def _root_.Machine.Input.endsCall : Input → Bool
  | .callEnded _ _ _ => true
  | _ => false

theorem Sourced.act (k : Sourced s h) (q : Queued s) (hi : i ≠ .deliver → .input i ∈ s.log)
    (he : i.endsCall = false) (a : Act i n m s h s' h') : Sourced s' h' := by
  obtain ⟨es, hl, -⟩ := a.returns
  have up : ∀ x, s.Brought x → s'.Brought x := fun x b => b.append hl
  have empty : ∀ op, s'.Brought ⟨op, [], none, none⟩ := by simp [Brought]
  have h1 : ∀ x, h = some x → s'.Brought x := fun x hx => up x (k.held x hx)
  have h2 : ∀ p ∈ s.pending, s'.Brought p.held := fun p hp => up _ (k.pending p hp)
  have h3 : ∀ r, s.resume = some r → s'.Brought ⟨r.op, r.seed, none, none⟩ :=
    fun r hr => up _ (k.seed r hr)
  refine ⟨?_, ?_, ?_, ?_⟩
  · clear h3
    have ends : ∀ op cut messages, s.op = .context op cut ∨ s.op = .call op cut →
        (∀ m ∈ messages, (∃ ms, i = .contextEnded op (.replace ms) ∧ m ∈ ms) ∨
          ∃ text, i = .modelEnded op (some m) text) → s'.Brought ⟨op, messages, none, none⟩ := by
      intro op cut messages _ hm
      refine up _ fun m h => ?_
      rcases hm m h with ⟨ms, rfl, h⟩ | ⟨text, rfl⟩
      · exact ⟨_, hi (by simp), .context h⟩
      · exact ⟨_, hi (by simp), .reply⟩
    have samples : ∀ op messages, (∀ m ∈ messages, ∃ text, i = .modelEnded op (some m) text) →
        ∀ by_, s'.Brought ⟨op, messages, none, by_⟩ := by
      intro op messages hm by_
      refine up _ fun m h => ?_
      obtain ⟨text, rfl⟩ := hm m h
      exact ⟨_, hi (by simp), .reply⟩
    clear up
    cases a
    case chainEnded => intro x hx; cases hx; exact ends _ _ _ ‹_› ‹_›
    case takeSample => intro x hx; cases hx; exact samples _ _ ‹_› _
    case next => intro x hx; cases hx; exact h2 _ (by simp [*])
    case dropWaiting => intro x hx; split at hx <;> cases hx; exact empty _
    all_goals first
      | exact h1
      | (intro x hx; cases hx; done)
      | (intro x hx; cases hx; exact empty _)
  · clear h1 h3
    have h1 : ∀ x, h = some x → s'.Brought x := fun x hx => up x (k.held x hx)
    have h4 : ∀ p ∈ s.pending, ∀ op, s'.Brought (p.drop op).held := fun p hp op =>
      brought_drop (h2 p hp)
    clear up
    acts a
    case ask => simpa [or_imp, forall_and] using ⟨h2, h1 _ rfl⟩
    case returned =>
      intro p hp
      obtain ⟨q, hq, -, rfl⟩ := mem_dropAll hp
      exact h2 q hq
    case dropWaiting op _ _ _ =>
      intro p hp
      obtain ⟨p, hp', rfl⟩ := List.mem_map.mp (List.mem_filter.mp hp).1
      exact h4 p hp' op
    all_goals first
      | exact h2
      | (intro p hp; exact absurd hp (by simp))
      | (intro p hp; exact h2 p (by simp [*]))
  · clear h1 h2
    have h4 : ∀ op journal seed, i = .resume op journal seed →
        s'.Brought ⟨op, seed, none, none⟩ := by
      rintro op journal seed rfl
      exact up _ fun m h => ⟨_, hi (by simp), .resume h⟩
    clear up
    acts a
    case resume hi _ _ _ hp =>
      intro r hr; cases hr
      obtain ⟨h5, h6⟩ := planned hp
      simp only at h5 h6
      rw [h5, h6]
      exact h4 _ _ _ hi
    case recovered r _ hr => intro r' hr'; cases hr'; exact h3 r hr
    all_goals first
      | exact h3
      | (intro r hr; exact absurd hr (by simp))
  · clear h2
    have old : ∀ w ∈ s.queue, ∀ x ∈ w.items, ∀ call, x.entry.answers call →
        ResultFrom s'.log call x.source := fun w hw x hx call hc =>
      hl ▸ (k.results w hw x hx call hc).append
    have snoc : ∀ w : Write, (∀ x ∈ w.items, ∀ call, x.entry.answers call →
        ResultFrom s.log call x.source) → ∀ v ∈ s.queue ++ [w], ∀ x ∈ v.items, ∀ call,
          x.entry.answers call → ResultFrom s'.log call x.source := by
      intro w hw v hv
      rcases List.mem_append.mp hv with hv | hv
      · exact old v hv
      · cases List.mem_singleton.mp hv
        exact fun x hx call hc => hl ▸ (hw x hx call hc).append
    have last : ∀ cause, ∀ x ∈ (if s.failed then [] else s.answers) ++ [agent (.finished cause)],
        ∀ call, x.entry.answers call → ResultFrom s.log call x.source := by
      intro cause x hx call hc
      rcases List.mem_append.mp hx with hx | hx
      · split at hx
        · simp at hx
        · exact sourced_answers x hx call hc
      · cases List.mem_singleton.mp hx; exact hc.elim
    have noted := q.noted
    have brought := k.held
    have seeded := k.seed
    clear h1 h3 empty up hi hl k
    acts a
    case callEnded hi _ _ _ _ _ => simp [hi, Input.endsCall] at he
    case callReturned hi _ _ _ _ _ _ => simp [hi, Input.endsCall] at he
    case spawn =>
      refine snoc _ fun x hx call hc => ?_
      rcases List.mem_cons.mp hx with rfl | hx
      · exact hc.elim
      · exact sourced_give (brought _ rfl) x hx call hc
    case resumeWrite => exact snoc _ (sourced_resume (seeded _ ‹_›))
    case writeLast c => exact snoc _ (sourced_checked c (brought _ rfl))
    case report hi _ => exact snoc _ (sourced_report (noted _ hi) _ _)
    case finish => exact snoc _ (last _)
    case finishAgain => exact snoc _ (last _)
    case answerOpen => exact snoc _ sourced_answers
    all_goals first
      | exact old
      | (refine snoc _ fun x hx call hc => ?_
         cases List.mem_singleton.mp hx; exact hc.elim)
      | (intro w hw; exact old w (by grind))

/-- What a run of calls says of the log. -/
structure Tracked (s : State) (h : Option Held) : Prop where
  sourced : Sourced s h
  live : running s.log = s.live
  /-- No result waits to be written for a call that runs. -/
  ended : ∀ w ∈ s.queue, ∀ x ∈ w.items, ∀ c ∈ s.calls, x.entry.answers c.id → c.ended = true
  writes : EachWrite (fun past items => ∀ x ∈ items, ∀ call, x.entry.answers call →
    ResultFrom past call x.source ∧ ∀ dispatch, (dispatch, call) ∉ running past) s.log
  starts : ∀ past dispatch call rest,
    s.log = past ++ .effect (.startCall dispatch call) :: rest →
      ∀ other, (other, call) ∉ running past

theorem live_none (h : s.calls = []) : s.live = [] := by
  unfold live; split <;> simp [h]

theorem mem_live {d id : Nat} (h : (d, id) ∈ s.live) :
    ∃ c ∈ s.calls, c.id = id ∧ c.ended = false := by
  unfold live at h
  split at h
  · simp only [List.mem_map, List.mem_filter, Prod.mk.injEq] at h
    obtain ⟨c, ⟨hc, he⟩, -, hi⟩ := h
    exact ⟨c, hc, hi, by simpa using he⟩
  · simp at h

theorem live_less (calls : List Call) (id op : Nat) :
    ((lessWrite calls id).filter (!·.ended)).map (fun c => (op, c.id)) =
      (calls.filter (!·.ended)).map fun c => (op, c.id) := by
  induction calls with
  | nil => rfl
  | cons c cs ih =>
    simp only [lessWrite, List.map_cons, List.filter_cons] at ih ⊢
    cases he : c.ended <;> by_cases hi : c.id = id <;> simp [he, hi] <;>
      first | simpa using ih | (split <;> simpa [he] using ih)

/-- A write that is lost ends no call. -/
theorem live_unwritten (next : Then) (none : s.op = .none ∨ (∃ x, s.op = .reporting x) ∨
    (∃ op, s.op = .writing op) → s.live = [])
    (h1 : ∀ op r l, next = .done op r l → s.op = .writing op)
    (h2 : ∀ op, next = .reported op → s.op = .reporting op) {t : State}
    (ht : (t.op, t.calls) = ((s.unwritten next).op, (s.unwritten next).calls)) :
    t.live = s.live := by
  simp only [unwritten_eq, Prod.mk.injEq] at ht
  obtain ⟨ho, hc⟩ := ht
  unfold live
  rw [ho, hc]
  cases next with
  | done op r l => exact (none (.inr (.inr ⟨op, h1 op r l rfl⟩))).symm
  | reported op => exact (none (.inr (.inl ⟨_, h2 op rfl⟩))).symm
  | call id op => simp only; split <;> simp only [live_less]
  | _ => rfl

/-- Only the start and the end of a call change which run. -/
theorem _root_.Machine.Act.live (a : Act i n m s h s' h') (k : Sound s)
    (he : i.endsCall = false) :
    s'.live = s.live ∨ ∃ op id, s'.log = s.log ++ [.effect (.startCall op id)] := by
  have none : (∀ op max, s.op ≠ .dispatch op max) → s.live = [] := by
    intro h; unfold State.live; split
    · exact absurd ‹_› (h _ _)
    · rfl
  have h1 := k.done
  have h2 := k.reported
  have h3 := k.idle_writing
  have h4 := k.calls
  acts a
  case startOne => exact .inr ⟨_, _, rfl⟩
  case callEnded hi _ _ _ _ _ => simp [hi, Input.endsCall] at he
  case callReturned hi _ _ _ _ _ _ => simp [hi, Input.endsCall] at he
  all_goals left
  case called => simp only [State.live]; split <;> simp only [live_less]
  case abortCalls =>
    simp only [State.live]
    split
    · rename_i ho
      simp only [ho]
      rw [List.filter_map, List.map_map]; rfl
    · rfl
  case abortOp => simp only [State.live]; cases s.op <;> rfl
  case interrupt => simp only [State.live]; cases s.op <;> rfl
  case markHit => simp only [State.live]; cases s.op <;> rfl
  case returned => simp only [State.live]; cases s.op <;> rfl
  case park => simp [State.live, *]
  case parkAgain => simp [State.live, *]
  case unpark => simp [State.live, *]
  case lost.journal =>
    refine live_unwritten _ ?_ ?_ ?_ (by rw [unwritten_eq]) <;> grind
  case lost.illegal =>
    refine live_unwritten _ ?_ ?_ ?_ (by rw [unwritten_eq]) <;> grind
  case lostQueued =>
    refine live_unwritten _ ?_ ?_ ?_ (by rw [unwritten_eq]) <;> grind
  all_goals first
    | rfl
    | (rw [live_none ‹s.calls = []›]; simp [State.live, *]; done)
    | (have hn : ∀ op max, s.op ≠ .dispatch op max := by grind
       have hc : s.calls = [] := by grind
       rw [none hn]
       exact live_none hc)

/-- No result waits for a call that has not begun. -/
theorem unanswered (k : Sound s) (q : Queued s) {op max id : Nat} (ho : s.op = .dispatch op max)
    (hi : id ∉ s.calls.map (·.id)) : ∀ w ∈ s.queue, ∀ x ∈ w.items, ¬ x.entry.answers id := by
  intro w hw x hx ha
  have ht : w.next ∈ s.thens := by simp only [thens]; grind
  have h1 := k.in_dispatch (k.phase_of (by simp [ho])) (by simp [ho, ending]) _ ht
  have h2 := q.shaped w hw
  have h3 : x.entry ∈ w.entries := List.mem_map.mpr ⟨x, hx, rfl⟩
  cases hn : w.next <;> rw [hn] at h1 h2 ht <;>
    simp only [Then.inDispatch, Bool.false_eq_true] at h1
  case call id' op' =>
    have h4 := k.writesCalled _ _ ht
    rcases h2 with h2 | h2 | h2 <;> rw [h2] at h3 <;> rw [List.mem_singleton.mp h3] at ha
    · exact ha
    · exact ha
    · have : id = id' := by simpa [results, Entry.answers] using ha
      exact hi (this ▸ h4)
  all_goals
    rw [show w.entries = _ from h2, List.mem_singleton] at h3
    rw [h3] at ha
    exact ha

theorem ended_act (k : Sound s) (q : Queued s) (he : i.endsCall = false)
    (e : ∀ w ∈ s.queue, ∀ x ∈ w.items, ∀ c ∈ s.calls, x.entry.answers c.id → c.ended = true)
    (a : Act i n m s h s' h') :
    ∀ w ∈ s'.queue, ∀ x ∈ w.items, ∀ c ∈ s'.calls, x.entry.answers c.id → c.ended = true := by
  have h1 := k.calls
  have h2 : (∀ op max, s.op ≠ .dispatch op max) → s.calls = [] := k.no_calls
  have h3 := @unanswered s k q
  have h5 : s.phase = .new ∨ s.phase = .closing ∨ s.resume.isSome → s.calls = [] := by
    have := k.phase
    rintro (h | h | h)
    · rw [h] at this; exact this.1.calls
    · rw [h] at this; exact this.1.calls
    · rw [(k.recovering h).1] at this; exact this.1.calls
  have none : s.calls = [] → ∀ ws : List Write, ∀ w ∈ ws, ∀ x ∈ w.items, ∀ c ∈ s.calls,
      x.entry.answers c.id → c.ended = true := by intro h; simp [h]
  have snoc : ∀ v : Write, (∀ x ∈ v.items, ∀ id, ¬ x.entry.answers id) → ∀ calls : List Call,
      (∀ c ∈ calls, ∃ d ∈ s.calls, c.id = d.id ∧ c.ended = d.ended) →
      ∀ w ∈ s.queue ++ [v], ∀ x ∈ w.items, ∀ c ∈ calls, x.entry.answers c.id → c.ended = true := by
    intro v hv calls hcs w hw x hx c hc ha
    obtain ⟨d, hd, h6, h7⟩ := hcs c hc
    rcases List.mem_append.mp hw with hw | hw
    · exact h7.trans (e w hw x hx d hd (h6 ▸ ha))
    · cases List.mem_singleton.mp hw; exact (hv x hx _ ha).elim
  have less : ∀ id, ∀ w ∈ s.queue, ∀ x ∈ w.items, ∀ c ∈ lessWrite s.calls id,
      x.entry.answers c.id → c.ended = true := by
    intro id w hw x hx c hc ha
    obtain ⟨d, hd, hc, -⟩ := mem_lessWrite.mp hc
    have h6 : c.id = d.id ∧ c.ended = d.ended := by rw [hc]; split <;> exact ⟨rfl, rfl⟩
    exact h6.2.trans (e w hw x hx d hd (h6.1 ▸ ha))
  acts a
  case callEnded hi _ _ _ _ _ => simp [hi, Input.endsCall] at he
  case callReturned hi _ _ _ _ _ _ => simp [hi, Input.endsCall] at he
  all_goals first
    | exact e
    | (intro w hw; exact e w (by grind))
    | skip
  case spawn => exact none (h5 (by simp [*])) _
  case resumeWrite => exact none (h5 (by simp [*])) _
  case writeLast => exact none (h2 (by simp [*])) _
  case report => exact none (h2 (by simp [*])) _
  case finish => exact none (h2 (by simp [*])) _
  case finishAgain => exact none (h5 (by simp [*])) _
  case answerOpen => exact none ‹_› _
  case called => exact less _
  case startOne ho _ _ hn _ =>
    intro w hw x hx c hc ha
    rcases List.mem_append.mp hc with hc | hc
    · exact e w hw x hx c hc ha
    · cases List.mem_singleton.mp hc; exact (h3 ho hn w hw x hx ha).elim
  case abortCalls =>
    intro w hw x hx c hc ha
    split at hc
    · obtain ⟨d, hd, rfl⟩ := List.mem_map.mp hc
      exact e w hw x hx d hd ha
    · exact e w hw x hx c hc ha
  case recordSample => exact snoc _ (by simp [Entry.answers]) _ fun c hc => ⟨c, hc, rfl, rfl⟩
  case record => exact snoc _ (by simp [Entry.answers]) _ fun c hc => ⟨c, hc, rfl, rfl⟩
  case park hc _ _ _ _ _ =>
    exact snoc _ (by simp [agent, Entry.answers]) _ (by simp [hc, or_imp, forall_and]; grind)
  case parkAgain hc _ _ _ _ _ =>
    exact fun w hw => snoc ⟨[], .finished⟩ (by simp) _ (by simp [hc, or_imp, forall_and]; grind) w
      (List.mem_append_left _ hw)
  case unpark hc _ _ _ _ _ =>
    exact snoc _ (by simp [agent, Entry.answers]) _ (by simp [hc, or_imp, forall_and]; grind)
  all_goals
    intro w hw x hx c hc
    split at hc
    · exact less _ w (by grind) x hx c hc
    · exact e w (by grind) x hx c hc

theorem starts_append {log es : List Event} (h : ∀ e ∈ es, e.isStart = false)
    (k : ∀ past dispatch call rest, log = past ++ .effect (.startCall dispatch call) :: rest →
      ∀ other, (other, call) ∉ running past) :
    ∀ past dispatch call rest,
      log ++ es = past ++ .effect (.startCall dispatch call) :: rest →
        ∀ other, (other, call) ∉ running past := by
  intro past d c rest e
  rcases split_append e with ⟨more, h1, -⟩ | ⟨mid, -, h2⟩
  · exact k past d c more h1
  · have := h _ (h2 ▸ List.mem_append_right _ (List.mem_cons_self ..))
    simp [Event.isStart] at this

theorem Tracked.act (k : Tracked s h) (q : Sound s) (g : Queued s)
    (hi : i ≠ .deliver → .input i ∈ s.log) (he : i.endsCall = false) (a : Act i n m s h s' h') :
    Tracked s' h' := by
  have started : ∀ {op max id}, s.op = .dispatch op max → id ∉ s.calls.map (·.id) →
      ∀ other, (other, id) ∉ running s.log := by
    intro op max id _ hn other hm
    obtain ⟨c, hc, h1, -⟩ := mem_live (k.live ▸ hm)
    exact hn (List.mem_map.mpr ⟨c, hc, h1⟩)
  refine ⟨k.sourced.act g hi he a, ?_, ended_act q g he k.ended a, ?_, ?_⟩
  · obtain ⟨es, hl, h2 | ⟨op, max, id, -, -, -, rfl, h1, -⟩⟩ := a.calling
    · rcases a.live q he with h1 | ⟨op, id, h1⟩
      · rw [hl, running_effects h2, h1, k.live]
      · rw [hl] at h1
        exact absurd (h2 _ (List.append_cancel_left h1 ▸ List.mem_singleton_self _)).2
          (by simp [Event.isStart])
    · rw [hl, running_append, h1, k.live]
  · by_cases hw : s'.writing = s.writing
    · obtain ⟨⟨es, hl, hq⟩, -⟩ := a.quiet hw
      exact hl ▸ k.writes.quiet hq
    · rcases a.moves hw q.new_writing with
        ⟨w, rest, after, -, h2, -, -, -, -, -, h7, -⟩ | ⟨-, -, -, ⟨es, hl, hq⟩, -⟩
      · rw [h7]
        refine k.writes.write fun x hx call hc =>
          ⟨k.sourced.results w (by simp [h2]) x hx call hc, fun d hm => ?_⟩
        obtain ⟨c, hc', rfl, h1⟩ := mem_live (k.live ▸ hm)
        exact absurd (k.ended w (by simp [h2]) x hx c hc' hc) (by simp [h1])
      · exact hl ▸ k.writes.quiet hq
  · obtain ⟨es, hl, h2 | ⟨op, max, id, ho, -, hn, rfl, -⟩⟩ := a.calling
    · exact hl ▸ starts_append (fun e he => (h2 e he).2) k.starts
    · rw [hl]
      intro past d c rest e
      rcases split_append e with ⟨more, h1, -⟩ | ⟨mid, h1, h2⟩
      · exact k.starts past d c more h1
      · cases mid with
        | nil => cases h2; rw [h1, List.append_nil]; exact started ho hn
        | cons x mid => simp at h2

theorem Tracked.input (k : Tracked s none) (i : Input) (ticket : Nat) (he : i.endsCall = false)
    (hh : ∀ x, h = some x →
      Brought { s with log := s.log ++ [.input i], ticket := ticket } x) :
    Tracked { s with log := s.log ++ [.input i], ticket := ticket } h where
  sourced := ⟨hh, fun p hp => (k.sourced.pending p hp).append rfl,
    fun r hr => (k.sourced.seed r hr).append rfl,
    fun w hw x hx call hc => (k.sourced.results w hw x hx call hc).append⟩
  live := by
    simp only [running_append]
    split
    · simp_all
    · rename_i h; cases h; simp [Input.endsCall] at he
    · exact k.live
  ended := k.ended
  writes := k.writes.append (by simp)
  starts := starts_append (by simp [Event.isStart]) k.starts

theorem held_brought (i : Input) (log : List Event) (ticket : Nat) : ∀ x, i.held = some x →
    Brought { s with log := log ++ [.input i], ticket := ticket } x := by
  intro x hx m hm
  refine ⟨i, by simp, ?_⟩
  cases i <;> simp only [Input.held, Option.some.injEq, reduceCtorEq] at hx <;> subst hx
  case begin op request =>
    cases request <;> simp only [Pending.held, List.not_mem_nil] at hm
    · exact .push hm
    · exact .checkpoint hm
  case spawn => exact .spawn hm
  case resume => exact .resume hm
  case interrupt note => cases Option.mem_toList.mp hm; exact .note
  case interruptDelivery note => cases Option.mem_toList.mp hm; exact .noteOf
  all_goals simp at hm

theorem splitCall_none {p : Call → Bool} {calls : List Call} (h : splitCall p calls = none) :
    ∀ c ∈ calls, p c = false := by
  induction calls with
  | nil => simp
  | cons c cs ih =>
    unfold splitCall at h
    split at h
    · simp at h
    · rename_i hc
      simp only [Option.map_eq_none_iff] at h
      simpa [hc] using ih h

/-- A call among those of the dispatch, no longer running. -/
theorem live_end {before after : List Call} {call call' : Call} {f : Call → Bool} (op : Nat)
    (hd : ((before ++ call :: after).map (·.id)).Nodup) (he : call'.ended = true)
    (hf : ∀ c : Call, c.ended = false → f c = true) :
    (((before ++ call' :: after).filter f).filter (!·.ended)).map (fun c => (op, c.id)) =
      (((before ++ call :: after).filter (!·.ended)).map fun c => (op, c.id)).filter
        (· ≠ (op, call.id)) := by
  have h1 : ∀ c : Call, (!c.ended && f c) = !c.ended := by
    intro c; cases hc : c.ended <;> simp [hf c, hc]
  simp only [List.filter_filter, h1]
  simp only [List.map_append, List.map_cons, List.nodup_append, List.nodup_cons, List.mem_map,
    List.mem_cons] at hd
  have other : ∀ l : List Call, (∀ c ∈ l, c.id ≠ call.id) →
      ((l.filter (!·.ended)).map fun c => (op, c.id)).filter (· ≠ (op, call.id)) =
        (l.filter (!·.ended)).map fun c => (op, c.id) := by
    intro l hl
    rw [List.filter_eq_self]
    intro x hx
    obtain ⟨c, hc, rfl⟩ := List.mem_map.mp hx
    simpa using hl c (List.mem_filter.mp hc).1
  have h2 := other before fun c hc h => hd.2.2 _ ⟨c, hc, rfl⟩ _ (.inl rfl) h
  have h3 := other after fun c hc h => hd.2.1.1 ⟨c, hc, h⟩
  rw [List.filter_append, List.filter_append, List.filter_cons, List.filter_cons, he,
    List.map_append, List.map_append, List.filter_append, h2]
  cases call.ended
  · simpa using h3.symm
  · simpa using h3.symm

/-- What a call that ends does. -/
theorem Tracked.ended_call (k : Tracked s none) (g : Good s) {dispatch id : Nat} {how : CallEnd}
    (hi : i = .callEnded dispatch id how) :
    Tracked ((s.arrive i).callEnded dispatch id how) none := by
  subst hi
  have hr : running (s.arrive (.callEnded dispatch id how)).log =
      (running s.log).filter (· ≠ (dispatch, id)) := by simp only [arrive, running_append]
  have ks : Sourced (s.arrive (.callEnded dispatch id how)) none := ⟨by simp,
    fun p hp => (k.sourced.pending p hp).append rfl, fun r hr => (k.sourced.seed r hr).append rfl,
    fun w hw x hx call hc => (k.sourced.results w hw x hx call hc).append⟩
  have writes := k.writes.append (es := [.input (.callEnded dispatch id how)]) (by simp)
  have starts := starts_append (es := [.input (.callEnded dispatch id how)])
    (by simp [Event.isStart]) k.starts
  unfold callEnded
  split
  · rename_i h
    refine ⟨ks, ?_, k.ended, writes, starts⟩
    rw [hr, k.live, List.filter_eq_self.mpr]
    · rfl
    · intro x hx
      simp only [ne_eq, decide_not, Bool.not_eq_eq_eq_not, Bool.not_true, decide_eq_false_iff_not]
      rintro rfl
      unfold State.live at hx
      split at hx
      · rename_i op max ho
        simp only [List.mem_map, List.mem_filter, Prod.mk.injEq] at hx
        obtain ⟨c, ⟨hc, he⟩, rfl, hi⟩ := hx
        have ho : (s.arrive (.callEnded op id how)).op = .dispatch op max := ho
        simp only [runningCall, ho, ite_true] at h
        have := splitCall_none h c hc
        simp_all
      · simp at hx
  · rename_i before call after h
    obtain ⟨⟨max, ho⟩, hc, rfl, he⟩ := runningCall_some h
    have hc : s.calls = before ++ call :: after := hc
    have ho : s.op = .dispatch dispatch max := ho
    have hd : ((before ++ call :: after).map (·.id)).Nodup := hc ▸ g.sound.callsDistinct
    have hm : (dispatch, call.id) ∈ running s.log := by
      rw [k.live]; simp [State.live, ho, hc, he]
    have key : ∀ (call' : Call) (queue : List Write), call'.ended = true → call'.id = call.id →
        (∀ w ∈ queue, w ∈ s.queue ∨ ∃ source, w.items = [⟨results [call.id], source⟩] ∧
          ResultFrom (s.arrive (.callEnded dispatch call.id how)).log call.id source) →
        Tracked ({ s.arrive (.callEnded dispatch call.id how) with
          calls := before ++ call' :: after, queue := queue } : State).forgetCalls none := by
      intro call' queue h1 h2 h3
      refine ⟨⟨by simp, ks.pending, ks.seed, ?_⟩, ?_, ?_, writes, starts⟩
      · intro w hw x hx id ha
        rcases h3 w hw with h4 | ⟨source, h4, h5⟩
        · exact ks.results w h4 x hx id ha
        · rw [h4] at hx
          cases List.mem_singleton.mp hx
          obtain rfl : id = call.id := by simpa [results, Entry.answers] using ha
          exact h5
      · refine hr.trans ?_
        rw [k.live]
        simp only [State.live, forgetCalls, arrive, ho, hc]
        exact (live_end _ hd h1 fun c hc => by simp [hc]).symm
      · intro w hw x hx c hc' ha
        have hc' := (List.mem_filter.mp hc').1
        simp only [List.map_append, List.map_cons, List.nodup_append, List.nodup_cons,
          List.mem_map, List.mem_cons] at hd
        have h6 : c = call' ∨ c ∈ s.calls ∧ c.id ≠ call.id := by
          rcases List.mem_append.mp hc' with h | h
          · exact .inr ⟨by simp [hc, h], fun e => hd.2.2 _ ⟨c, h, rfl⟩ _ (.inl rfl) e⟩
          · rcases List.mem_cons.mp h with h | h
            · exact .inl h
            · exact .inr ⟨by simp [hc, h], fun e => hd.2.1.1 ⟨c, h, e⟩⟩
        rcases h6 with rfl | ⟨h6, h7⟩
        · exact h1
        · rcases h3 w hw with h4 | ⟨source, h4, h5⟩
          · exact k.ended w h4 x hx c h6 ha
          · rw [h4] at hx
            cases List.mem_singleton.mp hx
            exact absurd (by simpa [results, Entry.answers] using ha) h7
    split
    · rename_i source hs
      split
      · exact key _ _ rfl rfl fun w hw => .inl hw
      · refine key _ _ rfl rfl fun w hw => ?_
        rcases List.mem_append.mp hw with hw | hw
        · exact .inl hw
        · cases List.mem_singleton.mp hw
          refine .inr ⟨source, rfl, ?_⟩
          unfold callSource at hs
          split at hs <;> split at hs <;> cases hs
          · exact .returned (after := []) rfl hm
          · exact .cancelled
    · exact key _ _ rfl rfl fun w hw => .inl hw

theorem Tracked.take (k : Tracked s none) (g : Good s) (c : i.Counted) (fresh : ¬ s.Stale i) :
    Tracked ((s.arrive i).take i) none := by
  cases he : i.endsCall with
  | true =>
    cases i <;> simp only [Input.endsCall, Bool.false_eq_true] at he
    exact k.ended_call g rfl
  | false =>
    have ka : Tracked (s.arrive i) i.held := k.input i _ he (held_brought i s.log _)
    have grow : ∀ {n m : Nat} {t t' : State} {h h' : Option Held}, Act i n m t h t' h' →
        .input i ∈ t.log → .input i ∈ t'.log := fun a h => by
      obtain ⟨es, hl, -⟩ := a.returns
      exact hl ▸ List.mem_append_left _ h
    have hl : .input i ∈ (s.arrive i).log := by simp [arrive]
    refine (g.take_ind (P := fun t h => Tracked t h ∧ .input i ∈ t.log) c fresh
      (fun _ => ⟨ka, hl⟩) ?_
      fun g _ p a => ⟨p.1.act g.sound g.queued (fun _ => p.2) he a, grow a p.2⟩).1
    intro d w n m t h hi _ a _
    subst hi
    exact ⟨ka.act (g.sound.arrive _ _) (g.queued.arrive _ _) (fun _ => hl) he a, grow a hl⟩

theorem Tracked.step (k : Tracked s none) (g : Good s) (c : i.Counted) :
    Tracked (s.step i) none := by
  rcases step_eq s i with ⟨⟨op, ht, -⟩, h⟩ | ⟨fresh, h⟩ <;> rw [h]
  · have he : i.endsCall = false := by cases i <;> simp_all [Input.ticket, Input.endsCall]
    have hi : ∀ d, i ≠ .written d := by rintro d rfl; simp [Input.ticket] at ht
    have g' := g.input c s.ticket (.inr hi) (Nat.le_refl _)
    exact (k.input i s.ticket he (by simp)).act (i := i) g'.sound g'.queued (by simp) he
      (.refused .usedTicket)
  · exact (g.take c fresh).settle_held (k.take g c fresh) fun g p a =>
      p.act g.sound g.queued (by simp) rfl a

theorem Tracked.new (keepParked : Bool) : Tracked (.new keepParked) none where
  sourced := by constructor <;> simp [State.new]
  live := rfl
  ended := by simp [State.new]
  writes := fun past items rest h => by simp [State.new] at h
  starts := by simp [State.new]

/-- Every call was open when it started. -/
structure Started (s : State) : Prop where
  new : s.phase = .new → ∀ dispatch call, .effect (.startCall dispatch call) ∉ s.log
  opened : ∃ base, Journaled base s ∧ ∀ past dispatch call rest,
    s.log = past ++ .effect (.startCall dispatch call) :: rest →
      call ∈ openCalls (origin base) (later base ++ Machine.durable past)

theorem Started.new_kernel (keepParked : Bool) : Started (.new keepParked) where
  new := by simp [State.new]
  opened := ⟨[], .empty keepParked, by simp [State.new]⟩

theorem opened_append {base : List Entry} {log es : List Event} (h : ∀ e ∈ es, e.isStart = false)
    (k : ∀ past dispatch call rest, log = past ++ .effect (.startCall dispatch call) :: rest →
      call ∈ openCalls (origin base) (later base ++ Machine.durable past)) :
    ∀ past dispatch call rest, log ++ es = past ++ .effect (.startCall dispatch call) :: rest →
      call ∈ openCalls (origin base) (later base ++ Machine.durable past) := by
  intro past d c rest e
  rcases split_append e with ⟨more, h1, -⟩ | ⟨mid, -, h2⟩
  · exact k past d c more h1
  · have := h _ (h2 ▸ List.mem_append_right _ (List.mem_cons_self ..))
    simp [Event.isStart] at this

theorem _root_.Machine.Act.renews (a : Act i n m s h s' h') (hp : s'.phase = .new) :
    s.phase = .new := by
  acts a <;> simp_all

theorem Started.act (k : Started s) (g : Fair s) (a : Act i n m s h s' h') : Started s' := by
  obtain ⟨es, hl, hs⟩ := a.calling
  refine ⟨fun hp d c hm => ?_, ?_⟩
  · have hp := a.renews hp
    rcases List.mem_append.mp (hl ▸ hm) with hm | hm
    · exact k.new hp d c hm
    · rcases hs with hs | ⟨op, max, id, ho, -⟩
      · simpa [Event.isStart] using (hs _ hm).2
      · have := g.sound.phase
        rw [hp] at this
        simp [this.1.op] at ho
  · obtain ⟨base, j, o⟩ := k.opened
    obtain ⟨base', j', hb⟩ := j.act g.counted g.given a g.sound
    have o : ∀ past dispatch call rest,
        s.log = past ++ .effect (.startCall dispatch call) :: rest →
          call ∈ openCalls (origin base') (later base' ++ Machine.durable past) := by
      rcases hb with rfl | hp
      · exact o
      · intro past d c rest e
        exact absurd (by rw [e]; simp) (k.new hp d c)
    refine ⟨base', j', ?_⟩
    rcases hs with hs | ⟨op, max, id, ho, hi, -, rfl, -⟩
    · exact hl ▸ opened_append (fun e he => (hs e he).2) o
    · obtain rfl := hb.resolve_right fun hp => by
        have := g.sound.phase
        rw [hp] at this
        simp [this.1.op] at ho
      rw [hl]
      intro past d c rest e
      rcases split_append e with ⟨more, h1, -⟩ | ⟨mid, h1, h2⟩
      · exact o past d c more h1
      · cases mid with
        | nil =>
          cases h2
          rw [h1, List.append_nil]
          exact j.history.opened ▸ hi
        | cons x mid => simp at h2

theorem Started.step (k : Started s) (g : Good s) (c : i.Counted) : Started (s.step i) := by
  obtain ⟨base, j, o⟩ := k.opened
  have new : s.phase = .new → ∀ dispatch call,
      .effect (.startCall dispatch call) ∉ s.log ++ [.input i] := by
    intro hp d c; simpa using k.new hp d c
  have o := opened_append (es := [.input i]) (by simp [Event.isStart]) o
  refine g.step_ind c (fun ticket hw => ⟨new, base, j.arrive i ticket hw, o⟩) ?_
    fun g _ k a => k.act g a
  intro d w n m t h hi hw a ht
  subst hi
  have ks : Sound (s.arrive (.written d)) := g.sound.arrive _ _
  obtain ⟨es, hl, hs⟩ := a.calling
  have hs : ∀ e ∈ es, e.isStart = false := by
    rcases hs with hs | ⟨_, _, _, -, -, -, -, -, hw'⟩
    · exact fun e he => (hs e he).2
    · exact absurd ((ht.symm.trans hw').trans hw) (by simp)
  refine ⟨fun hp d' c' hm => ?_, base, (j.answer hw d _).act a ks.new_writing ht, ?_⟩
  · rcases List.mem_append.mp (hl ▸ hm) with hm | hm
    · exact new (a.renews hp) d' c' hm
    · simpa [Event.isStart] using hs _ hm
  · exact hl ▸ opened_append hs o

end State
end Machine
