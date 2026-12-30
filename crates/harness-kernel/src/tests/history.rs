//! The history rules, written from the design over a whole journal at a time. It shares nothing
//! with the kernel's incremental ones but the types.

use harness_kernel::Checkpoint;
use harness_kernel::Entry;
use harness_kernel::Message;
use harness_kernel::Role;

/// What a journal says of its agent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct View {
    pub messages: Vec<Message>,
    pub open: Vec<u64>,
    pub parked: Vec<u64>,
    pub turns: usize,
    pub reply: bool,
    pub interrupted: bool,
}

/// The uses in `messages` with more uses than results, in order.
fn open(messages: &[Message]) -> Vec<u64> {
    let uses: Vec<u64> = messages.iter().flat_map(|m| m.uses.clone()).collect();
    let results: Vec<u64> = messages.iter().flat_map(|m| m.results.clone()).collect();
    let count = |ids: &[u64], id| ids.iter().filter(|x| **x == id).count();
    let mut open: Vec<u64> = Vec::new();
    for id in messages.iter().rfind(|m| m.role == Role::Assistant).map_or(&[][..], |m| &m.uses) {
        if count(&uses, *id) > count(&results, *id) {
            open.push(*id);
        }
    }
    open
}

fn repeats(ids: &[u64]) -> bool {
    (1..ids.len()).any(|i| ids[..i].contains(&ids[i]))
}

fn message_may_follow(before: &[Message], next: &Message) -> bool {
    let open = open(before);
    match next.role {
        Role::Tool => {
            next.uses.is_empty()
                && !next.results.is_empty()
                && !repeats(&next.results)
                && next.results.iter().all(|id| open.contains(id))
        }
        role => {
            open.is_empty()
                && next.results.is_empty()
                && !repeats(&next.uses)
                && (role == Role::Assistant || next.uses.is_empty())
        }
    }
}

fn assistants(messages: &[Message]) -> usize {
    messages.iter().filter(|m| m.role == Role::Assistant).count()
}

/// The checkpoint is a valid history of its own.
fn sound(checkpoint: &Checkpoint) -> bool {
    let messages = &checkpoint.messages;
    (0..messages.len()).all(|i| message_may_follow(&messages[..i], &messages[i]))
        && open(messages).is_empty()
        && assistants(messages) <= checkpoint.turns as usize
        && (!messages.is_empty() || checkpoint.turns == 0)
        && (!checkpoint.reply || messages.last().is_some_and(|m| m.role == Role::Assistant))
}

/// What `journal`, which must be valid, says.
pub fn view(journal: &[Entry]) -> View {
    let newest = journal.iter().rposition(|e| matches!(e, Entry::Checkpoint(_)));
    let base = newest.map(|at| match &journal[at] {
        Entry::Checkpoint(checkpoint) => checkpoint,
        _ => unreachable!(),
    });
    let later = &journal[newest.map_or(0, |at| at + 1)..];
    let mut messages = base.map_or(Vec::new(), |c| c.messages.clone());
    let appended: Vec<&Message> = later
        .iter()
        .filter_map(|e| match e {
            Entry::Message { message, .. } => Some(message),
            _ => None,
        })
        .collect();
    messages.extend(appended.iter().map(|m| (*m).clone()));
    let open = open(&messages);
    let parked = |id: &u64| {
        let asked = later
            .iter()
            .rposition(|e| matches!(e, Entry::Message { message, .. } if message.uses.contains(id)))
            .unwrap_or(0);
        later[asked..]
            .iter()
            .rfind(|e| matches!(e, Entry::Parked(c) | Entry::Unparked(c) if c == id))
            .is_some_and(|e| matches!(e, Entry::Parked(_)))
    };
    let telling =
        later.iter().rfind(|e| matches!(e, Entry::Message { .. } | Entry::Interrupted { .. }));
    let reply = later.iter().rfind(|e| matches!(e, Entry::Message { .. }));
    View {
        parked: open.iter().copied().filter(|id| parked(id)).collect(),
        open,
        turns: base.map_or(0, |c| c.turns as usize)
            + appended.iter().filter(|m| m.role == Role::Assistant).count(),
        reply: match reply {
            Some(e) => matches!(e, Entry::Message { reply: true, .. }),
            None => base.is_some_and(|c| c.reply),
        },
        interrupted: match telling {
            Some(e) => matches!(e, Entry::Interrupted { .. }),
            None => base.is_some_and(|c| c.interrupted),
        },
        messages,
    }
}

/// Whether `next` may follow the valid `journal`.
pub fn may_follow(journal: &[Entry], next: &Entry) -> bool {
    let now = view(journal);
    match next {
        Entry::Spawned { .. } | Entry::Record | Entry::Finished { .. } => true,
        Entry::Message { message, reply } => {
            message_may_follow(&now.messages, message)
                && (!reply || message.role == Role::Assistant)
                && (message.role != Role::Assistant || now.turns < u32::MAX as usize)
        }
        Entry::Interrupted { .. } => now.open.is_empty(),
        Entry::Parked(id) => now.open.contains(id) && !now.parked.contains(id),
        Entry::Unparked(id) => now.parked.contains(id),
        Entry::Checkpoint(checkpoint) => {
            sound(checkpoint)
                && now.open.is_empty()
                && (now.messages.is_empty() || !checkpoint.messages.is_empty())
                && checkpoint.turns as usize == now.turns
                && checkpoint.reply == now.reply
                && checkpoint.interrupted == now.interrupted
        }
    }
}

/// The index of the first entry of `journal` that breaks a rule.
pub fn first_fault(journal: &[Entry]) -> Option<usize> {
    (0..journal.len()).find(|i| !may_follow(&journal[..*i], &journal[*i]))
}

/// The index of the first fault a reader finds that starts at the newest checkpoint.
pub fn first_fault_read(journal: &[Entry]) -> Option<usize> {
    let newest = journal.iter().rposition(|e| matches!(e, Entry::Checkpoint(_)));
    let Some(newest) = newest else { return first_fault(journal) };
    match &journal[newest] {
        Entry::Checkpoint(checkpoint) if !sound(checkpoint) => Some(newest),
        _ => (newest + 1..journal.len()).find(|i| !may_follow(&journal[..*i], &journal[*i])),
    }
}
