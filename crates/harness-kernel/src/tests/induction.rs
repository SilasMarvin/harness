//! The kernel's invariant is kept by every step from any state that satisfies it, reached or not.
//! The states come from putting parts of reached ones together, where the result satisfies it.

use std::collections::HashMap;

use super::play::CAUSES;
use super::play::assistant;
use super::play::choices;
use super::play::running;
use super::play::tool;
use super::play::user;
use super::random::MENU;
use super::random::Random;
use super::world::World;
use crate::*;

/// A state, and the write its journal has not acknowledged.
type Held = (State, Option<Vec<Item>>);

/// States by kind.
struct Pool {
    kinds: Vec<Vec<Held>>,
    index: HashMap<String, usize>,
}

impl Pool {
    fn add(&mut self, held: Held) {
        let next = self.kinds.len();
        let at = *self.index.entry(format!("{:?}", held.0.kind())).or_insert(next);
        if at == next {
            self.kinds.push(Vec::new());
        }
        self.kinds[at].push(held);
    }

    /// Two states, more often than not of one kind. Every kind is as likely.
    fn draw(&self, random: &mut Random) -> (&Held, &Held) {
        let mut any = || &self.kinds[random.below(self.kinds.len())];
        let (one, another) = (any(), any());
        let other = if random.below(4) == 0 { another } else { one };
        (&one[random.below(one.len())], &other[random.below(other.len())])
    }

    fn len(&self) -> usize {
        self.kinds.iter().map(Vec::len).sum()
    }
}

/// States that short random lives reach, half of them from a model reply that asked for calls.
fn reached(random: &mut Random) -> Pool {
    let mut pool = Pool { kinds: Vec::new(), index: HashMap::new() };
    for life in 0..2000 {
        let keep = random.below(2) == 0;
        let mut world = if life % 2 == 0 {
            running(keep, vec![user(), assistant(&[1, 2])])
        } else {
            World::new(keep)
        };
        for _ in 0..30 {
            let mut inputs = choices(&world, &MENU);
            let quiet = |i: &Input| {
                !matches!(i, Input::Stop(_) | Input::Returned | Input::Written(Written::Failed))
            };
            if inputs.iter().any(quiet) && random.below(12) != 0 {
                inputs.retain(quiet);
            }
            world.feed(inputs.swap_remove(random.below(inputs.len()))).unwrap();
            pool.add((world.state.clone(), world.writing.clone()));
            if world.over {
                break;
            }
        }
    }
    pool
}

/// Inputs that mean something to `state`, whatever it is doing.
fn inputs(state: &State, last: u64) -> Vec<Input> {
    let op = last + 1;
    let asked = Entry::Message { message: assistant(&[1]), reply: true };
    let mut next = vec![
        Input::Spawn { op, seed: vec![user()] },
        Input::Resume { op, journal: vec![], seed: vec![user()] },
        Input::Resume { op, journal: vec![asked], seed: vec![user()] },
        Input::Record { op },
        Input::Deliver,
        Input::CloseInbox,
        Input::Interrupt { op, note: Some(user()) },
        Input::Returned,
        Input::ChildrenClosed,
    ];
    next.extend([Written::Durable, Written::Failed, Written::Refused].map(Input::Written));
    next.extend(CAUSES.iter().map(|cause| Input::Stop(*cause)));
    let receives = [Receive::Take, Receive::Ready, Receive::Peek];
    next.extend(receives.map(|how| Input::Receive { op, how }));
    let requests = [
        Request::Push(vec![user()]),
        Request::Push(vec![tool(state.history().open())]),
        Request::Push(vec![assistant(&[2])]),
        Request::Checkpoint(vec![user()]),
        Request::Dispatch { max: 1 },
        Request::Context,
        Request::Call,
        Request::Step,
        Request::Sample,
    ];
    next.extend(requests.map(|request| Input::Begin { op, request }));
    next.extend((1..=4).map(|delivery| Input::InterruptDelivery { op, delivery, note: None }));
    for call in [1, 2] {
        next.push(Input::Recovered(call));
    }
    for earlier in 1..=last {
        next.push(Input::Drop(earlier));
        next.push(Input::ContextEnded { op: earlier, end: ContextEnd::Same });
        next.push(Input::ContextEnded { op: earlier, end: ContextEnd::Replace(vec![user()]) });
        let reply = Some(assistant(&[1, 2]));
        next.push(Input::ModelEnded { op: earlier, reply, text: true });
        next.push(Input::ModelEnded { op: earlier, reply: None, text: false });
        for call in [1, 2] {
            for end in [CallEnd::Returned, CallEnd::Stopped] {
                next.push(Input::CallEnded { dispatch: earlier, call, end });
            }
            next.push(Input::Park { op, dispatch: earlier, call });
            next.push(Input::Unpark { op, dispatch: earlier, call });
        }
    }
    next
}

fn sorted(mut tickets: Vec<u64>) -> Vec<u64> {
    tickets.sort_unstable();
    tickets
}

/// Every ticket is owed an answer until its one reply, and only the journal fails a write.
fn check_step((state, flight): &Held, input: &Input, last: u64) -> Result<(), String> {
    let mut next = state.clone();
    let effects = step(&mut next, input.clone());
    let mut flight = flight.clone();
    let mut due = state.owed();
    let asks = matches!(
        input,
        Input::Spawn { .. }
            | Input::Resume { .. }
            | Input::Begin { .. }
            | Input::Record { .. }
            | Input::Park { .. }
            | Input::Unpark { .. }
            | Input::Receive { .. }
            | Input::Interrupt { .. }
            | Input::InterruptDelivery { .. }
    );
    due.extend(asks.then_some(last + 1));
    let mut lost = state.has_failed();
    if let Input::Written(written) = input {
        lost |= flight.take().is_some() && *written != Written::Durable;
    }
    let mut answered = next.owed();
    for effect in &effects {
        match effect {
            Effect::Write(items) => {
                if flight.replace(items.clone()).is_some() {
                    return Err("two writes in flight".into());
                }
            }
            Effect::Reply { op, .. } => answered.push(*op),
            _ => {}
        }
    }
    if sorted(answered) != sorted(due) {
        return Err(format!("a ticket not answered once: {effects:?}"));
    }
    if next.has_failed() && !lost {
        return Err("a write that breaks a rule".into());
    }
    next.invariant(flight.as_deref()).map_err(|clause| format!("{clause}: {effects:?}, {next:?}"))
}

#[test]
fn every_step_keeps_the_invariant() {
    let mut random = Random(0x9E37_79B9_7F4A_7C15);
    let mut pool = reached(&mut random);
    let (from, mut steps) = (pool.len(), 0);
    for _ in 0..100_000 {
        let (base, other) = pool.draw(&mut random);
        let (mut state, mut flight) = base.clone();
        for _ in 0..=random.below(4) {
            if state.splice(&other.0, random.below(1 << 20)) {
                flight = other.1.clone();
            }
        }
        if state == base.0 || state.invariant(flight.as_deref()).is_err() {
            continue;
        }
        let found = (state, flight);
        let last = found.0.last_ticket();
        for input in inputs(&found.0, last) {
            steps += 1;
            if let Err(fault) = check_step(&found, &input, last) {
                panic!("{input:?}: {fault}\nfrom {found:?}");
            }
        }
        pool.add(found);
    }
    let found = pool.len() - from;
    println!("{found} states of {} kinds, {steps} steps", pool.kinds.len());
    assert!(found > 10_000 && pool.kinds.len() > 100, "{found} of {} kinds", pool.kinds.len());
}
