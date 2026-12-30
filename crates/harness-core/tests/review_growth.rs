//! Review findings: what grows without bound over a long run of one agent. Each test fails on
//! 74b2c2f. Memory is counted by a global allocator, so they are in a file of their own.

mod common;

use std::alloc::GlobalAlloc;
use std::alloc::Layout;
use std::alloc::System;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicIsize;
use std::sync::atomic::Ordering::Relaxed;

use async_trait::async_trait;
use common::ONE;
use common::ok_tool;
use common::policy;
use futures::FutureExt;
use harness_core::Agent;
use harness_core::Block;
use harness_core::Harness;
use harness_core::Message;
use harness_core::ModelParams;
use harness_core::ModelRequest;
use harness_core::NoopJournal;
use harness_core::Outcome;
use harness_core::Role;
use harness_core::StopReason;
use harness_core::ToolUse;
use harness_core::Usage;
use harness_core::middleware::Middleware;
use harness_core::middleware::ModelCall;
use harness_core::middleware::ModelCallReq;
use harness_core::middleware::Next;

struct Counting;

static LIVE: AtomicIsize = AtomicIsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        LIVE.fetch_add(layout.size() as isize, Relaxed);
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, at: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size() as isize, Relaxed);
        unsafe { System.dealloc(at, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// Tests here run one at a time, as they share the count.
static ALONE: Mutex<()> = Mutex::new(());

/// Answers every call without a provider.
struct Answers;

#[async_trait]
impl Middleware<ModelCall> for Answers {
    async fn handle(&self, _: ModelCallReq, _: Next<ModelCall>) -> harness_core::Result<Outcome> {
        let message = Arc::new(Message::assistant("ok"));
        Ok(Outcome::new(message, StopReason::EndTurn, Usage::default()))
    }
}

/// How many bytes each round of a policy's leaves behind.
fn growth(rounds: usize, agent: impl Fn(Arc<Mutex<Vec<isize>>>) -> Agent) -> f64 {
    let _alone = ALONE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    rt.block_on(async {
        let harness = Harness::builder(Arc::new(NoopJournal)).build();
        let marks: Arc<Mutex<Vec<isize>>> = Arc::default();
        let handle = harness.spawn(agent(marks.clone())).prompt("go").execute().await.unwrap();
        handle.join().await.unwrap();
        let marks = marks.lock().unwrap();
        (marks[1] - marks[0]) as f64 / rounds as f64
    })
}

/// `View::show` adds a node to a linked list for each sample, which only a `&mut self` method
/// takes down again.
#[test]
fn samples_leave_nothing_behind() {
    const ROUNDS: usize = 2_000;
    let grown = growth(ROUNDS, |marks| {
        let samples = policy(move |session| {
            let marks = marks.clone();
            async move {
                let request = ModelRequest {
                    messages: session.history().to_vec(),
                    tools: Vec::new(),
                    params: ModelParams::default(),
                };
                session.sample(request.clone()).await?;
                marks.lock().unwrap().push(LIVE.load(Relaxed));
                for _ in 0..ROUNDS {
                    session.sample(request.clone()).await?;
                }
                marks.lock().unwrap().push(LIVE.load(Relaxed));
                Ok(Arc::new(Message::assistant("done")))
            }
            .boxed()
        });
        Agent::new(common::provider([]), samples).layer_model(Arc::new(Answers))
    });
    assert!(grown < 8.0, "each sample leaves {grown} bytes");
}

/// `Ids` keeps the id of every tool use the agent ever had, also once a checkpoint removed it.
#[test]
fn tool_uses_a_checkpoint_removed_leave_nothing_behind() {
    const ROUNDS: usize = 5_000;
    let grown = growth(ROUNDS, |marks| {
        let compacts = policy(move |session| {
            let marks = marks.clone();
            async move {
                for round in 0..=ROUNDS {
                    // As long as the ids providers give.
                    let id = format!("toolu_{round:024}");
                    let call = ToolUse { id, name: "ok".into(), input: serde_json::json!({}) };
                    let message = Message::new(Role::Assistant, vec![Block::from(call)]);
                    session.push(message).await?;
                    session.dispatch(ONE).await?;
                    session.checkpoint_context(vec![Arc::new(Message::user("summary"))]).await?;
                    if round == 0 || round == ROUNDS {
                        marks.lock().unwrap().push(LIVE.load(Relaxed));
                    }
                }
                Ok(Arc::new(Message::assistant("done")))
            }
            .boxed()
        });
        Agent::new(common::provider([]), compacts).tool(ok_tool())
    });
    assert!(grown < 8.0, "each tool use leaves {grown} bytes");
}

/// The bus forgets a dropped subscription only when the next event is emitted, so those made and
/// dropped while the agents are idle add up.
#[test]
fn subscriptions_dropped_while_nothing_happens_leave_nothing_behind() {
    const ROUNDS: usize = 5_000;
    let _alone = ALONE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let before = LIVE.load(Relaxed);
    for _ in 0..ROUNDS {
        drop(harness.subscribe(ONE));
    }
    let grown = (LIVE.load(Relaxed) - before) as f64 / ROUNDS as f64;
    assert!(grown < 8.0, "each subscription leaves {grown} bytes");
}
