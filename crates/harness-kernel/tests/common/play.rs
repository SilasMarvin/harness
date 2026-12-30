//! What may happen next in a [`World`], for the exhaustive and the random runs alike.

use harness_kernel::*;

use super::world::Want;
use super::world::World;

pub fn user() -> Message {
    Message { role: Role::User, uses: vec![], results: vec![] }
}

pub fn assistant(uses: &[u64]) -> Message {
    Message { role: Role::Assistant, uses: uses.to_vec(), results: vec![] }
}

pub fn tool(results: &[u64]) -> Message {
    Message { role: Role::Tool, uses: vec![], results: results.to_vec() }
}

/// Which inputs a run draws from.
#[derive(Clone, Copy, Default)]
pub struct Menu {
    /// Session operations other than samples, and how their chains end.
    pub ops: bool,
    pub samples: bool,
    /// Dispatches with these limits, and how calls end.
    pub dispatch: &'static [usize],
    pub parks: bool,
    pub records: bool,
    pub inbox: bool,
    pub interrupts: bool,
    pub drops: bool,
    pub stops: &'static [Cause],
    /// Writes and rereads may fail.
    pub faults: bool,
    /// Operations begin while another is in progress.
    pub overlap: bool,
    /// Inputs that mean nothing where they come, which the kernel must ignore or refuse.
    pub noise: bool,
}

pub const CAUSES: &[Cause] = &[Cause::Cancelled, Cause::ParentFinished, Cause::ShutDown];

/// Every input of `menu` that may come next.
pub fn choices(world: &World, menu: &Menu) -> Vec<Input> {
    let op = world.ticket + 1;
    let mut next = Vec::new();
    let phase = world.state.phase();
    let open = world.state.history().open().to_vec();

    if phase == Phase::New {
        let journal = vec![Entry::Message { message: assistant(&[1]), reply: true }];
        next.push(Input::Spawn { op, seed: vec![user()] });
        next.push(Input::Resume { op, first: 7, journal, seed: vec![user()] });
    }
    if world.writing.is_some() {
        next.push(Input::Written(Written::Durable));
        if menu.faults {
            next.push(Input::Written(Written::Failed));
            if phase == Phase::Starting {
                next.push(Input::Written(Written::AlreadyJournaled));
            }
        }
    }
    if world.reread {
        next.push(Input::Reread(Some(Reread { first: 7, later: 1 })));
        if menu.faults {
            next.push(Input::Reread(Some(Reread { first: 7, later: 2 })));
            next.push(Input::Reread(Some(Reread { first: 8, later: 1 })));
            next.push(Input::Reread(None));
        }
    }
    next.extend(world.recovering.iter().map(|c| Input::Recovered(*c)));
    if world.children {
        next.push(Input::ChildrenClosed);
    }
    for (op, aborted) in &world.chains {
        let op = *op;
        if matches!(world.asked.get(&op).map(|a| &a.want), Some(Want::Op(Request::Context))) {
            next.push(Input::ContextEnded { op, end: ContextEnd::Failed });
            if !aborted {
                next.push(Input::ContextEnded { op, end: ContextEnd::Same });
                let end = ContextEnd::Replace(vec![user(), assistant(&[])]);
                next.push(Input::ContextEnded { op, end });
                next.push(Input::ContextEnded { op, end: ContextEnd::Replace(vec![]) });
            }
        } else {
            let ended = |reply, text| Input::ModelEnded { op, reply, text };
            next.push(ended(None, false));
            next.push(ended(None, true));
            next.push(ended(Some(assistant(&[1, 2])), true));
            if !aborted {
                next.push(ended(Some(assistant(&[])), false));
                next.push(ended(Some(assistant(&[1, 1])), true));
                next.push(ended(Some(user()), true));
            }
        }
    }
    for running in &world.calls {
        let (dispatch, call) = (running.dispatch, running.call);
        next.push(Input::CallEnded { dispatch, call, end: CallEnd::Returned });
        next.push(Input::CallEnded { dispatch, call, end: CallEnd::Stopped });
        if menu.parks {
            next.push(Input::Park { op, dispatch, call });
            next.push(Input::Unpark { op, dispatch, call });
        }
    }
    if phase == Phase::Running {
        if menu.overlap || !world.in_op() {
            let mut begin = |request| next.push(Input::Begin { op, request });
            if menu.ops {
                begin(Request::Push(vec![user()]));
                begin(Request::Call);
                begin(Request::Context);
                begin(Request::Checkpoint(vec![user()]));
                begin(Request::Checkpoint(vec![user(), assistant(&[])]));
                begin(Request::Push(vec![assistant(&[1])]));
                if !open.is_empty() {
                    begin(Request::Push(vec![tool(&open[..1])]));
                }
            }
            for max in menu.dispatch {
                begin(Request::Dispatch { max: *max });
            }
        }
        let sampling =
            world.asked.values().all(|a| !matches!(&a.want, Want::Op(r) if *r != Request::Sample));
        if menu.samples && (menu.overlap || sampling) {
            next.push(Input::Begin { op, request: Request::Sample });
        }
        next.push(Input::Returned);
    }
    if menu.records && phase != Phase::New {
        next.push(Input::Record { op });
    }
    if menu.drops {
        // The latest ticket, too, whose reply may have been sent and not seen.
        let dropped = world
            .asked
            .iter()
            .filter(|(_, a)| matches!(a.want, Want::Op(_) | Want::Receive(_)))
            .map(|(op, _)| *op);
        let mut dropped: Vec<u64> = dropped.collect();
        if !dropped.contains(&world.ticket) && phase == Phase::Running {
            dropped.push(world.ticket);
        }
        next.extend(dropped.into_iter().map(Input::Drop));
    }
    if menu.inbox {
        if world.delivered < 3 {
            next.push(Input::Deliver);
        }
        if !world.closed {
            next.push(Input::CloseInbox);
        }
        if phase == Phase::Running {
            let receiving = |how| world.asked.values().any(|a| a.want == Want::Receive(how));
            if menu.overlap || !world.in_op() {
                next.push(Input::Receive { op, how: Receive::Take });
            }
            if !receiving(Receive::Ready) {
                next.push(Input::Receive { op, how: Receive::Ready });
            }
            if !receiving(Receive::Peek) {
                next.push(Input::Receive { op, how: Receive::Peek });
            }
        }
    }
    if menu.interrupts && phase != Phase::Over {
        next.push(Input::Interrupt { op, note: None });
        next.push(Input::Interrupt { op, note: Some(user()) });
        if menu.inbox {
            for delivery in 1..=world.delivered {
                next.push(Input::InterruptDelivery { op, delivery, note: Some(user()) });
            }
        }
    }
    if world.stop.is_none() && !matches!(phase, Phase::Closing | Phase::Over) {
        next.extend(menu.stops.iter().map(|c| Input::Stop(*c)));
    }
    if menu.noise {
        next.extend(noise(world));
    }
    next
}

fn noise(world: &World) -> Vec<Input> {
    let op = world.ticket + 1;
    let mut noise = vec![
        Input::Reread(None),
        Input::Recovered(9),
        Input::ContextEnded { op, end: ContextEnd::Same },
        Input::ModelEnded { op, reply: Some(assistant(&[1])), text: true },
        Input::CallEnded { dispatch: op, call: 1, end: CallEnd::Returned },
        Input::Drop(op),
        Input::Park { op, dispatch: op, call: 1 },
        Input::Unpark { op, dispatch: op, call: 1 },
        Input::InterruptDelivery { op, delivery: 9, note: None },
        Input::Interrupt { op, note: Some(assistant(&[])) },
        Input::Interrupt { op, note: Some(Message { uses: vec![1], ..user() }) },
        Input::ChildrenClosed,
    ];
    if world.ticket > 0 {
        let op = world.ticket;
        noise.push(Input::Record { op });
        noise.push(Input::Begin { op, request: Request::Dispatch { max: 1 } });
        noise.push(Input::Receive { op: op - 1, how: Receive::Take });
    }
    if world.writing.is_none() {
        noise.push(Input::Written(Written::Durable));
        noise.push(Input::Written(Written::Failed));
    }
    if world.state.phase() != Phase::New {
        noise.push(Input::Spawn { op, seed: vec![user()] });
        noise.push(Input::Resume { op, first: 7, journal: vec![], seed: vec![] });
    }
    if world.state.phase() != Phase::Running {
        noise.push(Input::Returned);
        noise.push(Input::Begin { op, request: Request::Call });
        noise.push(Input::Receive { op, how: Receive::Take });
    }
    noise
}

/// Feed `inputs`, which must be valid.
pub fn play(world: &mut World, inputs: impl IntoIterator<Item = Input>) {
    for input in inputs {
        if let Err(fault) = world.feed(input.clone()) {
            panic!("{input:?}: {fault}");
        }
    }
}

/// A new agent that runs, with `seed`.
pub fn running(keep: bool, seed: Vec<Message>) -> World {
    let mut world = World::new(keep);
    play(&mut world, [Input::Spawn { op: 1, seed }, Input::Written(Written::Durable)]);
    world
}
