//! `History` and `replay` against the rules in `common::history`, over every short journal.

use super::history::first_fault;
use super::history::first_fault_read;
use super::history::may_follow;
use super::history::view;
use crate::Cause;
use crate::Checkpoint;
use crate::Entry;
use crate::History;
use crate::Invalid;
use crate::Message;
use crate::Role;
use crate::Rule;
use crate::replay;

fn message(role: Role, uses: &[u64], results: &[u64]) -> Message {
    Message { role, uses: uses.to_vec(), results: results.to_vec() }
}

fn entry(message: Message, reply: bool) -> Entry {
    Entry::Message { message, reply }
}

/// Every message shape over the ids 1 and 2 that a rule tells apart.
fn messages() -> Vec<Message> {
    use Role::*;
    let ids: [&[u64]; 5] = [&[], &[1], &[2], &[1, 2], &[1, 1]];
    let mut all = Vec::new();
    for uses in ids {
        all.push(message(Assistant, uses, &[]));
        all.push(message(Tool, &[], uses));
    }
    all.extend([
        message(System, &[], &[]),
        message(User, &[], &[]),
        message(User, &[1], &[]),
        message(User, &[], &[1]),
        message(Assistant, &[], &[1]),
        message(Assistant, &[2], &[1]),
        message(Tool, &[1], &[1]),
    ]);
    all
}

fn entries() -> Vec<Entry> {
    use Role::*;
    let mut all: Vec<Entry> = messages().into_iter().map(|m| entry(m, false)).collect();
    all.extend([
        entry(message(Assistant, &[], &[]), true),
        entry(message(Assistant, &[1, 2], &[]), true),
        entry(message(User, &[], &[]), true),
        Entry::Spawned { resumed: true },
        Entry::Record,
        Entry::Interrupted { note: false },
        Entry::Parked(1),
        Entry::Parked(2),
        Entry::Unparked(1),
        Entry::Finished { cause: Some(Cause::ShutDown) },
    ]);
    let kept = [
        vec![],
        vec![message(User, &[], &[])],
        vec![message(Assistant, &[], &[])],
        vec![message(Assistant, &[1], &[])],
        vec![message(Assistant, &[1], &[]), message(Tool, &[], &[1])],
        vec![message(Tool, &[], &[1])],
        vec![message(User, &[], &[]), message(Assistant, &[], &[])],
    ];
    for messages in kept {
        for turns in 0..3 {
            for (reply, interrupted) in [(false, false), (true, false), (false, true)] {
                let messages = messages.clone();
                all.push(Entry::Checkpoint(Checkpoint { messages, turns, reply, interrupted }));
            }
        }
    }
    all
}

fn agrees(history: &History, journal: &[Entry]) {
    let expected = view(journal);
    assert_eq!(history.open(), expected.open, "open after {journal:?}");
    let mut parked = history.parked().to_vec();
    parked.sort();
    let mut expected_parked = expected.parked.clone();
    expected_parked.sort();
    assert_eq!(parked, expected_parked, "parked after {journal:?}");
    assert_eq!(history.turns() as usize, expected.turns, "turns after {journal:?}");
    assert_eq!(history.is_empty(), expected.messages.is_empty(), "empty after {journal:?}");
    assert_eq!(history.ends_in_reply(), expected.reply, "reply after {journal:?}");
    assert_eq!(history.is_interrupted(), expected.interrupted, "interrupted after {journal:?}");
}

/// `check` and `apply` accept exactly what the rules allow, and `apply` gives what the journal
/// says, over every valid journal of four entries and every fifth entry.
#[test]
fn check_and_apply_follow_the_rules() {
    fn extend(history: &History, journal: &mut Vec<Entry>, all: &[Entry], left: usize) -> usize {
        let mut seen = 0;
        for next in all {
            seen += 1;
            let allowed = may_follow(journal, next);
            let checked = history.check(next);
            assert_eq!(checked.is_ok(), allowed, "{next:?} after {journal:?}: {checked:?}");
            let mut after = history.clone();
            assert_eq!(after.apply(next), checked);
            if !allowed {
                assert_eq!(&after, history, "a refused entry changed the history");
                continue;
            }
            journal.push(next.clone());
            agrees(&after, journal);
            if left > 1 {
                seen += extend(&after, journal, all, left - 1);
            }
            journal.pop();
        }
        seen
    }
    let seen = extend(&History::new(), &mut Vec::new(), &entries(), 4);
    assert!(seen > 100_000, "{seen}");
}

/// `replay` refuses exactly the journals a reader of the newest checkpoint and what follows finds
/// a fault in, names the entry, and agrees with `apply` over the whole journal where that is
/// valid.
#[test]
fn replay_reads_every_short_journal() {
    let all = entries();
    let check = |journal: &[Entry]| {
        let fault = first_fault_read(journal);
        match replay(journal) {
            Ok(history) => {
                assert_eq!(fault, None, "{journal:?}");
                agrees(&history, journal);
                if first_fault(journal).is_none() {
                    let mut live = History::new();
                    journal.iter().for_each(|e| live.apply(e).unwrap());
                    assert_eq!(history, live, "{journal:?}");
                    let newest = journal.iter().rposition(|e| matches!(e, Entry::Checkpoint(_)));
                    assert_eq!(replay(&journal[newest.unwrap_or(0)..]), Ok(live));
                }
            }
            Err(invalid) => assert_eq!(fault, Some(invalid.at), "{journal:?}: {invalid:?}"),
        }
    };
    check(&[]);
    for a in &all {
        check(std::slice::from_ref(a));
        for b in &all {
            check(&[a.clone(), b.clone()]);
            for c in &all {
                check(&[a.clone(), b.clone(), c.clone()]);
            }
        }
    }
}

#[test]
fn the_rule_broken_is_named() {
    use Role::*;
    let opened = {
        let mut history = History::new();
        history.apply(&entry(message(Assistant, &[1, 2], &[]), true)).unwrap();
        history
    };
    let new = History::new();
    let broken = |history: &History, m: Message, reply| history.check(&entry(m, reply)).err();
    assert_eq!(broken(&opened, message(User, &[], &[]), false), Some(Rule::Unanswered));
    assert_eq!(broken(&new, message(User, &[1], &[]), false), Some(Rule::MisplacedCall));
    assert_eq!(broken(&new, message(Assistant, &[1, 1], &[]), true), Some(Rule::DuplicateCall));
    assert_eq!(broken(&new, message(User, &[], &[1]), false), Some(Rule::MisplacedResult));
    assert_eq!(broken(&opened, message(Tool, &[], &[1, 1]), false), Some(Rule::OrphanResult));
    assert_eq!(broken(&opened, message(Tool, &[], &[]), false), Some(Rule::EmptyToolMessage));
    assert_eq!(broken(&new, message(User, &[], &[]), true), Some(Rule::NotAssistant));
}

#[test]
fn the_turn_counter_does_not_wrap() {
    let messages = vec![message(Role::User, &[], &[])];
    let full = Checkpoint { messages, turns: u32::MAX, reply: false, interrupted: false };
    let history = History::restore(&full).unwrap();
    let reply = entry(message(Role::Assistant, &[], &[]), true);
    assert_eq!(history.check(&reply), Err(Rule::TurnOverflow));
    assert_eq!(history.check(&entry(message(Role::User, &[], &[]), false)), Ok(()));
}

#[test]
fn an_empty_checkpoint_counts_no_turns() {
    let empty = |turns| Checkpoint { messages: vec![], turns, reply: false, interrupted: false };
    assert_eq!(History::restore(&empty(0)), Ok(History::new()));
    assert_eq!(History::restore(&empty(5)), Err(Rule::CheckpointTurns));
    let broken = Invalid { at: 0, rule: Rule::CheckpointTurns };
    assert_eq!(replay(&[Entry::Checkpoint(empty(5))]), Err(broken));
}
