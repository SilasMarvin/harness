//! The count of live agents a spawn sees.

mod common;

use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use common::cap;
use common::policy;
use common::provider;
use futures::FutureExt;
use futures::StreamExt;
use harness_core::Agent;
use harness_core::AgentHandle;
use harness_core::Event;
use harness_core::Harness;
use harness_core::Message;
use harness_core::NoopJournal;
use harness_core::middleware::Middleware;
use harness_core::middleware::Next;
use harness_core::middleware::Spawn;
use harness_core::middleware::SpawnReq;

#[derive(Default)]
struct Counts(Mutex<Vec<usize>>);

#[async_trait]
impl Middleware<Spawn> for Counts {
    async fn handle(&self, req: SpawnReq, next: Next<Spawn>) -> harness_core::Result<AgentHandle> {
        self.0.lock().unwrap().push(req.live_agent_count());
        next.run(req).await
    }
}

fn answers() -> Agent {
    Agent::new(provider([]), policy(|_| async { Ok(Arc::new(Message::assistant("done"))) }.boxed()))
}

/// `SpawnReq::live_agent_count`: "Live agents in this runtime, counting the one being spawned." The
/// agent whose end was published is live no more, and `Harness::live_agents` says so.
#[test]
fn a_spawn_made_on_an_agents_end_does_not_count_it() {
    const ROUNDS: usize = 500;
    let counts = Arc::new(Counts::default());
    let seen = counts.clone();
    common::on_a_thread("spawning", move || {
        let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let harness = Harness::builder(Arc::new(NoopJournal)).layer_spawn(seen).build();
            let mut events = harness.subscribe(cap(64));
            for _ in 0..ROUNDS {
                let id = harness.spawn(answers()).execute().await.unwrap().id();
                loop {
                    let next = events.next();
                    let event = tokio::time::timeout(Duration::from_secs(5), next).await.unwrap();
                    if matches!(&*event.unwrap(), Event::AgentFinished(e) if e.agent == id) {
                        break;
                    }
                }
                assert!(harness.live_agents().is_empty());
            }
        });
    });
    let counts = counts.0.lock().unwrap();
    let wrong = counts.iter().filter(|count| **count != 1).count();
    assert_eq!(wrong, 0, "of {ROUNDS} spawns while no agent was live, {wrong} counted another");
}
