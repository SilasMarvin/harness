import Machine.Answers
import Machine.Stops

/-!
# What becomes of an interrupt
-/

namespace Machine

open History

theorem inFlight_snoc (log : List Event) (e : Event) :
    inFlight (log ++ [e]) = match e with
      | .effect (.write items) => some items
      | .input (.written _) => none
      | _ => inFlight log := by
  simp [inFlight]
  rfl

/-- An event that is neither a write nor the answer to one. -/
def Event.aside : Event → Bool
  | .effect (.write _) | .input (.written _) => false
  | _ => true

theorem inFlight_aside {log es : List Event} (h : ∀ e ∈ es, e.aside) :
    inFlight (log ++ es) = inFlight log := by
  induction es generalizing log with
  | nil => simp
  | cons e es ih =>
    rw [List.append_cons, ih fun x hx => h x (by simp [hx]), inFlight_snoc]
    have := h e (by simp)
    unfold Event.aside at this
    split at this <;> simp_all

theorem quiet_aside {e : Event} (h : e.quiet = true) : e.aside = true := by
  unfold Event.quiet at h
  split at h <;> simp_all [Event.aside]

theorem reports_append (op : Nat) (a b : List Event) :
    reports op (a ++ b) = reports op a + reports op b := by simp [reports]

theorem reports_quiet {op : Nat} {es : List Event} (h : ∀ e ∈ es, e.quiet) :
    reports op es = 0 := by
  rw [reports, List.flatMap_eq_nil_iff.mpr]
  · rfl
  · intro e he
    have := h e he
    unfold Event.quiet at this
    split at this <;> simp_all

def Event.isReport : Event → Bool
  | .effect (.reply _ (.ok .reported)) => true
  | _ => false

theorem isReport_reply {op : Nat} {r : Reply} (h : r ≠ .ok .reported) :
    (Event.effect (.reply op r)).isReport = false := by
  unfold Event.isReport
  split
  · rename_i he; cases he; exact absurd rfl h
  · rfl

namespace State

variable {i : Input} {n m : Nat} {s s' : State} {h h' : Option Held}

/-- What a report writes. -/
structure Report (op : Nat) (items : List Item) : Prop where
  last : ∃ front note, items = front ++ [⟨.interrupted note, .interrupt op⟩]
  appends : ∀ x ∈ items, x.entry.isCheckpoint = false

/-- What waits to be written about interrupts. -/
structure Reporting (s : State) : Prop where
  due : ∀ w ∈ s.queue, ∀ op, w.next = .reported op → Report op w.items
  done : ∀ op r l, .done op r l ∈ s.thens → r ≠ .ok .reported
  /-- Each write reports the interrupt it is for, if any. -/
  counted : ∀ w ∈ s.queue, ∀ t,
    w.items.countP (·.reports t) = if w.next = .reported t then 1 else 0

theorem Reporting.new (keepParked : Bool) : Reporting (.new keepParked) := by
  constructor <;> simp [State.new, thens]

theorem report_items (s : State) (x : Interrupt) (op : Nat) (text : Bool) :
    Report x.op (s.reportItems x op text) := by
  refine ⟨⟨_, _, rfl⟩, ?_⟩
  simp only [reportItems, List.mem_append]
  rintro y (((h | h) | h) | h)
  · split at h <;> simp at h; subst h; rfl
  · simp [results] at h; obtain ⟨c, -, rfl⟩ := h; rfl
  · split at h <;> simp at h; subst h; rfl
  · simp at h; subst h; rfl

theorem reportItems_counted (s : State) (x : Interrupt) (op : Nat) (text : Bool) (t : Nat) :
    (s.reportItems x op text).countP (·.reports t) = if x.op = t then 1 else 0 := by
  have h1 : ∀ l : List Nat, (l.map fun c => (⟨results [c], .cancelled⟩ : Item)).countP
      (·.reports t) = 0 := by
    intro l; rw [List.countP_eq_zero]; simp [results, Item.reports]
  unfold reportItems
  rw [List.countP_append, List.countP_append, List.countP_append, h1]
  cases text <;> cases x.note <;> simp [Item.reports, List.countP_cons]

theorem give_unreported (op t : Nat) (ms : List Msg) :
    (give op ms).countP (·.reports t) = 0 := by
  rw [List.countP_eq_zero]; simp [give, Item.reports]

theorem answers_unreported (s : State) (t : Nat) : s.answers.countP (·.reports t) = 0 := by
  rw [List.countP_eq_zero]; simp [answers, results, Item.reports]

theorem resume_unreported (r : Resume) (t : Nat) :
    (resumeItems r).countP (·.reports t) = 0 := by
  unfold resumeItems
  rw [List.countP_append, give_unreported]
  split <;> simp [agent, results, Item.reports, List.countP_cons]

theorem checked_unreported {held : Held} {items : List Item} {landed : Bool}
    (c : Checked i s held items landed) (t : Nat) : items.countP (·.reports t) = 0 := by
  cases c with
  | push => exact give_unreported ..
  | checkpoint => simp [carryOn, Item.reports, List.countP_cons]
  | reply => simp [Item.reports, List.countP_cons]

theorem Reporting.act (k : Reporting s) (a : Act i n m s h s' h') : Reporting s' := by
  have k1 := k.due
  have k2 := k.done
  have k3 := k.counted
  have h1 := report_items s
  have h2 := reportItems_counted s
  refine ⟨?_, ?_, ?_⟩
  · clear k2 k3 h2
    acts a <;> grind
  · clear k1 k3 h1 h2
    acts a <;> grind [Reply.plain]
  · clear k1 k2 h1
    have snoc : ∀ w : Write, (∀ t, w.items.countP (·.reports t) =
        if w.next = .reported t then 1 else 0) → ∀ v ∈ s.queue ++ [w], ∀ t,
          v.items.countP (·.reports t) = if v.next = .reported t then 1 else 0 := by
      intro w hw v hv
      rcases List.mem_append.mp hv with hv | hv
      · exact k3 v hv
      · cases List.mem_singleton.mp hv; exact hw
    have last : ∀ cause t, ((if s.failed then [] else s.answers) ++
        [agent (.finished cause)]).countP (·.reports t) =
          if Then.finished = .reported t then 1 else 0 := by
      intro cause t
      rw [List.countP_append]
      split
      · simp [agent, Item.reports, List.countP_cons]
      · rw [answers_unreported]; simp [agent, Item.reports, List.countP_cons]
    acts a
    case spawn =>
      exact snoc _ fun t => by rw [List.countP_cons, give_unreported]; simp [agent, Item.reports]
    case resumeWrite => exact snoc _ fun t => by simp [resume_unreported]
    case writeLast c => exact snoc _ fun t => by simp [checked_unreported c]
    case report => exact snoc _ fun t => by simp [h2]
    case finish => exact snoc _ (last _)
    case finishAgain => exact snoc _ (last _)
    case answerOpen => exact snoc _ fun t => by simp [answers_unreported]
    all_goals first
      | exact k3
      | (refine snoc _ fun t => ?_
         simp [agent, results, Item.reports, List.countP_cons]; done)
      | grind

/-- The one action that says `Reported`. -/
theorem _root_.Machine.Act.reporting (a : Act i n m s h s' h') (k : Reporting s) :
    ∃ es, s'.log = s.log ++ es ∧ ((∀ e ∈ es, e.isReport = false) ∨
      ∃ after op more, i = .written .durable ∧ s.Fresh i ∧
        s.writing = some ⟨after, .reported op⟩ ∧
        es = .effect (.reply op (.ok .reported)) :: more ∧ ∀ e ∈ more, e.isReport = false) := by
  have h1 := k.done
  acts a
  case reported =>
    refine ⟨_, by simp only [List.append_assoc]; rfl, .inr ⟨_, _, _, ‹_›, ‹_›, ‹_›, rfl, ?_⟩⟩
    simp [Event.isReport]
  case tell r hr _ => exact ⟨_, rfl, .inl (by
    simp [isReport_reply (op := _) (show r ≠ .ok .reported by rintro rfl; cases hr)])⟩
  case done op r l _ _ _ hw =>
    have := isReport_reply (op := op) (h1 op r l (by simp [hw]))
    exact ⟨_, rfl, .inl (by
      rcases Bool.eq_false_or_eq_true s.dropped with hd | hd <;> simp [hd, this])⟩
  case landed op r _ _ _ _ _ =>
    have := isReport_reply (op := op) (h1 op r true (by simp [*]))
    exact ⟨_, rfl, .inl (by
      rcases Bool.eq_false_or_eq_true s.dropped with hd | hd <;> simp [hd, this])⟩
  all_goals first
    | exact ⟨[], (List.append_nil _).symm, .inl (by simp)⟩
    | (refine ⟨_, by (try simp only [List.append_assoc]); rfl, .inl ?_⟩
       simp [Event.isReport]; done)
    | (refine ⟨_, by (try simp only [List.append_assoc]); rfl, .inl ?_⟩
       grind [Event.isReport])

/-- The answer to the write of a report answers the interrupt. -/
theorem _root_.Machine.Act.answering (a : Act i n m s h s' h') {after : St} {op : Nat}
    (hw : s.writing = some ⟨after, .reported op⟩) (hw' : s'.writing = none) :
    ∃ es, s'.log = s.log ++ es ∧ op ∈ replies es := by
  acts a
  all_goals first
    | exact absurd (hw.symm.trans hw') (by simp)
    | (exfalso; simp_all [Then.isStart]; done)
    | (refine ⟨_, by (try simp only [List.append_assoc]); rfl, ?_⟩; simp_all; done)

/-- What the log says of the interrupts that were reported. -/
structure Reported (s : State) : Prop where
  reporting : Reporting s
  /-- The write in flight is the one the state holds. -/
  aloft : ∀ w, s.writing = some w → ∃ items, inFlight s.log = some items ∧
    ∀ op, w.next = .reported op → Report op items
  once : ∀ t, reports t s.log ≤ (replies s.log).count t +
    s.writing.toList.countP (·.next = .reported t)
  told : ∀ past op rest, s.log = past ++ .effect (.reply op (.ok .reported)) :: rest →
    ∃ before items, past = before ++ [.input (.written .durable)] ∧
      inFlight before = some items ∧ Report op items

theorem Reported.new (keepParked : Bool) : Reported (.new keepParked) := by
  refine ⟨.new _, ?_, ?_, ?_⟩ <;> simp [State.new, reports]

theorem told_append {log es : List Event} (h : ∀ e ∈ es, e.isReport = false)
    {P : List Event → Nat → Prop}
    (k : ∀ past op rest, log = past ++ .effect (.reply op (.ok .reported)) :: rest → P past op) :
    ∀ past op rest, log ++ es = past ++ .effect (.reply op (.ok .reported)) :: rest →
      P past op := by
  intro past op rest e
  rcases split_append e with ⟨more, h1, -⟩ | ⟨mid, -, h2⟩
  · exact k past op more h1
  · have := h _ (h2 ▸ List.mem_append_right _ (List.mem_cons_self ..))
    simp [Event.isReport] at this

theorem Reported.act (k : Reported s) (q : Sound s) (hw : ∀ d, i = .written d → s.writing = none)
    (a : Act i n m s h s' h') : Reported s' := by
  obtain ⟨es, hl, he⟩ := a.reporting k.reporting
  have he : ∀ e ∈ es, e.isReport = false := by
    rcases he with he | ⟨_, _, _, hi, -, h1, -⟩
    · exact he
    · simp [hw _ hi] at h1
  refine ⟨k.reporting.act a, ?_, ?_, hl ▸ told_append he k.told⟩
  · by_cases h1 : s'.writing = s.writing
    · obtain ⟨⟨es, hl, hq⟩, -⟩ := a.quiet h1
      rw [h1, hl, inFlight_aside fun e he => quiet_aside (hq e he)]
      exact k.aloft
    · rcases a.moves h1 q.new_writing with ⟨w, rest, after, -, h2, -, h4, -, -, -, h7, -⟩ |
        ⟨-, h2, -⟩
      · intro v hv
        rw [h4] at hv
        cases hv
        refine ⟨w.items, by rw [h7, inFlight_snoc], k.reporting.due w (by simp [h2])⟩
      · simp [h2]
  · intro t
    have h0 := k.once t
    by_cases h1 : s'.writing = s.writing
    · obtain ⟨⟨es, hl, hq⟩, -⟩ := a.quiet h1
      rw [h1, hl, reports_append, reports_quiet hq, replies_append, List.count_append]
      omega
    · rcases a.moves h1 q.new_writing with ⟨w, rest, after, h3, h2, -, h4, -, -, -, h7, -⟩ |
        ⟨-, -, -, -, -, w, h2, h3⟩
      · have h5 := k.reporting.counted w (by simp [h2]) t
        have h6 : reports t [.effect (.write w.items)] = w.items.countP (·.reports t) := by
          simp [reports]
        rw [h7, reports_append, h6, h5, replies_append, List.count_append, h4]
        simp only [h3, Option.toList_none, List.countP_nil] at h0
        simp only [Option.toList_some, List.countP_singleton, decide_eq_true_eq]
        omega
      · rcases h3 with ⟨h3, -⟩ | ⟨h3 | h3, -⟩ <;> simp [hw _ h3] at h2

theorem Reported.input (k : Reported s) (i : Input) (ticket : Nat)
    (hi : s.writing = none ∨ ∀ d, i ≠ .written d) :
    Reported { s with log := s.log ++ [.input i], ticket := ticket } := by
  refine ⟨⟨k.reporting.due, k.reporting.done, k.reporting.counted⟩, ?_, ?_,
    told_append (by simp [Event.isReport]) k.told⟩
  · intro w hw
    have hi := hi.resolve_left (by simp [show s.writing = _ from hw])
    rw [inFlight_aside]
    · exact k.aloft w hw
    · cases i <;> simp [Event.aside]
      exact absurd rfl (hi _)
  · intro t
    have := k.once t
    simpa [reports, replies] using this

theorem Reported.answer (k : Reported s) (q : Sound s) {d : Written} {w : Writing}
    (hw : s.writing = some w) (a : Act (.written d) n m (s.arrive (.written d)) h s' h')
    (hw' : s'.writing = none) : Reported s' := by
  have ks : Sound (s.arrive (.written d)) := q.arrive _ _
  have kr : Reporting (s.arrive (.written d)) :=
    ⟨k.reporting.due, k.reporting.done, k.reporting.counted⟩
  have told : ∀ past op rest, (s.arrive (.written d)).log =
      past ++ .effect (.reply op (.ok .reported)) :: rest → ∃ before items,
        past = before ++ [.input (.written .durable)] ∧ inFlight before = some items ∧
          Report op items :=
    told_append (by simp [Event.isReport]) k.told
  refine ⟨kr.act a, by simp [hw'], ?_, ?_⟩
  · intro t
    have h0 := k.once t
    rcases a.moves (fun h => absurd ((hw'.symm.trans h).trans hw) (by simp)) ks.new_writing with
      ⟨_, _, _, h, -⟩ | ⟨-, -, -, ⟨es, hl, hq⟩, -⟩
    · exact absurd (h.symm.trans hw) (by simp)
    · have h1 : reports t s'.log = reports t s.log := by
        rw [hl, reports_append, reports_quiet hq]
        simp [arrive, reports]
      have h2 : replies s'.log = replies s.log ++ replies es := by
        rw [hl, replies_append]
        simp [arrive, replies]
      rw [h1, h2, List.count_append]
      simp only [hw, Option.toList_some, List.countP_singleton, decide_eq_true_eq] at h0
      simp only [hw', Option.toList_none, List.countP_nil]
      split at h0
      · rename_i h3
        obtain ⟨after, next⟩ := w
        cases h3
        obtain ⟨es', hl', h4⟩ := a.answering (show (s.arrive _).writing = _ from hw) hw'
        obtain rfl := List.append_cancel_left (hl.symm.trans hl')
        have := List.count_pos_iff.mpr h4
        omega
      · omega
  · obtain ⟨es, hl, he⟩ := a.reporting kr
    rcases he with he | ⟨after, op, more, hi, -, h1, rfl, he⟩
    · exact hl ▸ told_append he told
    · cases hi
      obtain ⟨items, h2, h3⟩ := k.aloft w hw
      obtain rfl : w = ⟨after, .reported op⟩ := by simpa [arrive, hw] using h1
      rw [hl, List.append_cons]
      refine told_append he fun past op' rest e => ?_
      rcases split_append e with ⟨more, h4, -⟩ | ⟨mid, h4, h5⟩
      · exact told past op' more h4
      · cases mid with
        | nil => cases h5; exact ⟨s.log, items, by rw [h4]; simp [arrive], h2, h3 op rfl⟩
        | cons x mid => simp at h5

theorem Reported.step (k : Reported s) (g : Good s) (c : i.Counted) : Reported (s.step i) :=
  g.step_ind c (fun ticket hw => k.input i ticket hw)
    (fun _ hw a ht => k.answer g.sound hw a ht) fun g hw p a => p.act g.sound hw a

/-- An interrupt whose report is in flight is owed its answer. -/
theorem reported_owed (s : State) (t : Nat) :
    s.writing.toList.countP (·.next = .reported t) ≤ (s.owed none).count t := by
  unfold owed thens
  simp only [List.flatMap_append, List.count_append]
  cases s.writing with
  | none => simp
  | some w =>
    by_cases h : w.next = .reported t
    · simp [h]; omega
    · simp [h]

end State

/-- What is in flight was written last. -/
theorem inFlight_split {log : List Event} {items : List Item} (h : inFlight log = some items) :
    ∃ past rest, log = past ++ .effect (.write items) :: rest ∧ ∀ e ∈ rest, e.aside := by
  induction log using snoc_induction with
  | nil => simp [inFlight] at h
  | snoc log e ih =>
    have old : e.aside = true → inFlight log = some items →
        ∃ past rest, log ++ [e] = past ++ .effect (.write items) :: rest ∧ ∀ e ∈ rest, e.aside := by
      intro he h
      obtain ⟨p, q, rfl, hq⟩ := ih h
      refine ⟨p, q ++ [e], by simp, ?_⟩
      simpa [or_imp, forall_and, he] using hq
    rw [inFlight_snoc] at h
    split at h
    · cases h; exact ⟨log, [], rfl, by simp⟩
    · simp at h
    · rename_i h1 h2
      refine old ?_ h
      unfold Event.aside
      split
      · exact absurd rfl (h1 _)
      · exact absurd rfl (h2 _)
      · rfl

theorem book_aside {log es : List Event} (h : ∀ e ∈ es, e.aside) :
    book (log ++ es) = book log := by
  induction es generalizing log with
  | nil => simp
  | cons e es ih =>
    rw [List.append_cons, ih fun x hx => h x (by simp [hx]), book_snoc]
    have := h e (by simp)
    unfold Event.aside at this
    split at this
    · simp at this
    · simp at this
    · rename_i h1 h2
      unfold Book.after
      split <;> first | rfl | exact absurd rfl (h1 _) | exact absurd rfl (h2 _)

/-- A call that is no longer open was answered, if no checkpoint came between. -/
theorem _root_.History.open_until_answered {start : Ckpt} {past es : List Entry} {call : Nat}
    (hc : ∀ e ∈ es, e.isCheckpoint = false) (h : call ∈ openCalls start past)
    (hn : call ∉ openCalls start (past ++ es)) : ∃ e ∈ es, e.answers call := by
  induction es using snoc_induction with
  | nil => exact absurd (by simpa using h) hn
  | snoc es e ih =>
    by_cases ho : call ∈ openCalls start (past ++ es)
    · refine ⟨e, by simp, ?_⟩
      have := hc e (by simp)
      rw [← List.append_assoc] at hn
      simp only [openCalls, messages_snoc] at hn ho
      cases e with
      | message m reply =>
        simp only [unanswered_snoc, List.mem_append, List.mem_filter, not_or, not_and] at hn
        show call ∈ m.results
        simpa using hn.1 ho
      | checkpoint c => simp [Entry.isCheckpoint] at this
      | _ => exact absurd ho hn
    · obtain ⟨x, hx, ha⟩ := ih (fun e he => hc e (by simp [he])) ho
      exact ⟨x, by simp [hx], ha⟩

/-- A report answers every open call: its last entry is legal where none is open. -/
theorem State.Report.answers {base durable : List Entry} {op : Nat} {items : List Item}
    (k : State.Report op items) (h : Extends base (durable ++ items.map (·.entry))) :
    Reports base durable op items := by
  obtain ⟨front, note, hi⟩ := k.last
  have closed : openCalls (origin base) (later base ++ (durable ++ items.map (·.entry))) = [] := by
    have : later base ++ (durable ++ items.map (·.entry)) =
        later base ++ (durable ++ front.map (·.entry)) ++ [.interrupted note] := by
      simp [hi]
    unfold Extends at h
    rw [this] at h ⊢
    have ha := (legal_snoc.mp h).2
    have same : openCalls (origin base)
        (later base ++ (durable ++ front.map (·.entry)) ++ [.interrupted note]) =
          openCalls (origin base) (later base ++ (durable ++ front.map (·.entry))) := by
      simp only [openCalls, messages_snoc]
    exact same.trans ha
  refine ⟨k.last, fun call hc => ?_, closed⟩
  obtain ⟨e, he, ha⟩ := open_until_answered (es := items.map (·.entry)) (by
      intro e he
      obtain ⟨x, hx, rfl⟩ := List.mem_map.mp he
      exact k.appends x hx) hc (by rw [List.append_assoc, closed]; simp)
  obtain ⟨x, hx, rfl⟩ := List.mem_map.mp he
  exact ⟨x, hx, ha⟩

end Machine
