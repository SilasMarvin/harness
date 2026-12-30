//! What a long run leaves behind. Memory is counted by a global allocator, so this has a process of
//! its own.

mod common;

use std::alloc::GlobalAlloc;
use std::alloc::Layout;
use std::alloc::System;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicIsize;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering::Relaxed;

use async_trait::async_trait;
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

/// Answers every call with a tool use that has an id of its own, as a structured answer does.
#[derive(Default)]
struct Classifies(AtomicUsize);

#[async_trait]
impl Middleware<ModelCall> for Classifies {
    async fn handle(&self, _: ModelCallReq, _: Next<ModelCall>) -> harness_core::Result<Outcome> {
        let id = format!("toolu_{:024}", self.0.fetch_add(1, Relaxed));
        let input = serde_json::json!({"label": "ok"});
        let answer = ToolUse { id, name: "classify".into(), input };
        let message = Message::new(Role::Assistant, vec![Block::from(answer)]);
        Ok(Outcome::new(Arc::new(message), StopReason::ToolUse, Usage::default()))
    }
}

/// A sample never enters the history, so an agent that samples for as long as it lives holds
/// nothing of the replies it dropped.
#[test]
fn samples_answered_with_a_tool_use_leave_nothing_behind() {
    const ROUNDS: usize = 5_000;
    let marks: Arc<Mutex<Vec<isize>>> = Arc::default();
    let marked = marks.clone();
    let samples = policy(move |session| {
        let marks = marked.clone();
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
    let agent =
        Agent::new(common::provider([]), samples).layer_model(Arc::new(Classifies::default()));
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    rt.block_on(async {
        let harness = Harness::builder(Arc::new(NoopJournal)).build();
        let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
        handle.join().await.unwrap();
    });
    let marks = marks.lock().unwrap();
    let grown = (marks[1] - marks[0]) as f64 / ROUNDS as f64;
    assert!(grown < 8.0, "each sample leaves {grown} bytes");
}
