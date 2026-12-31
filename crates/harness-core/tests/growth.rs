//! What a long run leaves behind: nothing that grows with its length, but for the history. Memory
//! is counted by a global allocator, so these tests have a process of their own.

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
use common::ONE;
use common::drop_after;
use common::ok_tool;
use common::policy;
use common::tool;
use futures::FutureExt;
use futures::StreamExt;
use futures::stream::BoxStream;
use harness_core::Agent;
use harness_core::AgentId;
use harness_core::Block;
use harness_core::Delta;
use harness_core::Event;
use harness_core::Harness;
use harness_core::Journal;
use harness_core::Lifetime;
use harness_core::Message;
use harness_core::ModelParams;
use harness_core::ModelRequest;
use harness_core::NoopJournal;
use harness_core::Outcome;
use harness_core::Policy;
use harness_core::Provider;
use harness_core::ProviderEvent;
use harness_core::Record;
use harness_core::Role;
use harness_core::StopReason;
use harness_core::ToolSet;
use harness_core::ToolUse;
use harness_core::Usage;
use harness_core::event::CustomEvent;
use harness_core::middleware::Middleware;
use harness_core::middleware::ModelCall;
use harness_core::middleware::ModelCallReq;
use harness_core::middleware::Next;
use harness_core::text_content;
use tokio::sync::Notify;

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
    growth_with(Arc::new(NoopJournal), rounds, agent)
}

fn growth_with(
    journal: Arc<dyn Journal>,
    rounds: usize,
    agent: impl Fn(Arc<Mutex<Vec<isize>>>) -> Agent,
) -> f64 {
    let _alone = ALONE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    rt.block_on(async {
        let harness = Harness::builder(journal).build();
        let marks: Arc<Mutex<Vec<isize>>> = Arc::default();
        let handle = harness.spawn(agent(marks.clone())).prompt("go").execute().await.unwrap();
        handle.join().await.unwrap();
        let marks = marks.lock().unwrap();
        (marks[1] - marks[0]) as f64 / rounds as f64
    })
}

/// The session lends out what it shows while it samples, so it cannot take any of it down.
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

/// Each refused message has several ids, so their number passes any given one.
#[test]
fn messages_refused_leave_nothing_behind() {
    const ROUNDS: usize = 5_000;
    let grown = growth(ROUNDS, |marks| {
        let refused = policy(move |session| {
            let marks = marks.clone();
            async move {
                for round in 0..=ROUNDS {
                    let calls = (0..3).map(|call| {
                        let (id, name) = (format!("toolu_{call}_{round:022}"), "ok".into());
                        Block::from(ToolUse { id, name, input: serde_json::json!({}) })
                    });
                    let message = Message::new(Role::User, calls.collect());
                    assert!(session.push(message).await.is_err());
                    if round == 100 || round == ROUNDS {
                        marks.lock().unwrap().push(LIVE.load(Relaxed));
                    }
                }
                Ok(Arc::new(Message::assistant("done")))
            }
            .boxed()
        });
        Agent::new(common::provider([]), refused)
    });
    assert!(grown < 8.0, "each refused message leaves {grown} bytes");
}

/// Each call has a scope, inside that of the call it was made from.
#[test]
fn tool_calls_made_from_tool_calls_leave_nothing_behind() {
    const ROUNDS: usize = 2_000;
    let grown = growth(ROUNDS, |marks| {
        let outer = tool("outer", |_, cx| {
            async move {
                let tools = Arc::new(ToolSet::new(vec![ok_tool()]).unwrap());
                cx.invoke_tool(tools, "ok", serde_json::json!({})).await
            }
            .boxed()
        });
        let invokes = policy(move |session| {
            let marks = marks.clone();
            async move {
                let tools = session.tools().clone();
                for round in 0..=ROUNDS {
                    let input = serde_json::json!({});
                    session.cx().invoke_tool(tools.clone(), "outer", input).await.unwrap();
                    if round == 0 || round == ROUNDS {
                        marks.lock().unwrap().push(LIVE.load(Relaxed));
                    }
                }
                Ok(Arc::new(Message::assistant("done")))
            }
            .boxed()
        });
        Agent::new(common::provider([]), invokes).tool(outer)
    });
    assert!(grown < 8.0, "each call leaves {grown} bytes");
}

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

/// Answers with a text of its own, which it streams, and asks for nothing.
struct Streams;

impl Provider for Streams {
    fn model(&self) -> &str {
        "streams"
    }
    fn complete(&self, _: ModelRequest) -> BoxStream<'static, ProviderEvent> {
        let text = "x".repeat(500);
        let content = text_content(text.clone());
        let (stop, usage) = (StopReason::EndTurn, Usage::default());
        futures::stream::iter([
            ProviderEvent::Delta(Delta::Text(text)),
            ProviderEvent::Done { content, stop, usage },
        ])
        .boxed()
    }
}

/// A journal whose appends take a while.
struct Slow;

#[async_trait]
impl Journal for Slow {
    async fn append(&self, _: &[Arc<Event>]) -> harness_core::Result<()> {
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
        Ok(())
    }
    fn load(&self, _: AgentId) -> BoxStream<'static, harness_core::Result<Record>> {
        futures::stream::empty().boxed()
    }
    fn agents(&self) -> BoxStream<'static, harness_core::Result<AgentId>> {
        futures::stream::empty().boxed()
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Mark;

impl CustomEvent for Mark {
    const KIND: &'static str = "test.mark";
}

/// The agent never has a moment without a write to make, and gives up every other sample as its
/// reply is being written.
fn growth_while_writing(rounds: usize, agent: impl Fn(Arc<dyn Policy>) -> Agent) -> f64 {
    growth_with(Arc::new(Slow), rounds, |marks| {
        let samples = policy(move |session| {
            let marks = marks.clone();
            async move {
                let cx = session.cx().clone();
                let writes = futures::future::try_join_all((0..3).map(|_| async {
                    loop {
                        cx.record(&Mark).await?;
                    }
                }));
                let samples = async {
                    for round in 0..=rounds {
                        let request = ModelRequest {
                            messages: Vec::new(),
                            tools: Vec::new(),
                            params: ModelParams::default(),
                        };
                        let polls = if round % 2 == 0 { usize::MAX } else { 6 };
                        drop_after(polls, session.sample(request)).await.transpose()?;
                        if round == 100 || round == rounds {
                            marks.lock().unwrap().push(LIVE.load(Relaxed));
                        }
                    }
                    Ok(Arc::new(Message::assistant("done")))
                };
                tokio::select! {
                    written = writes => written.map(|_: Vec<()>| unreachable!("they never end")),
                    done = samples => done,
                }
            }
            .boxed()
        });
        agent(samples)
    })
}

#[test]
fn samples_leave_nothing_behind_while_the_agent_always_writes() {
    let grown = growth_while_writing(1_000, |samples| Agent::new(Arc::new(Streams), samples));
    assert!(grown < 8.0, "each sample leaves {grown} bytes");
}

#[test]
fn tool_uses_of_samples_leave_nothing_behind_while_the_agent_always_writes() {
    let grown = growth_while_writing(5_000, |samples| {
        Agent::new(common::provider([]), samples).layer_model(Arc::new(Classifies::default()))
    });
    assert!(grown < 8.0, "each sample leaves {grown} bytes");
}

/// An agent that calls the model once and spawns the next, `left` times more. The last says so and
/// lives on.
fn relay(left: usize, last: Arc<Notify>) -> Agent {
    let runs = policy(move |session| {
        let last = last.clone();
        async move {
            let request = session.build_request().await?;
            let outcome = session.call(request).await?;
            if left == 0 {
                last.notify_one();
                session.recv().await?;
            } else {
                let next = relay(left - 1, last);
                session.cx().spawn(next, Lifetime::Detached).prompt("go").execute().await?;
            }
            Ok(outcome.message)
        }
        .boxed()
    });
    Agent::new(Arc::new(Streams), runs)
}

/// The usage each had is read by nobody once it has finished. Its descendants keep nothing of it
/// but its id, which is in their lineage.
#[test]
fn detached_agents_that_spawn_the_next_leave_nothing_behind() {
    const ROUNDS: usize = 1_000;
    let _alone = ALONE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let grown = rt.block_on(async {
        let harness = Harness::builder(Arc::new(NoopJournal)).build();
        let last = Arc::new(Notify::new());
        harness.spawn(relay(10, last.clone())).prompt("go").execute().await.unwrap();
        last.notified().await;
        let before = LIVE.load(Relaxed);
        harness.spawn(relay(ROUNDS, last.clone())).prompt("go").execute().await.unwrap();
        last.notified().await;
        (LIVE.load(Relaxed) - before) as f64 / ROUNDS as f64
    });
    assert!(grown < 100.0, "each agent leaves {grown} bytes");
}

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
        Agent::new(common::provider([]), samples).layer_model(Arc::new(Classifies::default()))
    });
    assert!(grown < 8.0, "each sample leaves {grown} bytes");
}

/// Nothing is written for a message that is refused.
#[test]
fn refused_tool_uses_leave_nothing_behind() {
    const ROUNDS: usize = 5_000;
    let grown = growth(ROUNDS, |marks| {
        let pushes = policy(move |session| {
            let marks = marks.clone();
            async move {
                for round in 0..=ROUNDS {
                    let id = format!("toolu_{round:024}");
                    let call = ToolUse { id, name: "ok".into(), input: serde_json::json!({}) };
                    let twice = vec![Block::from(call.clone()), Block::from(call)];
                    let pushed = session.push(Message::new(Role::Assistant, twice)).await;
                    assert!(pushed.is_err(), "two of its tool uses share an id");
                    if round == 0 || round == ROUNDS {
                        marks.lock().unwrap().push(LIVE.load(Relaxed));
                    }
                }
                Ok(Arc::new(Message::assistant("done")))
            }
            .boxed()
        });
        Agent::new(common::provider([]), pushes)
    });
    assert!(grown < 8.0, "each refused message leaves {grown} bytes");
}
