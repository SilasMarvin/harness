import Machine.Stops

/-!
# What the finish says
-/

namespace Machine

open History

namespace State

variable {i : Input} {n m : Nat} {s s' : State} {h h' : Option Held}

theorem Chain.unique {ws : List Write} {h a b : St} (ca : Chain h ws a) (cb : Chain h ws b) :
    a = b := by
  induction ws generalizing h with
  | nil => exact Eq.trans ca (Eq.symm cb)
  | cons w ws ih =>
    obtain ⟨t, h1, h2⟩ := ca
    obtain ⟨u, h3, h4⟩ := cb
    rw [h1] at h3
    cases h3
    exact ih h2 h4

/-- What waits to be written once the agent is closing. -/
structure Closing (s : State) : Prop where
  stop : s.stop = recorded s.log
  due : ∀ w ∈ s.queue, w.next = .finished → ∀ c, .finished c ∈ w.entries → c = s.stop
  /-- Once all is durable, no call is open but those the agent keeps parked. -/
  left : s.phase = .closing → s.failed = false → ∀ last, Chain s.now s.queue last →
    ∀ c ∈ last.opened, s.keeps = true ∧ c ∈ last.parked

theorem Closing.act (k : Closing s) (q : Queued s) (k2 : Sound s) (hd : s.history.opened.Nodup)
    (a : Act i n m s h s' h') : Closing s' := by
  refine ⟨?_, ?_, ?_⟩
  · rcases a.stopping with ⟨h1, es, h2, h3⟩ | ⟨c, -, -, h1, -, h2, h3⟩
    · rw [h1, h2, recorded_append, recorded_none fun e he => (h3 e he).2, Option.or_none]
      exact k.stop
    · rw [h2, h3, recorded_append, ← k.stop, h1]; rfl
  · have k1 := k.due
    have h1 := plain_answers s
    have h2 := not_plain
    have h3 : ∀ c, .finished c ∈ (((if s.failed then [] else s.answers) ++
        [agent (.finished s.stop)]).map (·.entry)) → c = s.stop := by
      intro c hc
      rw [List.map_append, List.mem_append] at hc
      rcases hc with hc | hc
      · split at hc
        · simp at hc
        · exact absurd (h1 _ hc) (h2 c)
      · simpa [agent] using hc
    have h4 : ∀ w ∈ s.queue, w.next = .finished → s.phase = .closing := fun w hw hn =>
      (k2.finishing (by simp only [thens]; grind)).1
    clear h1 h2
    acts a
    all_goals first
      | exact k1
      | grind [Write.entries]
  · intro hp hf last hc
    have k1 := k.left
    have h1 : s.phase = .closing → s.op = .none ∧ s.resume = none := fun hp => by
      have := k2.phase
      rw [hp] at this
      exact ⟨this.1.op, this.2.1⟩
    have h4 : s.phase = .closing → s.pending = [] ∧ s.landed = none := fun hp => by
      have := k2.phase
      rw [hp] at this
      exact ⟨this.1.pending, this.1.landed⟩
    have h5 : s.phase = .closing → ∀ w, s.writing = some w → ∀ op r l, w.next ≠ .done op r l :=
      fun hp w hw op r l h => by
        have := k2.done op r l (by simp [thens, hw, h])
        simp [(h1 hp).1] at this
    have h0 : s.phase = .closing → s.dropped = false := fun hp => Bool.eq_false_iff.mpr fun hd => by
      rcases k2.dropped hd with ⟨_, _, h⟩ | ⟨_, h⟩ <;> simp [(h1 hp).1] at h
    have h2 : ∀ w, s.writing = some w → s.now = w.after := fun w hw => by simp [now, hw]
    have h3 : s.writing = none → s.now = s.history := fun hw => by simp [now, hw]
    acts a
    case write w rest after _ hw hq ha =>
      exact k1 hp hf last (by rw [h3 hw, hq]; exact ⟨after, ha, hc⟩)
    case finish hp' _ ho _ =>
      have hf : s.failed = false := hf
      have u := q.unchanged k2 hf (k2.records_only (.inr hp') (by simp [ho, ending])
        (k2.no_calls (by simp [ho])))
      obtain ⟨t, ha, ht⟩ := answers_legal (s := s) hd
      have ha' : St.all (((if s.failed then [] else s.answers) ++
          [agent (.finished s.stop)]).map (·.entry)) s.history = .ok t := by
        rw [ite_eq_right (by simp [hf]), List.map_append, all_append, ha]
        rfl
      cases Chain.unique hc (chain_snoc u ha')
      have hk : s.keeps = true → ({ s with phase := .closing } : State).keeps = true := by
        simp only [keeps]; grind
      exact fun c hc => ⟨hk (ht c hc).1, (ht c hc).2.2⟩
    all_goals first
      | exact k1 hp hf last hc
      | simp at hp; done
      | simp at hf; done
      | exact k1 hp hf last (by rw [h2 _ ‹_›]; exact hc)
      | (exfalso; clear hc k1 h2 h3; grind)

theorem keeps_iff {s : State} (h : s.keeps = true) :
    s.keepParked = true ∧ (s.stop = none ∨ s.stop = some .shutDown) := by
  unfold keeps at h
  split at h <;> simp_all

theorem _root_.Machine.Act.keepParked (a : Act i n m s h s' h') :
    s'.keepParked = s.keepParked := by
  acts a

/-- The finish of the agent, if it was written, and what is needed to show it of the next write. -/
structure Finishes (keepParked : Bool) (s : State) : Prop where
  setting : s.keepParked = keepParked
  closing : Closing s
  writes : ∃ base, Journaled base s ∧ EachWrite (Finishing keepParked base) s.log

theorem Finishes.new (keepParked : Bool) : Finishes keepParked (.new keepParked) where
  setting := rfl
  closing := by constructor <;> simp [State.new, recorded]
  writes := ⟨[], .empty _, fun past items rest h => by simp [State.new] at h⟩

theorem Finishes.act {keepParked : Bool} (k : Finishes keepParked s) (g : Fair s)
    (o : Disciplined s) (a : Act i n m s h s' h') : Finishes keepParked s' := by
  refine ⟨a.keepParked.trans k.setting, k.closing.act g.queued g.sound g.distinct a, ?_⟩
  obtain ⟨base, j, w⟩ := k.writes
  obtain ⟨base', j', hb⟩ := j.act g.counted g.given a g.sound
  refine ⟨base', j', ?_⟩
  have old : (∃ es, s'.log = s.log ++ es ∧ ∀ e ∈ es, e.quiet) →
      EachWrite (Finishing keepParked base') s'.log := by
    rintro ⟨es, hl, hq⟩
    rw [hl]
    rcases hb with rfl | hp
    · exact w.quiet hq
    · refine EachWrite.quiet (fun past items rest h => ?_) hq
      exact absurd (by rw [h]; simp) ((j.new hp).2.2 items)
  by_cases hw : s'.writing = s.writing
  · exact old (a.quiet hw).1
  · rcases a.moves hw g.sound.new_writing with
      ⟨v, rest, after, h1, h2, h3, h4, -, -, -, h7, -⟩ | ⟨-, -, -, h, -⟩
    · have hn : s.phase ≠ .new := fun hp => by
        have := g.sound.phase
        rw [hp] at this
        have := this.2.1
        simp [thens, h2] at this
      obtain rfl := hb.resolve_right hn
      have hs := g.queued.shaped v (by simp [h2])
      rw [h7]
      refine w.write ⟨fun c hc => ?_, fun ⟨c, hc⟩ hf call ho => ?_⟩
      · rw [← k.closing.stop]
        exact k.closing.due v (by simp [h2]) (hs.finished hc) c hc
      · have hn := hs.finished (c := c) hc
        obtain ⟨hp, ht⟩ := g.sound.finishing (by simp [thens, h2, hn])
        have hr : rest = [] := by
          simpa using ht v.next (rest.map (·.next)) (by simp [thens, h1, h2]) hn
        have hff : s.failed = false := Bool.eq_false_iff.mpr fun h => hf (o.failure h)
        have hm : Means (origin base')
            (later base' ++ Machine.durable s.log ++ v.items.map (·.entry)) after := by
          rcases j'.flight with ⟨h, -⟩ | ⟨x, es, h5, h6, -, -, h8⟩
          · simp [h4] at h
          · rw [h4, Option.some.injEq] at h5
            subst h5
            rw [h7, book_snoc] at h6 h8
            cases h6
            exact h8
        obtain ⟨g1, g2⟩ := k.closing.left hp hff after (by
          rw [h2, hr, show s.now = s.history by simp [now, h1]]; exact ⟨after, h3, rfl⟩) call
            (hm.opened ▸ ho)
        obtain ⟨g3, g4⟩ := keeps_iff g1
        exact ⟨(hm.parked call).mp g2, k.setting ▸ g3, k.closing.stop ▸ g4⟩
    · exact old h

theorem Finishes.step {keepParked : Bool} (k : Finishes keepParked s) (o : Ordered s) (g : Good s)
    (c : i.Counted) : Finishes keepParked (s.step i) := by
  have hc : ∀ ticket, Closing { s with log := s.log ++ [.input i], ticket := ticket } := by
    intro ticket
    refine ⟨?_, k.closing.due, k.closing.left⟩
    rw [recorded_append]
    exact k.closing.stop.trans (Option.or_none).symm
  obtain ⟨base, j, w⟩ := k.writes
  refine (o.step_ind (P := Finishes keepParked) g c ?_ ?_ fun g o _ p a => p.act g o a).2
  · intro ticket hw
    exact ⟨k.setting, hc ticket, base, j.arrive i ticket hw, w.append (by simp)⟩
  · intro d v n m t h hi hw a ht
    subst hi
    have ks : Sound (s.arrive (.written d)) := g.sound.arrive _ _
    refine ⟨a.keepParked.trans k.setting, ?_, base, (j.answer hw d _).act a ks.new_writing ht, ?_⟩
    · exact (hc _).act (g.queued.arrive _ _) ks g.distinct a
    · rcases a.moves (fun h => absurd ((ht.symm.trans h).trans hw) (by simp)) ks.new_writing with
        ⟨_, _, _, h, -⟩ | ⟨-, -, -, ⟨es, hl, hq⟩, -⟩
      · exact absurd (h.symm.trans hw) (by simp)
      · rw [hl]
        exact EachWrite.quiet (EachWrite.append w (by simp)) hq

end State
end Machine
