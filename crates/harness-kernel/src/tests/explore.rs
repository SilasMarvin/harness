//! Every sequence of inputs, to a depth, from starting points that reach each part of the machine.
//! `World` checks each step; from every state reached, the agent must also be able to go on and to
//! end.

use std::collections::HashMap;
use std::hash::BuildHasher;
use std::hash::BuildHasherDefault;
use std::hash::DefaultHasher;

use super::play::CAUSES;
use super::play::Menu;
use super::play::assistant;
use super::play::choices;
use super::play::play;
use super::play::running;
use super::play::tool;
use super::play::user;
use super::world::World;
use crate::*;

struct Explorer {
    menu: Menu,
    /// The depth left when a state was last explored, by the hash of the state and its checks.
    seen: HashMap<u64, usize, BuildHasherDefault<DefaultHasher>>,
    path: Vec<Input>,
    steps: usize,
}

impl Explorer {
    fn told(&self, world: &World) -> String {
        let path: Vec<String> = self.path.iter().map(|i| format!("  {i:?}")).collect();
        format!("after\n{}\nin {world:?}", path.join("\n"))
    }

    fn explore(&mut self, world: &World, left: usize) {
        for input in choices(world, &self.menu) {
            let mut next = world.clone();
            self.steps += 1;
            self.path.push(input.clone());
            if let Err(fault) = next.feed(input) {
                panic!("{fault}\n{}", self.told(&next));
            }
            let hash = self.seen.hasher().hash_one(&next);
            let explored = self.seen.get(&hash).copied();
            if explored.is_none()
                && let Err(fault) = next.check_progress(self.steps)
            {
                panic!("{fault}\n{}", self.told(&next));
            }
            if explored.is_none_or(|before| before < left - 1) {
                self.seen.insert(hash, left - 1);
                if left > 1 {
                    self.explore(&next, left - 1);
                }
            }
            self.path.pop();
        }
    }
}

fn explore(name: &str, start: &World, menu: Menu, depth: usize) {
    let mut explorer = Explorer { menu, seen: HashMap::default(), path: Vec::new(), steps: 0 };
    let began = std::time::Instant::now();
    explorer.explore(start, depth);
    let (steps, states) = (explorer.steps, explorer.seen.len());
    println!("{name}: {steps} steps, {states} states, {:?}", began.elapsed());
}

fn request(op: u64, request: Request) -> Input {
    Input::Begin { op, request }
}

const DURABLE: Input = Input::Written(Written::Durable);

/// An agent whose model asked for two calls, being dispatched `max` at a time.
fn dispatching(keep: bool, max: usize) -> World {
    let mut world = running(keep, vec![user(), assistant(&[1, 2])]);
    play(&mut world, [request(2, Request::Dispatch { max })]);
    world
}

#[test]
fn a_dispatch() {
    let menu = Menu {
        dispatch: &[2],
        interrupts: true,
        drops: true,
        stops: &[Cause::Cancelled, Cause::ShutDown],
        faults: true,
        ..Menu::default()
    };
    explore("dispatch, 2 at once", &dispatching(false, 2), menu, 7);
    explore("dispatch, 1 at once", &dispatching(false, 1), menu, 7);
}

#[test]
fn a_dispatch_with_parks() {
    let menu = Menu {
        dispatch: &[1],
        parks: true,
        drops: true,
        interrupts: true,
        stops: &[Cause::ParentFinished, Cause::ShutDown],
        ..Menu::default()
    };
    explore("parks", &dispatching(true, 2), menu, 6);
}

/// Whatever the policy does after it drops a dispatch finds every call answered.
#[test]
fn operations_after_a_dropped_dispatch_with_parks() {
    let menu = Menu {
        ops: true,
        samples: true,
        overlap: true,
        dispatch: &[1],
        stops: &[Cause::ShutDown],
        ..Menu::default()
    };
    let mut world = dispatching(true, 2);
    play(&mut world, [Input::Park { op: 3, dispatch: 2, call: 1 }, DURABLE, Input::Drop(2)]);
    explore("after a dropped dispatch", &world, menu, 5);
}

#[test]
fn a_dispatch_whose_calls_record() {
    let menu = Menu {
        records: true,
        parks: true,
        stops: &[Cause::ShutDown],
        faults: true,
        ..Menu::default()
    };
    explore("records", &dispatching(true, 0), menu, 6);
}

#[test]
fn session_operations() {
    let menu = Menu {
        ops: true,
        interrupts: true,
        drops: true,
        stops: &[Cause::Cancelled],
        faults: true,
        dispatch: &[1],
        ..Menu::default()
    };
    explore("operations", &running(false, vec![user()]), menu, 6);
}

#[test]
fn operations_that_overlap() {
    let menu = Menu {
        ops: true,
        samples: true,
        overlap: true,
        drops: true,
        stops: &[Cause::ShutDown],
        dispatch: &[1],
        ..Menu::default()
    };
    explore("overlap", &running(false, vec![user(), assistant(&[1])]), menu, 5);
    let asked = Entry::Message { message: assistant(&[1, 2]), reply: true };
    let journal = vec![asked, Entry::Parked(1), Entry::Parked(2)];
    let mut parked = World::new(true);
    play(&mut parked, [Input::Resume { op: 1, journal, seed: vec![] }, DURABLE]);
    explore("overlap with parked calls", &parked, menu, 5);
}

#[test]
fn samples() {
    let menu = Menu {
        samples: true,
        interrupts: true,
        drops: true,
        stops: &[Cause::ShutDown],
        faults: true,
        ..Menu::default()
    };
    let start = running(true, vec![user(), assistant(&[1, 2])]);
    explore("samples", &start, menu, 6);
}

#[test]
fn the_inbox() {
    let menu = Menu {
        inbox: true,
        interrupts: true,
        samples: true,
        drops: true,
        stops: &[Cause::Cancelled],
        ..Menu::default()
    };
    explore("inbox", &running(false, vec![user()]), menu, 6);
}

#[test]
fn waits_beside_a_dispatch() {
    let menu = Menu {
        inbox: true,
        interrupts: true,
        drops: true,
        overlap: true,
        stops: &[Cause::ShutDown],
        ..Menu::default()
    };
    explore("waits beside a dispatch", &dispatching(false, 1), menu, 6);
}

/// What comes between a step's reply and its dispatch finds the policy at work.
#[test]
fn waits_beside_a_step() {
    let menu = Menu {
        steps: true,
        dispatch: &[1],
        inbox: true,
        interrupts: true,
        drops: true,
        stops: &[Cause::ShutDown],
        ..Menu::default()
    };
    let mut world = running(false, vec![user()]);
    let ended = Input::ModelEnded { op: 2, reply: Some(assistant(&[1])), text: false };
    play(&mut world, [request(2, Request::Step), ended]);
    explore("waits beside a step", &world, menu, 6);
    let mut world = running(false, vec![user()]);
    let ended = Input::ModelEnded { op: 2, reply: Some(assistant(&[1])), text: false };
    play(&mut world, [request(2, Request::Call), ended, DURABLE, Input::CloseInbox]);
    explore("waits after a call, the inbox closed", &world, menu, 6);
}

#[test]
fn starts() {
    let menu = Menu {
        ops: true,
        inbox: true,
        interrupts: true,
        stops: CAUSES,
        faults: true,
        noise: true,
        ..Menu::default()
    };
    explore("start", &World::new(true), menu, 4);
    let seeds = [vec![], vec![user()], vec![assistant(&[1])], vec![user(), tool(&[1])]];
    for seed in seeds {
        let mut world = World::new(true);
        play(&mut world, [Input::Deliver, Input::Spawn { op: 1, seed }]);
        explore("spawn", &world, menu, 4);
    }
}

#[test]
fn resumes() {
    let spawned = Entry::Spawned { resumed: false };
    let entry = |message, reply| Entry::Message { message, reply };
    let checkpoint = Checkpoint {
        messages: vec![user(), assistant(&[])],
        turns: 5,
        reply: true,
        interrupted: true,
    };
    let asked = entry(assistant(&[1, 2]), true);
    let journals = [
        vec![spawned.clone(), entry(user(), false)],
        vec![spawned.clone(), asked.clone()],
        vec![spawned.clone(), asked.clone(), Entry::Parked(1)],
        vec![asked.clone(), Entry::Parked(1), Entry::Unparked(1), Entry::Parked(2)],
        vec![Entry::Checkpoint(checkpoint), asked, entry(tool(&[2]), false)],
        vec![spawned, entry(tool(&[2]), false)],
    ];
    let menu = Menu {
        ops: true,
        interrupts: true,
        dispatch: &[2],
        parks: true,
        stops: CAUSES,
        faults: true,
        ..Menu::default()
    };
    for keep in [false, true] {
        for journal in &journals {
            for seed in [vec![], vec![user()]] {
                let mut world = World::new(keep);
                let journal = journal.clone();
                play(&mut world, [Input::Resume { op: 1, journal, seed }]);
                explore("resume", &world, menu, 6);
            }
        }
    }
}

/// Inputs that mean nothing where they come change nothing, wherever that is.
#[test]
fn noise() {
    let menu = Menu {
        ops: true,
        dispatch: &[1],
        samples: true,
        inbox: true,
        stops: &[Cause::ShutDown],
        noise: true,
        ..Menu::default()
    };
    explore("noise", &running(true, vec![user(), assistant(&[1])]), menu, 5);
    explore("noise in a dispatch", &dispatching(true, 2), menu, 5);
}

/// Whatever is under way when the policy returns, the agent ends well.
#[test]
fn ends() {
    let menu = Menu {
        records: true,
        inbox: true,
        interrupts: true,
        parks: true,
        stops: &[Cause::Cancelled, Cause::ShutDown],
        faults: true,
        ..Menu::default()
    };
    let mut parked = dispatching(true, 2);
    play(&mut parked, [Input::Park { op: 3, dispatch: 2, call: 1 }, DURABLE, Input::Returned]);
    explore("end of a parked dispatch", &parked, menu, 6);
    let mut returned = running(true, vec![assistant(&[1])]);
    play(&mut returned, [Input::Record { op: 2 }, Input::Returned]);
    explore("end with a call open", &returned, menu, 6);
}
