//! Runtime introspection: live agents, the lifetime an `AgentSpawned` records, and joining
//! handles by shared reference.

mod common;

use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use common::Fault;
use common::FaultyJournal;
use common::Gate;
use common::ToolLoop;
use common::cap;
use common::policy;
use common::provider;
use futures::FutureExt;
use futures::StreamExt;
use futures::TryStreamExt;
use futures::stream::FuturesUnordered;
use harness_core::NoopJournal;
use harness_core::middleware::*;
use harness_core::*;
use harness_testing::MemoryJournal;
use harness_testing::ScriptedProvider;
use harness_testing::Step;
use serde_json::Value;
use serde_json::json;
use tokio::sync::Notify;
use tokio::sync::oneshot;

/// Runs until cancelled.
struct Wait;

#[async_trait]
impl Policy for Wait {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "Wait".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        session.cx().cancel_token().cancelled().await;
        Err(Error::Cancelled)
    }
}

/// Answers at once.
struct Done;

#[async_trait]
impl Policy for Done {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "Done".into()
    }

    async fn run(&self, _session: &mut Session) -> Result<Arc<Message>> {
        Ok(Arc::new(Message::assistant("done")))
    }
}

fn agent(policy: impl Policy + 'static) -> Agent {
    Agent::new(Arc::new(ScriptedProvider::new([])), Arc::new(policy))
}

const LIFETIMES: [Lifetime; 3] = [Lifetime::Call, Lifetime::Agent, Lifetime::Detached];

/// Spawns a waiting sub-agent of each lifetime, named after it, then holds the call until
/// released.
struct SpawnEach {
    spawned: Arc<Notify>,
    release: Arc<Notify>,
    ids: Arc<Mutex<Vec<(Lifetime, AgentId)>>>,
}

#[async_trait]
impl DynTool for SpawnEach {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "spawn".into(),
            description: "Spawn sub-agents.".into(),
            input_schema: json!({"type":"object"}),
        }
    }
    fn output_schema(&self) -> Value {
        json!({})
    }
    async fn invoke(&self, _input: Value, cx: Cx) -> Result<ToolValue, ToolError> {
        for lifetime in LIFETIMES {
            let sub = agent(Wait).name(format!("{lifetime:?}"));
            let handle = cx.spawn(sub, lifetime).execute().await?;
            self.ids.lock().unwrap().push((lifetime, handle.id()));
        }
        self.spawned.notify_one();
        self.release.notified().await;
        Ok(ToolValue::text("spawned"))
    }
}

/// Records the lineage's parent and lifetime of every spawn.
#[derive(Default)]
struct SeenSpawns(Mutex<Vec<(Option<AgentId>, Lifetime)>>);

#[async_trait]
impl Middleware<Spawn> for SeenSpawns {
    async fn handle(&self, req: SpawnReq, next: Next<Spawn>) -> Result<AgentHandle> {
        self.0.lock().unwrap().push((req.lineage().parent(), req.lifetime()));
        next.run(req).await
    }
}

#[tokio::test]
async fn live_agents_lists_each_agent_with_its_parent_name_and_lifetime() {
    let journal = Arc::new(MemoryJournal::new());
    let seen = Arc::new(SeenSpawns::default());
    let harness = Harness::builder(journal.clone()).layer_spawn(seen.clone()).build();
    let (spawned, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let ids = Arc::new(Mutex::new(Vec::new()));
    let tool = SpawnEach { spawned: spawned.clone(), release: release.clone(), ids: ids.clone() };
    let provider = Arc::new(ScriptedProvider::new([
        Step::tool_use("c1", "spawn", json!({})),
        Step::text("done"),
    ]));
    let root = Agent::new(provider, Arc::new(ToolLoop)).name("root").tool(Arc::new(tool));
    let root = harness.spawn(root).prompt("go").execute().await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), spawned.notified()).await.unwrap();

    let ids = ids.lock().unwrap().clone();
    let live = harness.live_agents();
    assert_eq!(live.len(), 4);
    assert!(live.is_sorted_by_key(|agent| agent.id));
    let entry = |id| live.iter().find(|agent| agent.id == id).unwrap();
    let listed = entry(root.id());
    assert_eq!(listed.name.as_deref(), Some("root"));
    assert_eq!((listed.lineage.parent(), listed.lifetime), (None, Lifetime::Detached));
    for (lifetime, id) in &ids {
        let listed = entry(*id);
        assert_eq!(listed.name, Some(format!("{lifetime:?}")));
        assert_eq!((listed.lineage.parent(), listed.lifetime), (Some(root.id()), *lifetime));
        assert!(!listed.waiting_for_input);
    }
    assert_eq!(Cx::for_test(&harness).live_agents().len(), 5, "a test agent is listed too");

    release.notify_one();
    root.join().await.unwrap();
    let detached = ids[2].1;
    let live: Vec<AgentId> = harness.live_agents().iter().map(|agent| agent.id).collect();
    assert_eq!(live, [detached], "an agent leaves the list once it has finished");
    harness.endpoint().cancel(detached).unwrap();

    let call = ids[0].1;
    let resumed = harness.resume(call, agent(Done)).execute().await.unwrap();
    resumed.join().await.unwrap();
    harness.shutdown().await;

    let lifetimes = |id| -> Vec<Option<Lifetime>> {
        let events = journal.events_of(id);
        let spawns = events.iter().filter_map(|event| match &**event {
            Event::AgentSpawned(spawned) => Some(spawned.lifetime),
            _ => None,
        });
        spawns.collect()
    };
    assert_eq!(lifetimes(root.id()), [Some(Lifetime::Detached)]);
    for (lifetime, id) in &ids[1..] {
        assert_eq!(lifetimes(*id), [Some(*lifetime)]);
    }
    assert_eq!(lifetimes(call), [Some(Lifetime::Call), Some(Lifetime::Detached)], "resumed");
    let mut expected = vec![(None, Lifetime::Detached)];
    expected.extend(LIFETIMES.map(|lifetime| (Some(root.id()), lifetime)));
    expected.push((Some(root.id()), Lifetime::Detached));
    let seen = seen.0.lock().unwrap().clone();
    assert_eq!(seen, expected, "spawn middleware sees the lifetime");
}

/// A journal whose appends fail, the first once released, after saying it has arrived.
struct HeldFailingJournal {
    held: std::sync::atomic::AtomicBool,
    arrived: Notify,
    release: Notify,
}

#[async_trait]
impl Journal for HeldFailingJournal {
    async fn append(&self, _events: &[Arc<Event>]) -> Result<()> {
        if self.held.swap(false, std::sync::atomic::Ordering::SeqCst) {
            self.arrived.notify_one();
            self.release.notified().await;
        }
        Err(Error::Journal("refused".into()))
    }
    fn load(&self, _agent: AgentId) -> futures::stream::BoxStream<'static, Result<Record>> {
        futures::stream::empty().boxed()
    }
    fn agents(&self) -> futures::stream::BoxStream<'static, Result<AgentId>> {
        futures::stream::empty().boxed()
    }
}

#[tokio::test]
async fn an_agent_is_not_listed_before_its_spawn_is_journaled() {
    let (arrived, release) = (Notify::new(), Notify::new());
    let journal = Arc::new(HeldFailingJournal { held: true.into(), arrived, release });
    let harness = Arc::new(Harness::builder(journal.clone()).build());
    let spawn = tokio::spawn({
        let harness = harness.clone();
        async move { harness.spawn(agent(Wait)).execute().await.map(|h| h.id()) }
    });
    journal.arrived.notified().await;
    assert!(harness.live_agents().is_empty(), "listed while its spawn is being journaled");
    journal.release.notify_one();
    assert!(matches!(spawn.await.unwrap(), Err(Error::Journal(_))));
    assert!(harness.live_agents().is_empty());
    harness.shutdown().await;
}

/// Waits for a delivery and answers it with a model call; then waits for input until woken, and
/// holds until released.
struct Inbox {
    wake: Arc<Notify>,
    woke: Arc<Notify>,
    release: Arc<Notify>,
}

#[async_trait]
impl Policy for Inbox {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "Inbox".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        let delivery = session.recv().await?;
        session.push(Message::new(Role::User, delivery.content().clone())).await?;
        let request = session.build_request().await?;
        session.call(request).await?;
        let cx = session.cx().clone();
        tokio::select! {
            _ = cx.wait_for_delivery() => return Err(Error::Failed("unexpected delivery".into())),
            _ = self.wake.notified() => {}
        }
        self.woke.notify_one();
        self.release.notified().await;
        Ok(Arc::new(Message::assistant("done")))
    }
}

async fn idle_becomes(harness: &Harness, id: AgentId, idle: bool) {
    let listed = || harness.live_agents().iter().any(|a| a.id == id && a.waiting_for_input == idle);
    tokio::time::timeout(Duration::from_secs(2), async {
        while !listed() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("idle never became {idle}"));
}

#[tokio::test]
async fn an_agent_is_idle_only_while_it_waits_for_input() {
    let harness = Harness::builder(Arc::new(MemoryJournal::new())).build();
    let (gate, opened) = oneshot::channel::<()>();
    let provider =
        Arc::new(ScriptedProvider::new([Step::text("answer").after(opened.map(|_| ()))]));
    let (wake, woke, release) =
        (Arc::new(Notify::new()), Arc::new(Notify::new()), Arc::new(Notify::new()));
    let policy = Inbox { wake: wake.clone(), woke: woke.clone(), release: release.clone() };
    let handle =
        harness.spawn(Agent::new(provider.clone(), Arc::new(policy))).execute().await.unwrap();
    let id = handle.id();
    idle_becomes(&harness, id, true).await;

    harness.endpoint().send(id, text_content("question")).unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while provider.calls() == 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap();
    let listed = harness.live_agents();
    assert!(!listed[0].waiting_for_input, "not idle during a model call");
    gate.send(()).unwrap();
    idle_becomes(&harness, id, true).await;

    wake.notify_one();
    woke.notified().await;
    assert!(!harness.live_agents()[0].waiting_for_input, "a dropped wait is no longer idle");
    release.notify_one();
    handle.join().await.unwrap();
    harness.shutdown().await;
}

/// Calls the model once and answers its reply.
struct Reply;

#[async_trait]
impl Policy for Reply {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "Reply".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        let request = session.build_request().await?;
        Ok(session.call(request).await?.message)
    }
}

#[tokio::test]
async fn handles_join_by_reference_in_the_order_agents_finish() {
    let harness = Harness::builder(Arc::new(MemoryJournal::new())).build();
    let mut gates = Vec::new();
    let mut handles = Vec::new();
    for i in 0..3 {
        let (gate, opened) = oneshot::channel::<()>();
        let step = Step::text(format!("agent {i}")).after(opened.map(|_| ()));
        let provider = Arc::new(ScriptedProvider::new([step]));
        let agent = Agent::new(provider, Arc::new(Reply));
        handles.push(harness.spawn(agent).prompt("go").execute().await.unwrap());
        gates.push(Some(gate));
    }
    let mut finished: FuturesUnordered<_> =
        handles.iter().map(|h| async move { (h.id(), h.join().await) }).collect();
    let mut order = Vec::new();
    for i in [2, 0, 1] {
        gates[i].take().unwrap().send(()).unwrap();
        let (id, reply) = finished.next().await.unwrap();
        assert_eq!(id, handles[i].id());
        assert_eq!(reply.unwrap().text(), format!("agent {i}"));
        order.push(i);
    }
    drop(finished);
    assert_eq!(order, [2, 0, 1]);

    let clone = handles[0].clone();
    assert_eq!(clone.join().await.unwrap().text(), handles[0].join().await.unwrap().text());
    let joined = handles[1].join().now_or_never().expect("a finished join returns at once");
    assert_eq!(joined.unwrap().text(), "agent 1");
    harness.shutdown().await;
}

#[tokio::test]
async fn one_clone_cancels_while_another_joins() {
    let harness = Harness::builder(Arc::new(MemoryJournal::new())).build();
    let handle = harness.spawn(agent(Wait)).execute().await.unwrap();
    let joiner = handle.clone();
    let joined = tokio::spawn(async move { joiner.join().await });
    tokio::task::yield_now().await;
    handle.cancel();
    let result = tokio::time::timeout(Duration::from_secs(2), joined).await.unwrap().unwrap();
    assert!(matches!(result, Err(Error::Cancelled)), "got: {result:?}");
    assert!(matches!(handle.join().await, Err(Error::Cancelled)));
    harness.shutdown().await;
}

/// Renames the agent it spawns, recording the name it saw before and after.
#[derive(Default)]
struct Rename(Mutex<Vec<(Option<String>, Option<String>)>>);

#[async_trait]
impl Middleware<Spawn> for Rename {
    async fn handle(&self, mut req: SpawnReq, next: Next<Spawn>) -> Result<AgentHandle> {
        let before = req.name().map(str::to_string);
        if before.is_some() {
            req.agent = req.agent.name("renamed");
        }
        self.0.lock().unwrap().push((before, req.name().map(str::to_string)));
        next.run(req).await
    }
}

#[tokio::test]
async fn a_handle_reports_the_name_the_agent_was_spawned_with() {
    let rename = Arc::new(Rename::default());
    let harness =
        Harness::builder(Arc::new(MemoryJournal::new())).layer_spawn(rename.clone()).build();
    let named = harness.spawn(agent(Done).name("original")).execute().await.unwrap();
    let unnamed = harness.spawn(agent(Done)).execute().await.unwrap();
    assert_eq!(named.name(), Some("renamed"));
    assert_eq!(named.clone().name(), Some("renamed"));
    assert_eq!(unnamed.name(), None);
    let seen = rename.0.lock().unwrap().clone();
    let original = (Some("original".to_string()), Some("renamed".to_string()));
    assert_eq!(seen, [original, (None, None)]);
    harness.shutdown().await;
}

fn tokens(input_tokens: u64) -> Usage {
    Usage { input_tokens, ..Usage::default() }
}

fn replying(text: &str, used: u64) -> Agent {
    let step = Step::text(text).usage(tokens(used));
    Agent::new(Arc::new(ScriptedProvider::new([step])), Arc::new(Reply))
}

/// Spawns a detached sub-agent whose model call waits for a gate, then answers with a model call
/// of its own.
struct SpawnDetached {
    gate: Mutex<Option<oneshot::Receiver<()>>>,
    detached: Arc<Mutex<Option<AgentHandle>>>,
}

#[async_trait]
impl Policy for SpawnDetached {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "SpawnDetached".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        let gate = self.gate.lock().unwrap().take().unwrap();
        let step = Step::text("late").usage(tokens(40)).after(gate.map(|_| ()));
        let late = Agent::new(Arc::new(ScriptedProvider::new([step])), Arc::new(Reply));
        let handle = session.cx().spawn(late, Lifetime::Detached).prompt("go").execute().await?;
        *self.detached.lock().unwrap() = Some(handle);
        Reply.run(session).await
    }
}

/// Spawns one sub-agent per input agent and joins them in turn.
struct SpawnAll(Mutex<Vec<Agent>>, Arc<Mutex<Vec<AgentId>>>);

#[async_trait]
impl DynTool for SpawnAll {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "spawn".into(),
            description: "Spawn sub-agents.".into(),
            input_schema: json!({"type":"object"}),
        }
    }
    fn output_schema(&self) -> Value {
        json!({})
    }
    async fn invoke(&self, _input: Value, cx: Cx) -> Result<ToolValue, ToolError> {
        let agents = std::mem::take(&mut *self.0.lock().unwrap());
        for agent in agents {
            let handle = cx.spawn(agent, Lifetime::Call).prompt("go").execute().await?;
            self.1.lock().unwrap().push(handle.id());
            handle.join().await?;
        }
        Ok(ToolValue::text("spawned"))
    }
}

#[tokio::test]
async fn usage_with_descendants_counts_every_sub_agent_of_this_run() {
    let harness = Harness::builder(Arc::new(MemoryJournal::new())).build();
    let (gate, opened) = oneshot::channel::<()>();
    let detached = Arc::new(Mutex::new(None));
    let spawner = SpawnDetached { gate: Mutex::new(Some(opened)), detached: detached.clone() };
    let step = Step::text("b").usage(tokens(30));
    let b = Agent::new(Arc::new(ScriptedProvider::new([step])), Arc::new(spawner));
    let ids = Arc::new(Mutex::new(Vec::new()));
    let tool = SpawnAll(Mutex::new(vec![replying("a", 20), b]), ids.clone());
    let provider = Arc::new(ScriptedProvider::new([
        Step::tool_use("c1", "spawn", json!({})).usage(tokens(10)),
        Step::text("done").usage(tokens(5)),
    ]));
    let lead = Agent::new(provider, Arc::new(ToolLoop)).tool(Arc::new(tool));
    let lead = harness.spawn(lead).prompt("go").execute().await.unwrap();
    lead.join().await.unwrap();

    assert_eq!((lead.usage().model_calls, lead.usage().tokens), (2, tokens(15)));
    let total = lead.usage_with_descendants();
    assert_eq!((total.model_calls, total.tokens), (4, tokens(65)));

    gate.send(()).unwrap();
    let late = detached.lock().unwrap().take().unwrap();
    late.join().await.unwrap();
    assert_eq!(late.usage_with_descendants(), late.usage());
    let total = lead.usage_with_descendants();
    assert_eq!((total.model_calls, total.tokens), (5, tokens(105)), "a detached grandchild counts");

    let a = ids.lock().unwrap()[0];
    let resumed = harness.resume(a, replying("again", 7)).execute().await.unwrap();
    resumed.join().await.unwrap();
    assert_eq!(resumed.usage_with_descendants().tokens, tokens(7));
    assert_eq!(lead.usage_with_descendants().tokens, tokens(105), "a resumed agent counts alone");
    harness.shutdown().await;
}

/// The agent between has finished, and nothing can read its usage any more.
#[tokio::test]
async fn usage_counts_for_an_ancestor_above_one_that_is_gone() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let (gate, opened) = oneshot::channel::<()>();
    let detached = Arc::new(Mutex::new(None));
    let spawner = SpawnDetached { gate: Mutex::new(Some(opened)), detached: detached.clone() };
    let step = Step::text("between").usage(tokens(30));
    let between = Agent::new(Arc::new(ScriptedProvider::new([step])), Arc::new(spawner));
    let spawn = SpawnAll(Mutex::new(vec![between]), Arc::default());
    let lead = Arc::new(ScriptedProvider::new([
        Step::tool_use("c1", "spawn", json!({})).usage(tokens(10)),
        Step::text("done").usage(tokens(5)),
    ]));
    let lead = Agent::new(lead, Arc::new(ToolLoop)).tool(Arc::new(spawn));
    let lead = harness.spawn(lead).prompt("go").execute().await.unwrap();
    lead.join().await.unwrap();
    gate.send(()).unwrap();
    let late = detached.lock().unwrap().take().unwrap();
    late.join().await.unwrap();
    assert_eq!(lead.usage_with_descendants().tokens, tokens(85));
}

#[derive(Default)]
struct Counts(Mutex<Vec<usize>>);

#[async_trait]
impl Middleware<Spawn> for Counts {
    async fn handle(&self, req: SpawnReq, next: Next<Spawn>) -> harness_core::Result<AgentHandle> {
        self.0.lock().unwrap().push(req.live_agent_count());
        next.run(req).await
    }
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
                let id = harness.spawn(agent(Done)).execute().await.unwrap().id();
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

/// Its finish is lost with the journal, so only its end says that it is over. The spawn is made as
/// the joiner is woken.
#[tokio::test]
async fn a_spawn_made_as_a_join_returns_does_not_count_the_agent() {
    let memory = Arc::new(MemoryJournal::new());
    let journal = FaultyJournal::new(&memory, |_, events| {
        matches!(&*events[0], Event::AgentFinished(_)).then_some(Fault::Fail)
    });
    let counts = Arc::new(Counts::default());
    let harness = Arc::new(Harness::builder(journal).layer_spawn(counts.clone()).build());
    let gate = Gate::new();
    let held = gate.clone();
    let waits = policy(move |_: &mut Session| {
        let held = held.clone();
        async move {
            held.hold().await;
            Ok(Arc::new(Message::assistant("done")))
        }
        .boxed()
    });
    let handle = harness.spawn(Agent::new(provider([]), waits)).execute().await.unwrap();
    let (told, spawned) = oneshot::channel();
    let spawning = harness.clone();
    common::run_inline(async move {
        assert!(matches!(handle.join().await, Err(Error::Journal(_))));
        let spawned = spawning.spawn(agent(Done)).execute().await;
        assert!(told.send(spawned.is_ok()).is_ok());
    });
    gate.reached().await;
    gate.open();
    assert!(spawned.await.unwrap());
    assert_eq!(*counts.0.lock().unwrap(), [1, 1]);
}

/// Whoever hears of a model call finds its usage counted.
#[test]
fn a_completed_model_call_is_counted_by_the_time_it_is_seen() {
    const ROUNDS: u64 = 500;
    common::on_a_thread("counting", || {
        let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let usage = Usage { output_tokens: 1, ..Usage::default() };
            let harness = Harness::builder(Arc::new(NoopJournal)).build();
            let mut events = harness.subscribe(cap(64));
            let calls = policy(move |session: &mut Session| {
                async move {
                    for _ in 0..ROUNDS {
                        let message = Arc::new(Message::assistant("ok"));
                        let reply = Outcome::new(message, StopReason::EndTurn, usage);
                        session.append_reply(reply).await?;
                        session.recv().await?;
                    }
                    Ok(Arc::new(Message::assistant("done")))
                }
                .boxed()
            });
            let agent = Agent::new(provider([]), calls);
            let handle = harness.spawn(agent).execute().await.unwrap();
            let me = harness.endpoint();
            for round in 1..=ROUNDS {
                loop {
                    let next = tokio::time::timeout(Duration::from_secs(5), events.next()).await;
                    if matches!(&*next.unwrap().unwrap(), Event::MessageAppended(_)) {
                        break;
                    }
                }
                assert_eq!(handle.usage().tokens.output_tokens, round);
                me.send(handle.id(), text_content("go on")).unwrap();
            }
        });
    });
}

#[tokio::test]
async fn the_usage_of_an_appended_reply_counts_though_a_sample_follows_it() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let policy = policy(move |session| {
        async move {
            let request = session.build_request().await?;
            let reply = Arc::new(Message::assistant("made elsewhere"));
            session.append_reply(Outcome::new(reply, StopReason::EndTurn, tokens(100))).await?;
            session.sample(request).await?;
            Ok(Arc::new(Message::assistant("done")))
        }
        .boxed()
    });
    let agent = Agent::new(provider([Step::text("sampled").usage(tokens(1))]), policy);
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    handle.join().await.unwrap();
    let records: Vec<Record> = journal.load(handle.id()).try_collect().await.unwrap();
    assert_eq!(harness_core::usage(records), handle.usage());
}

/// What an agent's handle and its journal say its model calls used.
async fn used(journal: &MemoryJournal, handle: &AgentHandle) -> [(u64, Usage); 2] {
    let records: Vec<Record> = journal.load(handle.id()).try_collect().await.unwrap();
    [handle.usage(), harness_core::usage(records)].map(|used| (used.model_calls, used.tokens))
}

/// `Session::append_reply`: "A model call is counted once".
#[tokio::test]
async fn a_reply_a_session_returned_is_counted_once_however_often_it_is_appended() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let kept: Arc<Mutex<Option<Outcome>>> = Arc::default();
    let keeps = kept.clone();
    let draws = policy(move |session| {
        let keeps = keeps.clone();
        async move {
            let request = session.build_request().await?;
            let (first, second) =
                tokio::join!(session.sample(request.clone()), session.sample(request));
            first?;
            let mut best = second?;
            session.append_reply(best.clone()).await?;
            best.message = Arc::new(Message::assistant("edited"));
            session.append_reply(best).await?;
            let request = session.build_request().await?;
            let called = session.call(request).await?;
            session.append_reply(called).await?;
            let last = session.last_reply().unwrap().outcome.clone();
            session.append_reply(last.clone()).await?;
            *keeps.lock().unwrap() = Some(last);
            Ok(Arc::new(Message::assistant("done")))
        }
        .boxed()
    });
    let drawn = ["first", "second", "third"].map(|text| Step::text(text).usage(tokens(10)));
    let handle = harness.spawn(Agent::new(provider(drawn), draws)).prompt("go");
    let handle = handle.execute().await.unwrap();
    handle.join().await.unwrap();
    assert_eq!(handle.snapshot().turn, 5);
    assert_eq!(used(&journal, &handle).await, [(3, tokens(30)); 2]);

    let another = policy(move |session| {
        let kept = kept.clone();
        async move {
            let kept = kept.lock().unwrap().take().unwrap();
            let own = Outcome::new(kept.message.clone(), kept.stop.clone(), kept.usage);
            session.append_reply(kept).await?;
            session.append_reply(own.clone()).await?;
            session.append_reply(own).await?;
            Ok(Arc::new(Message::assistant("done")))
        }
        .boxed()
    });
    let handle = harness.spawn(Agent::new(provider([]), another)).prompt("go");
    let handle = handle.execute().await.unwrap();
    handle.join().await.unwrap();
    assert_eq!(used(&journal, &handle).await, [(2, tokens(20)); 2]);
}

/// `Session::append_reply`: "So does appending a clone, or that of a `last_reply`", also when the
/// reply appended was made with `Outcome::new`.
#[tokio::test]
async fn an_outcome_from_outside_is_counted_once_when_it_is_appended_again_as_the_last_reply() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let appends = policy(|session| {
        async move {
            let made =
                Outcome::new(Arc::new(Message::assistant("made")), StopReason::EndTurn, tokens(10));
            session.append_reply(made).await?;
            let last = session.last_reply().unwrap().outcome.clone();
            session.append_reply(last).await?;
            Ok(Arc::new(Message::assistant("done")))
        }
        .boxed()
    });
    let handle = harness.spawn(Agent::new(provider([]), appends)).prompt("go");
    let handle = handle.execute().await.unwrap();
    handle.join().await.unwrap();
    assert_eq!(used(&journal, &handle).await, [(1, tokens(10)); 2]);
}

/// Answers its first call through the rest of the chain, and each later one with the outcome that
/// the session returned for the first.
struct Cached(Arc<Mutex<Option<Outcome>>>);

#[async_trait]
impl Middleware<ModelCall> for Cached {
    async fn handle(&self, req: ModelCallReq, next: Next<ModelCall>) -> Result<Outcome> {
        let kept = self.0.lock().unwrap().clone();
        match kept {
            Some(outcome) => Ok(outcome),
            None => next.run(req).await,
        }
    }
}

/// A call or sample completed with the outcome's usage, wherever its middleware had it from.
#[tokio::test]
async fn a_model_call_a_middleware_answers_with_an_outcome_counted_before_is_counted() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let kept: Arc<Mutex<Option<Outcome>>> = Arc::default();
    let keeps = kept.clone();
    let calls = policy(move |session| {
        let keeps = keeps.clone();
        async move {
            let request = session.build_request().await?;
            let called = session.call(request).await?;
            *keeps.lock().unwrap() = Some(called);
            let request = session.build_request().await?;
            session.sample(request.clone()).await?;
            session.call(request).await?;
            Ok(Arc::new(Message::assistant("done")))
        }
        .boxed()
    });
    let agent = Agent::new(provider([Step::text("first").usage(tokens(10))]), calls)
        .layer_model(Arc::new(Cached(kept)));
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    handle.join().await.unwrap();
    assert_eq!(used(&journal, &handle).await, [(3, tokens(30)); 2]);
}

/// The reply is the last one of both, and appending it again counts nothing in either.
#[tokio::test]
async fn a_resumed_agent_has_the_last_reply_of_the_live_one_with_its_usage() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let seen: Arc<Mutex<Vec<(String, StopReason, Usage)>>> = Arc::default();
    let agent = |resumed: bool| {
        let seen = seen.clone();
        let runs = policy(move |session| {
            let seen = seen.clone();
            async move {
                if !resumed {
                    let request = session.build_request().await?;
                    let drawn = session.sample(request).await?;
                    session.append_reply(drawn).await?;
                }
                let last = session.last_reply().unwrap().outcome.clone();
                seen.lock().unwrap().push((last.message.text(), last.stop.clone(), last.usage));
                session.append_reply(last).await?;
                Ok(Arc::new(Message::assistant("done")))
            }
            .boxed()
        });
        Agent::new(provider([Step::text("drawn").usage(tokens(10))]), runs)
    };
    let live = harness.spawn(agent(false)).prompt("go").execute().await.unwrap();
    live.join().await.unwrap();
    let resumed = harness.resume(live.id(), agent(true)).execute().await.unwrap();
    resumed.join().await.unwrap();
    let last = ("drawn".to_string(), StopReason::EndTurn, tokens(10));
    assert_eq!(*seen.lock().unwrap(), [last.clone(), last]);
    assert_eq!(resumed.usage().model_calls, 0);
    let [_, journaled] = used(&journal, &live).await;
    assert_eq!(journaled, (1, tokens(10)));
}
