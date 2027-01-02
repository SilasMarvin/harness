mod common;

use std::num::NonZeroU32;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use common::Recorder;
use futures::TryStreamExt;
use harness_core::Agent;
use harness_core::AgentId;
use harness_core::Cx;
use harness_core::DynTool;
use harness_core::Error;
use harness_core::Harness;
use harness_core::Journal;
use harness_core::Lifetime;
use harness_core::Limit;
use harness_core::Message;
use harness_core::NoopJournal;
use harness_core::Outcome;
use harness_core::Policy;
use harness_core::Role;
use harness_core::Session;
use harness_core::StopReason;
use harness_core::ToolError;
use harness_core::ToolSpec;
use harness_core::ToolValue;
use harness_core::Usage;
use harness_core::middleware::Middleware;
use harness_core::middleware::ModelCall;
use harness_core::middleware::ModelCallReq;
use harness_core::middleware::Next;
use harness_core::render_text;
use harness_middleware::Budget;
use harness_middleware::TurnLimit;
use harness_middleware::TurnWarning;
use harness_policies::Chat;
use harness_policies::OnMaxTokens;
use harness_policies::OnRefused;
use harness_policies::Service;
use harness_policies::Turns;
use harness_testing::EchoTool;
use harness_testing::MemoryJournal;
use harness_testing::ScriptedProvider;
use harness_testing::Step;
use serde_json::Value;
use serde_json::json;

fn usage(input: u64, output: u64) -> Usage {
    Usage { input_tokens: input, output_tokens: output, ..Usage::default() }
}

fn is_exceeded<T>(result: &harness_core::Result<T>, limit: Limit) -> bool {
    matches!(result, Err(Error::BudgetExceeded { limit: what, .. }) if *what == limit)
}

#[tokio::test(flavor = "multi_thread")]
async fn turn_limit_is_inclusive() {
    let provider = Arc::new(ScriptedProvider::new([Step::text("ok")]));
    let agent =
        Agent::new(provider, Arc::new(Chat::new(turns()))).layer_model(Arc::new(TurnLimit::new(1)));
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let result = harness.spawn(agent).prompt("go").execute().await;
    let result = result.unwrap().join().await;
    assert!(result.is_ok(), "the first turn with a limit of 1 must succeed: {:?}", result.err());
}

#[tokio::test(flavor = "multi_thread")]
async fn turn_limit_rejects_the_call_after_the_limit_before_it_runs() {
    let provider = Arc::new(ScriptedProvider::new([
        Step::tool_use("c1", "ghost", json!({})),
        Step::text("done"),
    ]));
    let agent = Agent::new(provider.clone(), Arc::new(Chat::new(turns())))
        .layer_model(Arc::new(TurnLimit::new(1)));
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    let result = handle.join().await;
    assert!(is_exceeded(&result, Limit::Turns), "got: {result:?}");
    assert_eq!(provider.calls(), 1, "the rejected call must not reach the provider");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_per_run_cap_and_a_lifetime_cap_report_different_limits() {
    let steps = || {
        Arc::new(ScriptedProvider::new([
            Step::tool_use("c1", "echo", json!({"text": "hi"})),
            Step::text("done"),
        ]))
    };
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let per_run = Turns { max_turns: NonZeroU32::new(1), ..turns() };
    let agent = Agent::new(steps(), Arc::new(Chat::new(per_run))).tool(Arc::new(EchoTool));
    let result = harness.spawn(agent).prompt("go").execute().await.unwrap().join().await;
    assert!(is_exceeded(&result, Limit::TurnsPerLoop), "got: {result:?}");

    let agent = Agent::new(steps(), Arc::new(Chat::new(turns())))
        .tool(Arc::new(EchoTool))
        .layer_model(Arc::new(TurnLimit::new(1)));
    let result = harness.spawn(agent).prompt("go").execute().await.unwrap().join().await;
    assert!(is_exceeded(&result, Limit::Turns), "got: {result:?}");
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn turn_limit_counts_turns_from_before_a_resume() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal).build();
    let agent = |provider| {
        Agent::new(provider, Arc::new(Chat::new(turns()))).layer_model(Arc::new(TurnLimit::new(1)))
    };

    let first = harness.spawn(agent(Arc::new(ScriptedProvider::new([Step::text("one")]))));
    let first = first.prompt("go").execute().await.unwrap();
    let id = first.id();
    first.join().await.unwrap();

    let provider = Arc::new(ScriptedProvider::new([Step::text("two")]));
    let resumed =
        harness.resume(id, agent(provider.clone())).prompt("again").execute().await.unwrap();
    let result = resumed.join().await;
    assert!(is_exceeded(&result, Limit::Turns), "got: {result:?}");
    assert_eq!(provider.calls(), 0);
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn turn_limit_counts_each_agent_separately() {
    let limit = Arc::new(TurnLimit::new(1));
    let harness = Harness::builder(Arc::new(NoopJournal)).layer_model(limit).build();
    for _ in 0..3 {
        let agent = Agent::new(
            Arc::new(ScriptedProvider::new([Step::text("ok")])),
            Arc::new(Chat::new(turns())),
        );
        let result = harness.spawn(agent).prompt("go").execute().await.unwrap().join().await;
        assert!(result.is_ok(), "each agent gets its own turn: {:?}", result.err());
    }
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn turn_warnings_go_into_the_history_before_each_of_the_last_turns() {
    let provider = Arc::new(ScriptedProvider::new([
        Step::tool_use("c1", "echo", json!({"text": "a"})),
        Step::tool_use("c2", "echo", json!({"text": "b"})),
        Step::text("done"),
    ]));
    let warning = TurnWarning::new(3, 2, |left| format!("{left} turns left"));
    let agent = Agent::new(provider.clone(), Arc::new(Chat::new(turns())))
        .tool(Arc::new(EchoTool))
        .layer_context(Arc::new(warning));
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    handle.join().await.unwrap();

    let notes: Vec<Option<String>> = provider
        .requests()
        .iter()
        .map(|request| request.messages.last().filter(|m| m.role == Role::System).map(|m| m.text()))
        .collect();
    assert_eq!(notes, [None, Some("2 turns left".into()), Some("1 turns left".into())]);
    let history = handle.snapshot().history.clone();
    let kept: Vec<String> =
        history.iter().filter(|m| m.role == Role::System).map(|m| m.text()).collect();
    assert_eq!(kept, ["2 turns left", "1 turns left"]);
    harness.shutdown().await;
}

/// Builds every request twice, and one more after a call that failed.
struct BuildsTwice;

#[async_trait]
impl harness_core::Policy for BuildsTwice {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "BuildsTwice".into()
    }

    async fn run(
        &self,
        session: &mut harness_core::Session,
    ) -> harness_core::Result<Arc<harness_core::Message>> {
        loop {
            session.build_request().await?;
            let request = session.build_request().await?;
            let Ok(outcome) = session.call(request).await else { continue };
            if outcome.stop != StopReason::Pause {
                return Ok(outcome.message);
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_turn_gets_one_warning_and_a_paused_reply_none() {
    let provider = Arc::new(ScriptedProvider::new([
        Step::error("no"),
        Step::text("hold on").stop(StopReason::Pause),
        Step::text("done"),
        Step::text("more"),
    ]));
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let warning = Arc::new(TurnWarning::new(3, 3, |left| format!("{left} left")));
    let agent =
        || Agent::new(provider.clone(), Arc::new(BuildsTwice)).layer_context(warning.clone());
    let handle = harness.spawn(agent()).prompt("go").execute().await.unwrap();
    handle.join().await.unwrap();
    let resumed = harness.resume(handle.id(), agent()).prompt("on").execute().await.unwrap();
    resumed.join().await.unwrap();
    let history: Vec<String> = resumed.snapshot().history.iter().map(|m| m.text()).collect();
    assert_eq!(history, ["go", "3 left", "hold on", "done", "on", "1 left", "more"]);
    harness.shutdown().await;
}

/// Calls the model once, then samples it twice, and finishes with the second sample.
struct SamplesAfterATurn;

#[async_trait::async_trait]
impl harness_core::Policy for SamplesAfterATurn {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "SamplesAfterATurn".into()
    }

    async fn run(
        &self,
        session: &mut harness_core::Session,
    ) -> harness_core::Result<Arc<harness_core::Message>> {
        let request = session.build_request().await?;
        session.call(request.clone()).await?;
        session.sample(request.clone()).await?;
        Ok(session.sample(request).await?.message)
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn turn_limit_leaves_samples_alone() {
    let provider =
        Arc::new(ScriptedProvider::new([Step::text("a"), Step::text("b"), Step::text("c")]));
    let agent = Agent::new(provider.clone(), Arc::new(SamplesAfterATurn))
        .layer_model(Arc::new(TurnLimit::new(1)));
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let result = harness.spawn(agent).prompt("go").execute().await.unwrap().join().await;
    assert_eq!(result.unwrap().text(), "c", "a sample is no turn, so none is refused");
    assert_eq!(provider.calls(), 3);
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn tokens_count_cached_input() {
    let usage = Usage {
        input_tokens: 1,
        output_tokens: 1,
        cache_read_input_tokens: 50,
        cache_creation_input_tokens: 50,
        cache_creation_1h_input_tokens: 0,
    };
    let provider = Arc::new(ScriptedProvider::new(vec![Step::text("ok").usage(usage)]));
    let budget = Arc::new(Budget::new().max_total_tokens(100, 0));
    let agent = Agent::new(provider, Arc::new(Chat::new(turns()))).layer_model(budget.clone());
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    handle.join().await.expect("the call that crosses the limit keeps its reply");
    assert_eq!(budget.tokens_spent(), 102, "cached input counts");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_call_that_exceeds_keeps_its_reply_and_later_calls_are_rejected() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let budget = Arc::new(Budget::new().max_total_tokens(100, 0));
    let terminal = Recorder::with_usage(usage(40, 20));
    let call = || common::call(&harness, budget.clone(), terminal.clone(), common::request(vec![]));

    assert!(call().await.is_ok());
    assert_eq!(budget.tokens_spent(), 60);

    let over = call().await;
    assert!(over.is_ok(), "the provider billed the call, so its reply is kept: {:?}", over.err());
    assert_eq!(budget.tokens_spent(), 120);
    assert_eq!(terminal.calls(), 2);

    let rejected = call().await;
    assert!(is_exceeded(&rejected, Limit::Tokens), "got: {:?}", rejected.err());
    assert_eq!(terminal.calls(), 2, "an exhausted budget rejects calls before they run");
    assert_eq!(budget.tokens_spent(), 120);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_call_that_exactly_reaches_the_limit_succeeds_and_exhausts_it() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let budget = Arc::new(Budget::new().max_total_tokens(60, 0));
    let terminal = Recorder::with_usage(usage(40, 20));
    let call = || common::call(&harness, budget.clone(), terminal.clone(), common::request(vec![]));

    assert!(call().await.is_ok());
    assert!(is_exceeded(&call().await, Limit::Tokens));
    assert_eq!(terminal.calls(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn token_counts_saturate_instead_of_wrapping() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let budget = Arc::new(Budget::new().max_total_tokens(u64::MAX, 0));
    let huge = Usage { cache_read_input_tokens: u64::MAX - 1, ..usage(1, 1) };
    assert_eq!(huge.total_input(), u64::MAX);
    let terminal = Recorder::with_usage(usage(u64::MAX - 1, 0));
    let call = || common::call(&harness, budget.clone(), terminal.clone(), common::request(vec![]));

    assert!(call().await.is_ok());
    assert!(call().await.is_ok());
    assert_eq!(budget.tokens_spent(), u64::MAX);
    assert!(is_exceeded(&call().await, Limit::Tokens), "a saturated count stays exhausted");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn concurrent_calls_commit_every_token() {
    const CALLS: u64 = 200;
    let harness = Arc::new(Harness::builder(Arc::new(NoopJournal)).build());
    let budget = Arc::new(Budget::new().max_total_tokens(u64::MAX, 0));
    let terminal = Recorder::with_usage(usage(3, 4));
    let start = Arc::new(tokio::sync::Barrier::new(CALLS as usize));

    let mut calls = tokio::task::JoinSet::new();
    for _ in 0..CALLS {
        let (harness, budget, terminal, start) =
            (harness.clone(), budget.clone(), terminal.clone(), start.clone());
        calls.spawn(async move {
            start.wait().await;
            common::call(&harness, budget, terminal, common::request(vec![])).await
        });
    }
    while let Some(result) = calls.join_next().await {
        result.unwrap().unwrap();
    }
    assert_eq!(budget.tokens_spent(), CALLS * 7);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_call_takes_nothing_from_the_budget() {
    let budget = Arc::new(Budget::new().max_total_tokens(1, 0));
    let harness = Harness::builder(Arc::new(NoopJournal)).layer_model(budget.clone()).build();
    let agent = |step: Step| {
        let provider = Arc::new(ScriptedProvider::new([step.usage(usage(1, 0))]));
        (Agent::new(provider.clone(), Arc::new(Chat::new(turns()))), provider)
    };
    let (stuck, provider) = agent(Step::text("never").after(std::future::pending()));
    let stuck = harness.spawn(stuck).prompt("go").execute().await.unwrap();
    while provider.calls() == 0 {
        tokio::task::yield_now().await;
    }
    stuck.cancel();
    assert!(matches!(stuck.join().await, Err(Error::Cancelled)));
    assert_eq!(budget.tokens_spent(), 0);
    let (next, _) = agent(Step::text("ok"));
    harness.spawn(next).prompt("go").execute().await.unwrap().join().await.unwrap();
    assert_eq!(budget.tokens_spent(), 1);
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_shared_budget_pools_tokens_across_agents() {
    let budget = Arc::new(Budget::new().max_total_tokens(100, 0));
    let harness = Harness::builder(Arc::new(NoopJournal)).layer_model(budget.clone()).build();
    let agent = || {
        let provider = Arc::new(ScriptedProvider::new(vec![Step::text("ok").usage(usage(30, 30))]));
        Agent::new(provider, Arc::new(Chat::new(turns())))
    };
    let first = harness.spawn(agent()).prompt("go").execute().await.unwrap().join().await;
    assert!(first.is_ok());
    let second = harness.spawn(agent()).prompt("go").execute().await.unwrap().join().await;
    assert!(second.is_ok(), "60 spent is under 100, so the call is admitted: {second:?}");
    let third = harness.spawn(agent()).prompt("go").execute().await.unwrap().join().await;
    assert!(
        matches!(&third, Err(Error::BudgetExceeded { limit: Limit::Tokens, max: 100, spent: 120 })),
        "got: {third:?}"
    );
    assert_eq!(budget.tokens_spent(), 120);
    harness.shutdown().await;
}

#[tokio::test]
async fn max_depth_zero_rejects_a_root_agent() {
    let harness = Harness::builder(Arc::new(NoopJournal))
        .layer_spawn(Arc::new(Budget::new().max_depth(0)))
        .build();
    let agent = Agent::new(
        Arc::new(ScriptedProvider::new(Vec::new())),
        Arc::new(Service::new(Arc::new(Chat::new(turns())))),
    );
    let result = harness.spawn(agent).execute().await;
    assert!(is_exceeded(&result, Limit::Depth), "got: {:?}", result.err());
    let message = result.err().unwrap().to_string();
    assert_eq!(message, "budget exceeded: depth limit is 0, spent 1");
    harness.shutdown().await;
}

/// Spawns a sub-agent that answers "child done" and returns its reply.
struct SpawnChild;

#[async_trait]
impl DynTool for SpawnChild {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "spawn_child".into(),
            description: "Spawn a sub-agent.".into(),
            input_schema: json!({"type": "object"}),
        }
    }
    fn output_schema(&self) -> Value {
        json!({})
    }
    async fn invoke(&self, _input: Value, cx: Cx) -> harness_core::Result<ToolValue, ToolError> {
        let child = Agent::new(
            Arc::new(ScriptedProvider::new([Step::text("child done")])),
            Arc::new(Chat::new(turns())),
        );
        let reply = cx.spawn(child, Lifetime::Call).prompt("go").execute().await?.join().await?;
        Ok(ToolValue::text(reply.text()))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn max_depth_rejects_a_sub_agent_below_the_limit() {
    for (max_depth, allowed) in [(1, false), (2, true)] {
        let harness = Harness::builder(Arc::new(NoopJournal))
            .layer_spawn(Arc::new(Budget::new().max_depth(max_depth)))
            .build();
        let provider = Arc::new(ScriptedProvider::new([
            Step::tool_use("c1", "spawn_child", json!({})),
            Step::text("done"),
        ]));
        let agent =
            Agent::new(provider.clone(), Arc::new(Chat::new(turns()))).tool(Arc::new(SpawnChild));
        harness.spawn(agent).prompt("go").execute().await.unwrap().join().await.unwrap();

        let tool_msg = provider.requests()[1].messages.last().unwrap().clone();
        assert_eq!(tool_msg.role, Role::Tool);
        let result = tool_msg.content[0].as_tool_result().unwrap();
        let text = render_text(&result.content);
        if allowed {
            assert_eq!(text, "child done", "max_depth {max_depth}");
        } else {
            assert!(result.is_error && text.contains("depth"), "max_depth {max_depth}: {text}");
        }
        harness.shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn max_depth_applies_to_a_resumed_sub_agent() {
    let journal = Arc::new(MemoryJournal::new());
    let first = Harness::builder(journal.clone()).build();
    let parent = Cx::for_test(&first);
    let agent = || {
        Agent::new(
            Arc::new(ScriptedProvider::new([Step::text("ok")])),
            Arc::new(Chat::new(turns())),
        )
    };
    let child = parent.spawn(agent(), Lifetime::Agent).prompt("go").execute().await.unwrap();
    let id = child.id();
    child.join().await.unwrap();
    first.shutdown().await;

    for (max_depth, allowed) in [(1, false), (2, true)] {
        let restarted = Harness::builder(journal.clone())
            .layer_spawn(Arc::new(Budget::new().max_depth(max_depth)))
            .build();
        let result = restarted.resume(id, agent()).execute().await;
        match allowed {
            true => assert!(result.unwrap().join().await.is_ok(), "max_depth {max_depth}"),
            false => assert!(is_exceeded(&result, Limit::Depth), "max_depth {max_depth}"),
        }
        restarted.shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_spawns_admit_exactly_max_live_agents() {
    const SPAWNS: usize = 16;
    const MAX_LIVE: usize = 3;
    let budget = Arc::new(Budget::new().max_live_agents(MAX_LIVE));
    let harness = Arc::new(Harness::builder(Arc::new(NoopJournal)).layer_spawn(budget).build());
    let start = Arc::new(tokio::sync::Barrier::new(SPAWNS));

    let mut spawns = tokio::task::JoinSet::new();
    for _ in 0..SPAWNS {
        let harness = harness.clone();
        let start = start.clone();
        spawns.spawn(async move {
            start.wait().await;
            let agent = Agent::new(
                Arc::new(ScriptedProvider::new(Vec::new())),
                Arc::new(Service::new(Arc::new(Chat::new(turns())))),
            );
            harness.spawn(agent).execute().await
        });
    }

    let mut admitted = Vec::new();
    let mut rejected = 0;
    while let Some(result) = spawns.join_next().await {
        match result.unwrap() {
            Ok(handle) => admitted.push(handle),
            Err(Error::BudgetExceeded { limit: Limit::LiveAgents, .. }) => rejected += 1,
            Err(e) => panic!("unexpected spawn error: {e}"),
        }
    }
    assert_eq!(admitted.len(), MAX_LIVE);
    assert_eq!(rejected, SPAWNS - MAX_LIVE);
    harness.shutdown().await;
}

#[tokio::test]
async fn rejected_and_finished_spawns_release_their_slot() {
    let budget = Arc::new(Budget::new().max_live_agents(1));
    let harness = Harness::builder(Arc::new(NoopJournal)).layer_spawn(budget).build();
    let service = || {
        Agent::new(
            Arc::new(ScriptedProvider::new(Vec::new())),
            Arc::new(Service::new(Arc::new(Chat::new(turns())))),
        )
    };

    let first = harness.spawn(service()).execute().await.unwrap();
    let second = harness.spawn(service()).execute().await;
    assert!(is_exceeded(&second, Limit::LiveAgents), "got: {:?}", second.err());
    let message = second.err().unwrap().to_string();
    assert_eq!(message, "budget exceeded: live agents limit is 1, spent 2");

    let rx = harness.subscribe(NonZeroUsize::new(1024).unwrap());
    first.close_inbox();
    harness_testing::drain_events(rx, 1, Duration::from_secs(60)).await;
    let third = harness.spawn(service()).execute().await;
    assert!(third.is_ok(), "the finished agent's slot must be free: {:?}", third.err());
    harness.shutdown().await;
}

/// Tokens every agent in `journal` spent.
async fn spent(journal: &dyn Journal) -> u64 {
    let mut records = Vec::new();
    let agents: Vec<AgentId> = journal.agents().try_collect().await.unwrap();
    for agent in agents {
        records.extend(journal.load(agent).try_collect::<Vec<_>>().await.unwrap());
    }
    harness_core::usage(records).tokens.total()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_budget_rebuilt_from_the_journal_rejects_after_restart() {
    let journal = Arc::new(MemoryJournal::new());
    let agent = |provider, budget| {
        Agent::new(provider, Arc::new(Chat::new(turns())))
            .tool(Arc::new(EchoTool))
            .layer_model(budget)
    };

    let budget = Arc::new(Budget::new().max_total_tokens(100, 0));
    let harness = Harness::builder(journal.clone()).build();
    let provider = Arc::new(ScriptedProvider::new([
        Step::tool_use("c1", "echo", json!({"text": "a"})).usage(usage(30, 10)),
        Step::text("done").usage(usage(30, 10)),
    ]));
    let first = harness.spawn(agent(provider, budget.clone())).prompt("go");
    let first = first.execute().await.unwrap();
    let id = first.id();
    first.join().await.unwrap();
    assert_eq!(budget.tokens_spent(), 80);
    harness.shutdown().await;

    let spent = spent(journal.as_ref()).await;
    assert_eq!(spent, 80);
    let budget = Arc::new(Budget::new().max_total_tokens(100, spent));
    let harness = Harness::builder(journal.clone()).build();
    let provider = Arc::new(ScriptedProvider::new([
        Step::tool_use("c2", "echo", json!({"text": "b"})).usage(usage(30, 10)),
        Step::text("again").usage(usage(30, 10)),
    ]));
    let resumed = harness.resume(id, agent(provider.clone(), budget.clone())).prompt("again");
    let result = resumed.execute().await.unwrap().join().await;
    assert!(
        matches!(&result, Err(Error::BudgetExceeded { limit, max: 100, spent: 120 }) if *limit == Limit::Tokens),
        "got: {result:?}"
    );
    assert_eq!(provider.calls(), 1, "80 spent before the restart admits one more call");
    harness.shutdown().await;
}

/// Draws two replies and appends the second.
struct SecondOfTwo;

#[async_trait]
impl Policy for SecondOfTwo {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "SecondOfTwo".into()
    }

    async fn run(&self, session: &mut Session) -> harness_core::Result<Arc<Message>> {
        let request = session.build_request().await?;
        session.sample(request.clone()).await?;
        let drawn = session.sample(request).await?;
        let message = drawn.message.clone();
        session.append_reply(drawn).await?;
        Ok(message)
    }
}

#[tokio::test]
async fn a_budget_rebuilt_from_the_journal_counts_a_drawn_reply_that_was_appended_once() {
    let journal = Arc::new(MemoryJournal::new());
    let budget = Arc::new(Budget::new());
    let harness = Harness::builder(journal.clone()).layer_model(budget.clone()).build();
    let drawn = ["a", "b"].map(|text| Step::text(text).usage(usage(30, 10)));
    let agent = Agent::new(Arc::new(ScriptedProvider::new(drawn)), Arc::new(SecondOfTwo));
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    handle.join().await.unwrap();
    assert_eq!(budget.tokens_spent(), 80);
    assert_eq!(handle.usage().tokens.total(), 80);
    assert_eq!(spent(journal.as_ref()).await, 80);
    harness.shutdown().await;
}

/// Appends a reply that another program's model made, and calls its own.
struct AppendsAReplyMadeElsewhere;

#[async_trait]
impl Policy for AppendsAReplyMadeElsewhere {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "AppendsAReplyMadeElsewhere".into()
    }

    async fn run(&self, session: &mut Session) -> harness_core::Result<Arc<Message>> {
        let made = Arc::new(Message::assistant("made elsewhere"));
        session.append_reply(Outcome::new(made, StopReason::EndTurn, usage(1_000, 0))).await?;
        session.push(Message::user("go on")).await?;
        let request = session.build_request().await?;
        Ok(session.call(request).await?.message)
    }
}

#[tokio::test]
async fn a_reply_made_elsewhere_counts_in_the_journal_and_not_in_a_running_budget() {
    let journal = Arc::new(MemoryJournal::new());
    let budget = Arc::new(Budget::new().max_total_tokens(100, 0));
    let harness = Harness::builder(journal.clone()).layer_model(budget.clone()).build();
    let provider = Arc::new(ScriptedProvider::new([Step::text("own").usage(usage(30, 10))]));
    let agent = Agent::new(provider, Arc::new(AppendsAReplyMadeElsewhere));
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    handle.join().await.unwrap();
    assert_eq!(budget.tokens_spent(), 40);
    assert_eq!(handle.usage().tokens.total(), 1_040);
    assert_eq!(spent(journal.as_ref()).await, 1_040);
    harness.shutdown().await;
}

/// Cancels the agent as its reply arrives.
struct CancelOnReply;

#[async_trait]
impl Middleware<ModelCall> for CancelOnReply {
    async fn handle(
        &self,
        req: ModelCallReq,
        next: Next<ModelCall>,
    ) -> harness_core::Result<Outcome> {
        let cx = req.cx.clone();
        let outcome = next.run(req).await;
        cx.cancel(cx.agent_id()).unwrap();
        outcome
    }
}

#[tokio::test]
async fn the_budget_and_the_journal_have_the_tokens_of_a_reply_that_was_not_appended() {
    let twins = ["a", "b"].map(|text| ("same", "echo", json!({"text": text})));
    for (case, step) in [("refused", Step::tool_uses(twins)), ("cancelled", Step::text("hello"))] {
        let journal = Arc::new(MemoryJournal::new());
        let budget = Arc::new(Budget::new());
        let harness = Harness::builder(journal.clone()).build();
        let provider = Arc::new(ScriptedProvider::new([step.usage(usage(30, 10))]));
        let mut agent = Agent::new(provider, Arc::new(Chat::new(turns())));
        if case == "cancelled" {
            agent = agent.layer_model(Arc::new(CancelOnReply));
        }
        let agent = agent.layer_model(budget.clone());
        let result = harness.spawn(agent).prompt("go").execute().await.unwrap().join().await;
        assert!(result.is_err(), "{case}: {result:?}");
        assert_eq!(budget.tokens_spent(), 40, "{case}");
        assert_eq!(spent(journal.as_ref()).await, 40, "{case}");
        harness.shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn tokens_are_counted_without_a_token_limit() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let budget = Arc::new(Budget::new());
    let terminal = Recorder::with_usage(usage(3, 4));
    common::call(&harness, budget.clone(), terminal, common::request(vec![])).await.unwrap();
    assert_eq!(budget.tokens_spent(), 7);
}

fn turns() -> Turns {
    Turns {
        on_max_tokens: OnMaxTokens::Fail,
        max_turns: None,
        on_refused: OnRefused::Fail,
        max_tool_concurrency: NonZeroUsize::new(16).unwrap(),
    }
}
