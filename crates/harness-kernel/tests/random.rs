//! Long random lives, from fixed seeds, with everything allowed at once.

mod common;

use common::play::CAUSES;
use common::play::Menu;
use common::play::choices;
use common::play::user;
use common::world::World;
use harness_kernel::*;

/// Marsaglia's xorshift64.
struct Random(u64);

impl Random {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 16) as usize % n
    }
}

const MENU: Menu = Menu {
    ops: true,
    samples: true,
    dispatch: &[1, 2],
    parks: true,
    records: true,
    inbox: true,
    interrupts: true,
    drops: true,
    stops: CAUSES,
    faults: true,
    overlap: true,
    noise: true,
};

/// Whether `input` ends the life, or most of what it can do.
fn ends(input: &Input) -> bool {
    matches!(
        input,
        Input::Stop(_)
            | Input::Returned
            | Input::CloseInbox
            | Input::Written(Written::Failed | Written::AlreadyJournaled)
            | Input::Reread(None | Some(Reread { first: 8, .. } | Reread { later: 2, .. }))
    )
}

fn answers(input: &Input) -> bool {
    matches!(
        input,
        Input::Written(Written::Durable)
            | Input::Recovered(_)
            | Input::ContextEnded { .. }
            | Input::ModelEnded { .. }
            | Input::CallEnded { .. }
            | Input::ChildrenClosed
    )
}

/// Live once, then resume the journal it left if it is worth it. Returns the inputs fed.
fn live(seed: u64, steps: usize) -> usize {
    let mut random = Random(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let keep = random.below(2) == 0;
    let mut journal = Vec::new();
    let mut fed = 0;
    for _ in 0..3 {
        let mut world = World::new(keep);
        let given = if random.below(2) == 0 { vec![user()] } else { vec![] };
        let mut next = if journal.is_empty() {
            Input::Spawn { op: 1, seed: given }
        } else {
            Input::Resume { op: 1, first: 7, journal, seed: given }
        };
        let mut path = Vec::new();
        for step in 0..steps {
            fed += 1;
            path.push(next.clone());
            let checked = match world.feed(next) {
                // Costly, so not after every step.
                Ok(()) if step % 16 == 0 => world.check_progress(step),
                checked => checked,
            };
            if let Err(fault) = checked {
                let from = path.len().saturating_sub(40);
                let told: Vec<String> = path[from..].iter().map(|i| format!("  {i:?}")).collect();
                panic!("seed {seed}, {fault}\nafter\n{}\nin {world:?}", told.join("\n"));
            }
            if world.over {
                break;
            }
            let mut inputs = choices(&world, &MENU);
            if inputs.iter().any(|i| !ends(i)) && random.below(steps / 4) != 0 {
                inputs.retain(|i| !ends(i));
            }
            // As often as not, what the kernel waits for.
            if inputs.iter().any(answers) && random.below(2) == 0 {
                inputs.retain(answers);
            }
            next = inputs.swap_remove(random.below(inputs.len()));
        }
        journal = world.journal;
        if journal.is_empty() {
            break;
        }
    }
    fed
}

fn lives(seeds: std::ops::Range<u64>, steps: usize) {
    let began = std::time::Instant::now();
    let fed: usize = seeds.map(|seed| live(seed, steps)).sum();
    println!("{fed} inputs in {:?}", began.elapsed());
    assert!(fed > 50_000, "only {fed} inputs");
}

#[test]
fn short_lives() {
    lives(0..3000, 40);
}

#[test]
fn long_lives() {
    lives(10_000..10_250, 400);
}

#[test]
fn very_long_lives() {
    lives(20_000..20_050, 1200);
}
