//! Acceptance tests for harness-core (spec §12).

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::EchoTool;
use common::PanicTool;
use common::ScriptStep;
use common::ScriptedProvider;
use common::SlowTool;
use harness_core::Agent;
use harness_core::Chat;
use harness_core::Cx;
use harness_core::Delivery;
use harness_core::Event;
use harness_core::Harness;
use harness_core::Interactive;
use harness_core::ObservedEvent;
use harness_core::Record;
use harness_core::Seed;
use harness_core::Service;
use harness_core::Signal;
use harness_core::Text;
use harness_core::event::AgentFinished;
use harness_core::journal::project;
use harness_core::middleware::InLoopMiddleware;
use serde_json::json;

/// Drain the harness envelope broadcast bus until `expected_finished`
/// `AgentFinished` events are observed, or `timeout` elapses. Mirrors
/// `common::drain_bus` but takes the post-Phase-2.6 envelope receiver
/// (`Receiver<Arc<ObservedEvent>>`) and returns the inner
/// `Arc<dyn Event>` list for callers that want to keep their existing
/// `for ev in &events { ev.as_any()... }` pattern-matching shape.
///
/// `RecvError::Lagged` is treated as "continue draining" — events
/// between the old and new receiver positions are skipped. Tests that
/// assert on specific kinds should tolerate gaps in that case.
async fn drain_bus_envelope(
    mut rx: tokio::sync::broadcast::Receiver<Arc<ObservedEvent>>,
    expected_finished: usize,
    timeout: Duration,
) -> Vec<Arc<dyn Event>> {
    assert!(expected_finished > 0, "expected_finished must be > 0");
    match tokio::time::timeout(timeout, async {
        let mut out = Vec::new();
        let mut seen = 0usize;
        while seen < expected_finished {
            match rx.recv().await {
                Ok(observed) => {
                    let ev = observed.event.clone();
                    if ev.as_any().downcast_ref::<AgentFinished>().is_some() {
                        seen += 1;
                    }
                    out.push(ev);
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
        out
    })
    .await
    {
        Ok(events) => events,
        Err(_) => panic!(
            "drain_bus_envelope: timed out after {timeout:?} waiting for {expected_finished} AgentFinished"
        ),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn tool_round_trip() {
    let provider = ScriptedProvider::new(vec![
        ScriptStep::tool_call("call_1", "echo", json!({"text": "ping"})),
        ScriptStep::text("done"),
    ]);
    let harness = Harness::builder().build();
    let mut agent = Agent::new(provider, Arc::new(Chat));
    agent = agent.tool(Arc::new(EchoTool));
    let handle = harness.spawn(agent, Seed::Prompt("use echo".into())).execute().await.unwrap();
    let msg = handle.join().await.unwrap();
    let text: String = msg
        .content
        .iter()
        .filter_map(|b| b.as_any().downcast_ref::<harness_core::Text>())
        .map(|t| t.text.clone())
        .collect();
    assert_eq!(text, "done");
}

#[tokio::test(flavor = "multi_thread")]
async fn mixed_valid_and_unknown_tool_in_one_turn_produces_one_tool_message() {
    // Both tool_uses live in a single Chat turn (one `complete()` call, hence one
    // dispatch). Asserts spec §8.2: one consolidated TOOL message per turn with one
    // `ToolResult` per originating call (success + error), regardless of mix.
    let provider = ScriptedProvider::new(vec![
        ScriptStep::tool_calls(vec![
            ("c1".into(), "echo".into(), json!({"text": "hi"})),
            ("c2".into(), "ghost".into(), json!({})),
        ]),
        ScriptStep::text("done"),
    ]);
    let harness = Harness::builder().build();
    let agent = Agent::new(provider, Arc::new(Chat)).tool(Arc::new(EchoTool));
    let rx = harness.subscribe();
    let handle = harness.spawn(agent, Seed::Prompt("do both".into())).execute().await.unwrap();
    let msg = handle.join().await.unwrap();
    assert_eq!(
        msg.content
            .iter()
            .filter_map(|b| b.as_any().downcast_ref::<harness_core::Text>())
            .map(|t| t.text.clone())
            .collect::<Vec<_>>(),
        vec!["done"]
    );

    let events = drain_bus_envelope(rx, 1, Duration::from_secs(3)).await;
    let mut tool_appends = 0;
    let mut appended_blocks: Vec<(String, bool)> = Vec::new();
    for ev in &events {
        if let Some(ma) = ev.as_any().downcast_ref::<harness_core::event::MessageAppended>() {
            if ma.message.role == harness_core::Role::TOOL {
                tool_appends += 1;
                for b in &ma.message.content {
                    if let Some(tr) = b.as_any().downcast_ref::<harness_core::content::ToolResult>()
                    {
                        appended_blocks.push((tr.id.clone(), tr.is_error));
                    }
                }
            }
        }
    }
    assert_eq!(
        tool_appends, 1,
        "expected exactly one MessageAppended for the consolidated TOOL message, got {tool_appends}"
    );
    assert!(
        appended_blocks.iter().any(|(id, ok)| id == "c1" && !*ok)
            && appended_blocks.iter().any(|(id, ok)| id == "c2" && *ok),
        "expected c1 (valid) and c2 (unknown tool) on the single TOOL message, got {appended_blocks:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn tool_panic_isolated() {
    let provider = ScriptedProvider::new(vec![
        ScriptStep::tool_call("call_1", "boom", json!({})),
        ScriptStep::text("survived"),
    ]);
    let harness = Harness::builder().build();
    let agent = Agent::new(provider, Arc::new(Chat)).tool(Arc::new(PanicTool));
    let handle = harness.spawn(agent, Seed::Prompt("explode".into())).execute().await.unwrap();
    let msg = handle.join().await.unwrap();
    let text: String = msg
        .content
        .iter()
        .filter_map(|b| b.as_any().downcast_ref::<harness_core::Text>())
        .map(|t| t.text.clone())
        .collect();
    assert_eq!(text, "survived");
}

#[tokio::test(flavor = "multi_thread")]
async fn tool_error_surfaces_as_is_error_result() {
    use async_trait::async_trait;
    use harness_core::Cx;
    use harness_core::Tool;
    use harness_core::content::Content;
    use harness_core::error::Result;

    struct ErrTool;
    #[async_trait]
    impl Tool for ErrTool {
        fn name(&self) -> &str {
            "errtool"
        }
        fn schema(&self) -> serde_json::Value {
            json!({"type": "object"})
        }
        async fn call(&self, _: serde_json::Value, _: Cx) -> Result<Content> {
            Err(harness_core::Error::Tool("oops".into()))
        }
    }

    let provider = ScriptedProvider::new(vec![
        ScriptStep::tool_call("c1", "errtool", json!({})),
        ScriptStep::text("recovered"),
    ]);
    let harness = Harness::builder().build();
    let agent = Agent::new(provider, Arc::new(Chat)).tool(Arc::new(ErrTool));
    let handle = harness.spawn(agent, Seed::Prompt("go".into())).execute().await.unwrap();
    let msg = handle.join().await.unwrap();
    assert_eq!(
        msg.content
            .iter()
            .filter_map(|b| b.as_any().downcast_ref::<harness_core::Text>())
            .map(|t| t.text.clone())
            .collect::<Vec<_>>(),
        vec!["recovered"]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn schema_validation_rejects_bad_input() {
    let provider = ScriptedProvider::new(vec![
        ScriptStep::tool_call("c1", "echo", json!({})),
        ScriptStep::text("recovered"),
    ]);
    let harness = Harness::builder().build();
    let agent = Agent::new(provider, Arc::new(Chat)).tool(Arc::new(EchoTool));
    let handle = harness.spawn(agent, Seed::Prompt("go".into())).execute().await.unwrap();
    let msg = handle.join().await.unwrap();
    assert_eq!(
        msg.content
            .iter()
            .filter_map(|b| b.as_any().downcast_ref::<harness_core::Text>())
            .map(|t| t.text.clone())
            .collect::<Vec<_>>(),
        vec!["recovered"]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn parallel_tool_calls_run_concurrently() {
    let provider = ScriptedProvider::new(vec![
        ScriptStep::tool_calls(vec![
            ("a".into(), "slow".into(), json!({})),
            ("b".into(), "slow".into(), json!({})),
        ]),
        ScriptStep::text("done"),
    ]);
    let harness = Harness::builder()
        .config(harness_core::RuntimeConfig {
            max_tool_concurrency: 16,
            inbox_capacity: 64,
            limits: harness_core::config::Limits {
                max_depth: 8,
                max_live: 256,
                max_turns: 64,
                max_tokens: 5_000_000,
            },
        })
        .build();
    let agent = Agent::new(provider, Arc::new(Chat))
        .tool(Arc::new(SlowTool { delay: Duration::from_millis(150) }));
    let start = std::time::Instant::now();
    let handle = harness.spawn(agent, Seed::Prompt("go".into())).execute().await.unwrap();
    let msg = handle.join().await.unwrap();
    let elapsed = start.elapsed();
    let text: String = msg
        .content
        .iter()
        .filter_map(|b| b.as_any().downcast_ref::<harness_core::Text>())
        .map(|t| t.text.clone())
        .collect();
    assert_eq!(text, "done");
    assert!(
        elapsed < Duration::from_millis(280),
        "two parallel 150ms tools should overlap, took {elapsed:?}"
    );
    eprintln!("elapsed = {elapsed:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn message_appended_fold_reconstructs_history() {
    let provider = ScriptedProvider::new(vec![ScriptStep::text("hello")]);
    let harness = Harness::builder().build();
    let rx = harness.subscribe();
    let agent = Agent::new(provider, Arc::new(Chat));
    let handle = harness.spawn(agent, Seed::Prompt("hi".into())).execute().await.unwrap();
    let _ = handle.join().await.unwrap();

    let events = drain_bus_envelope(rx, 1, Duration::from_secs(3)).await;
    let records: Vec<Record> = events
        .into_iter()
        .enumerate()
        .map(|(i, ev)| Record { seq: i as u64, ts_millis: 0, agent: ev.agent(), event: ev })
        .collect();
    let msgs = project(records);
    assert!(msgs.len() >= 2, "expected at least User+Assistant, got {}", msgs.len());
    assert_eq!(msgs[0].role, harness_core::Role::USER);
    assert_eq!(msgs[1].role, harness_core::Role::ASSISTANT);
    let last_text = msgs[1]
        .content
        .iter()
        .filter_map(|b| b.as_any().downcast_ref::<harness_core::Text>())
        .map(|t| t.text.clone())
        .collect::<String>();
    assert_eq!(last_text, "hello");
}

#[tokio::test(flavor = "multi_thread")]
async fn budget_max_turns() {
    use async_trait::async_trait;
    use harness_core::middleware::BoundaryMiddleware;
    use harness_core::middleware::BoundaryNext;
    use harness_core::middleware::Next;
    use harness_core::middleware::Operation;
    use harness_core::middleware::Spawn;

    struct PassthroughSpawn;
    #[async_trait]
    impl BoundaryMiddleware<Spawn> for PassthroughSpawn {
        async fn handle(
            &self,
            req: harness_core::middleware::SpawnReq,
            next: BoundaryNext<Spawn>,
        ) -> harness_core::Result<harness_core::runtime::AgentHandle> {
            next.run(req).await
        }
    }

    struct TurnLimit;
    #[async_trait]
    impl Operation for TurnLimit {
        type In = harness_core::provider::Request;
        type Out = harness_core::middleware::Outcome;
    }
    #[async_trait]
    impl InLoopMiddleware<harness_core::middleware::ModelCall> for TurnLimit {
        async fn handle(
            &self,
            req: harness_core::provider::Request,
            cx: Cx,
            next: Next<harness_core::middleware::ModelCall>,
        ) -> harness_core::Result<harness_core::middleware::Outcome> {
            if cx.turn() >= 1 {
                return Err(harness_core::Error::BudgetExceeded("turns".into()));
            }
            next.run(req, cx).await
        }
    }

    let provider = ScriptedProvider::new(vec![
        ScriptStep::text("a"),
        ScriptStep::text("b"),
        ScriptStep::text("c"),
    ]);
    let harness = Harness::builder()
        .config(harness_core::RuntimeConfig {
            max_tool_concurrency: 16,
            inbox_capacity: 64,
            limits: harness_core::config::Limits {
                max_depth: 8,
                max_live: 256,
                max_turns: 1,
                max_tokens: 5_000_000,
            },
        })
        .build();
    // Layer the turn-limiting ModelCall middleware directly onto the agent
    // alongside a pass-through spawn middleware. No factory, no special API.
    let model: Arc<dyn InLoopMiddleware<harness_core::middleware::ModelCall>> = Arc::new(TurnLimit);
    let spawn: Arc<dyn BoundaryMiddleware<Spawn>> = Arc::new(PassthroughSpawn);
    let agent = Agent::new(provider, Arc::new(Chat)).layer_model(model).layer_spawn(spawn);
    let handle = harness.spawn(agent, Seed::Prompt("go".into())).execute().await.unwrap();
    let result = handle.join().await;
    assert!(result.is_err(), "expected budget error");
}

#[tokio::test(flavor = "multi_thread")]
async fn unknown_event_fallback() {
    // A journal line whose event tag is not registered must load
    // as `Unknown { tag, data }` rather than erroring.
    let event_data = serde_json::json!({
        "event": "missing_event",
        "agent": 1,
        "x": 42,
    });
    let agent_id = harness_core::AgentId::alloc();
    let unknown: Box<dyn harness_core::event::Event> =
        harness_core::journal::unknown_from(event_data.clone(), agent_id);
    let arc: Arc<dyn harness_core::event::Event> = Arc::from(unknown);
    let unknown = arc
        .as_any()
        .downcast_ref::<harness_core::event::Unknown>()
        .expect("unknown_from must produce an Unknown event");
    assert_eq!(unknown.tag, "missing_event", "tag captured from the JSON");
    assert_eq!(unknown.data, event_data, "data preserved verbatim");
}

#[tokio::test(flavor = "multi_thread")]
async fn cancel_mid_tool() {
    // Cancelling mid-dispatch must yield Err(Cancelled) and abort
    // the in-flight tool task within a small deadline.
    let provider = ScriptedProvider::new(vec![ScriptStep::tool_call("c1", "slow", json!({}))]);
    let harness = Harness::builder().build();
    let agent = Agent::new(provider, Arc::new(Chat))
        .tool(Arc::new(SlowTool { delay: Duration::from_secs(5) }));
    let handle = harness.spawn(agent, Seed::Prompt("go".into())).execute().await.unwrap();
    handle.cancel();
    let joined = tokio::time::timeout(Duration::from_secs(2), handle.join()).await;
    let result = match joined {
        Ok(r) => r,
        Err(_) => panic!("cancel did not propagate within 2s; the tool task is stuck"),
    };
    let err = result.expect_err("cancel must surface as an error");
    let msg = err.to_string();
    assert!(
        msg.contains("cancelled") || msg.contains("Cancelled"),
        "expected cancelled error, got: {msg}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn service_ends_when_inbox_closes() {
    let provider = ScriptedProvider::new(Vec::new());
    let harness = Harness::builder().build();
    let rx = harness.subscribe();
    let agent = Agent::new(provider, Arc::new(Service));
    let handle = harness.spawn(agent, Seed::Prompt("".into())).execute().await.unwrap();
    drop(handle);
    let events = drain_bus_envelope(rx, 1, Duration::from_secs(3)).await;
    let saw_finished = events
        .iter()
        .any(|e| e.as_any().downcast_ref::<harness_core::event::AgentFinished>().is_some());
    assert!(saw_finished, "Service agent should emit AgentFinished when its inbox closes");
}

#[tokio::test(flavor = "multi_thread")]
async fn service_two_agents_exchange_messages() {
    let a_provider = ScriptedProvider::new(vec![ScriptStep::text("reply-a")]);
    let b_provider = ScriptedProvider::new(vec![ScriptStep::text("reply-b")]);
    let harness = Harness::builder().build();
    let rx = harness.subscribe();
    let a_agent = Agent::new(a_provider, Arc::new(Service));
    let b_agent = Agent::new(b_provider, Arc::new(Service));
    let a_handle = harness.spawn(a_agent, Seed::Prompt("".into())).execute().await.unwrap();
    let b_handle = harness.spawn(b_agent, Seed::Prompt("".into())).execute().await.unwrap();
    let a_id = a_handle.id;
    let b_id = b_handle.id;
    let a_addr = a_handle.address();
    let b_addr = b_handle.address();
    a_addr
        .send(harness_core::Signal::Deliver(harness_core::mailbox::Delivery {
            from: harness_core::AgentId::alloc(),
            content: vec![Box::new(harness_core::Text { text: "hi a".into() })],
            correlation: None,
            reply_to: Some(b_addr.clone()),
        }))
        .await
        .unwrap();
    drop(a_addr);
    drop(b_addr);
    drop(a_handle);
    drop(b_handle);
    let events = drain_bus_envelope(rx, 2, Duration::from_secs(3)).await;
    let mut a_finished = false;
    let mut b_finished = false;
    for ev in &events {
        if let Some(af) = ev.as_any().downcast_ref::<harness_core::event::AgentFinished>() {
            if af.agent == a_id {
                a_finished = true;
            } else if af.agent == b_id {
                b_finished = true;
            }
        }
    }
    assert!(
        a_finished && b_finished,
        "both Service agents should finish (got a={a_finished} b={b_finished})"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn harness_resume_replays_journal_into_history() {
    // A journal-recorded run, projected through `MessageAppended`,
    // must yield an identical starting history for a fresh agent
    // resumed from the same id. We use a tiny in-memory journal so
    // the test is self-contained.
    use std::collections::HashMap;
    use std::sync::Mutex as StdMutex;

    use async_trait::async_trait;
    use harness_core::error::Error;
    use harness_core::journal::Journal;
    use harness_core::journal::Record;

    #[derive(Default)]
    struct InMemoryJournal {
        by_agent: StdMutex<HashMap<harness_core::AgentId, Vec<Record>>>,
    }
    #[async_trait]
    impl Journal for InMemoryJournal {
        async fn append(&self, record: &Record) -> Result<(), Error> {
            self.by_agent.lock().unwrap().entry(record.agent).or_default().push(Record {
                seq: record.seq,
                ts_millis: record.ts_millis,
                agent: record.agent,
                event: record.event.clone(),
            });
            Ok(())
        }
        fn load(
            &self,
            agent: harness_core::AgentId,
        ) -> futures::stream::BoxStream<'static, Result<Record, Error>> {
            let records = self.by_agent.lock().unwrap().remove(&agent).unwrap_or_default();
            Box::pin(async_stream::stream! {
                for r in records {
                    yield Ok(r);
                }
            })
        }
    }

    // First run: produce a non-empty history via tool + text.
    let provider1 = ScriptedProvider::new(vec![
        ScriptStep::tool_call("c1", "echo", json!({"text": "ping"})),
        ScriptStep::text("done-1"),
    ]);
    let journal = Arc::new(InMemoryJournal::default());
    let harness = Harness::builder().journal(journal.clone()).build();
    // Subscribe BEFORE spawning so we don't miss the AgentSpawned event.
    let rx = harness.subscribe();
    let agent1 = Agent::new(provider1, Arc::new(Chat)).tool(Arc::new(EchoTool));
    let handle1 = harness.spawn(agent1, Seed::Prompt("go".into())).execute().await.unwrap();
    let _ = handle1.join().await.unwrap();

    // Drain until AgentFinished so the bus has flushed every event this
    // run produced (including the assistant MessageAppended that the
    // resumed agent will read from the journal). Then find the AgentSpawned
    // event among the drained events.
    let events = drain_bus_envelope(rx, 1, Duration::from_secs(3)).await;
    let spawned = events
        .iter()
        .find_map(|e| e.as_any().downcast_ref::<harness_core::event::AgentSpawned>())
        .expect("no AgentSpawned observed");
    // Root spawns have no parent — `AgentSpawned.parent` must be
    // `None`, not a fabricated ID. This locks in the `Option<AgentId>`
    // change to `SpawnReq.parent` and the `Harness::spawn` plumbing.
    assert!(
        spawned.parent.is_none(),
        "root harness spawn must produce AgentSpawned with parent=None, got {:?}",
        spawned.parent,
    );
    let child_id = spawned.agent;

    // Second run: resume a fresh agent from the same id, with no provider
    // calls needed — the seeded history should be the projected messages.
    let provider2 = ScriptedProvider::new(Vec::new());
    let agent2 = Agent::new(provider2, Arc::new(Chat)).tool(Arc::new(EchoTool));
    let handle2 = harness.resume(agent2, child_id).await.unwrap();
    let snap = handle2.snapshot();
    let history2 = snap.messages.clone();
    // After resume, the agent's seeded history is the projected MessageAppended
    // events. We don't assert exact count (events can include tool messages);
    // we assert it is non-empty and the last assistant text matches.
    assert!(!history2.is_empty(), "resumed history must be non-empty");
    let last = history2.last().unwrap();
    let last_text: String = last
        .content
        .iter()
        .filter_map(|b| b.as_any().downcast_ref::<harness_core::Text>())
        .map(|t| t.text.clone())
        .collect();
    // The journal records all MessageAppended; the last assistant message is
    // the original "done-1".
    assert_eq!(last_text, "done-1", "resumed last message must match the original run");
}

#[tokio::test(flavor = "multi_thread")]
async fn budget_max_turns_inclusive() {
    // The `Budget` middleware is a regular plugin. When layered onto an
    // agent, `max_turns` is inclusive: the (max_turns + 1)-th turn is the
    // first one rejected. With `max_turns=1` the first model call passes;
    // any second call would error.
    use harness_core::config::Limits;
    use middleware::budget::Budget;
    let provider = ScriptedProvider::new(vec![ScriptStep::text("ok")]);
    let harness = Harness::builder()
        .config(harness_core::RuntimeConfig {
            max_tool_concurrency: 16,
            inbox_capacity: 64,
            limits: Limits { max_turns: 1, ..Limits::default() },
        })
        .build();
    let budget = Arc::new(Budget::new(Limits { max_turns: 1, ..Limits::default() }));
    let agent =
        Agent::new(provider, Arc::new(Chat)).layer_model(budget.clone()).layer_spawn(budget);
    let handle = harness.spawn(agent, Seed::Prompt("go".into())).execute().await.unwrap();
    let result = handle.join().await;
    assert!(result.is_ok(), "first turn with max_turns=1 must succeed, got: {:?}", result.err());
}

// Unit-level test for `ObserverQueue` directly: verify drop-oldest and Lagged
// marker behaviour. Lives inside the runtime module so the `pub(crate)` type
// is reachable.

#[tokio::test(flavor = "multi_thread")]
async fn interactive_waits_for_deliver_before_calling_model() {
    // The Interactive policy blocks on `next_signal` until a Deliver
    // or Interrupt arrives. Spawning with no initial prompt and no
    // external signal must NOT call the model.
    let provider = ScriptedProvider::new(vec![ScriptStep::text("should never be called")]);
    let harness = Harness::builder().build();
    let agent = Agent::new(provider, Arc::new(Interactive));
    let rx = harness.subscribe();

    let handle = harness.spawn(agent, Seed::Prompt("init".into())).execute().await.unwrap();

    // Give the policy plenty of time to (incorrectly) call the
    // model. It must not, because no Deliver has been pushed.
    tokio::time::sleep(Duration::from_millis(150)).await;

    // Drop the handle: this closes the inbox and unblocks the
    // policy's `next_signal().await` so the join task can complete.
    drop(handle);

    // Drain remaining events. We assert that no TurnStarted event
    // was emitted during the idle window.
    let events = drain_bus_envelope(rx, 1, Duration::from_secs(3)).await;
    let turn_starts = events
        .iter()
        .filter(|e| e.as_any().downcast_ref::<harness_core::event::TurnStarted>().is_some())
        .count();
    assert_eq!(turn_starts, 0, "no model call should have happened while idle");

    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn interactive_loops_on_tool_use() {
    // One Deliver triggers a full turn: tool_call → tool dispatch →
    // re-call → EndTurn. The model is called twice and the final
    // assistant text is from the second call.
    let provider = ScriptedProvider::new(vec![
        ScriptStep::tool_call("c1", "echo", json!({"text": "ping"})),
        ScriptStep::text("done"),
    ]);
    let harness = Harness::builder().build();
    let agent = Agent::new(provider, Arc::new(Interactive)).tool(Arc::new(EchoTool));
    let handle = harness.spawn(agent, Seed::Prompt("init".into())).execute().await.unwrap();

    handle
        .address()
        .send(Signal::Deliver(Delivery {
            from: harness_core::AgentId::alloc(),
            content: vec![Box::new(Text { text: "use echo".into() })],
            correlation: None,
            reply_to: None,
        }))
        .await
        .unwrap();

    // Wait for the second TurnCompleted (proves the model was
    // re-called after the tool result), then Interrupt so the
    // policy returns.
    let mut rx = harness.subscribe();
    let mut turn_completeds = 0;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while turn_completeds < 2 && tokio::time::Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(200), rx.recv()).await {
            Ok(Ok(observed)) => {
                if observed
                    .event
                    .as_any()
                    .downcast_ref::<harness_core::event::TurnCompleted>()
                    .is_some()
                {
                    turn_completeds += 1;
                }
            }
            _ => continue,
        }
    }
    assert_eq!(turn_completeds, 2, "model should be called twice (tool + after-tool)");

    handle.address().send(Signal::Interrupt).await.unwrap();

    let last = tokio::time::timeout(Duration::from_secs(3), handle.join())
        .await
        .expect("policy must exit on Interrupt")
        .expect("policy must return Ok on Interrupt");

    let text: String = last
        .content
        .iter()
        .filter_map(|b| b.as_any().downcast_ref::<Text>())
        .map(|t| t.text.clone())
        .collect();
    assert_eq!(text, "done", "final assistant text comes from the re-call");

    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn interactive_exits_on_interrupt() {
    let provider = ScriptedProvider::new(vec![ScriptStep::text("hello")]);
    let harness = Harness::builder().build();
    let agent = Agent::new(provider, Arc::new(Interactive));
    let handle = harness.spawn(agent, Seed::Prompt("init".into())).execute().await.unwrap();

    handle
        .address()
        .send(Signal::Deliver(Delivery {
            from: harness_core::AgentId::alloc(),
            content: vec![Box::new(Text { text: "hi".into() })],
            correlation: None,
            reply_to: None,
        }))
        .await
        .unwrap();

    // Wait for the first TurnCompleted.
    let mut rx = harness.subscribe();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    let mut got_turn = false;
    while !got_turn && tokio::time::Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(200), rx.recv()).await {
            Ok(Ok(observed)) => {
                if observed
                    .event
                    .as_any()
                    .downcast_ref::<harness_core::event::TurnCompleted>()
                    .is_some()
                {
                    got_turn = true;
                }
            }
            _ => continue,
        }
    }
    assert!(got_turn, "first turn must complete");

    handle.address().send(Signal::Interrupt).await.unwrap();

    let result = tokio::time::timeout(Duration::from_secs(3), handle.join())
        .await
        .expect("policy must exit promptly on Interrupt")
        .expect("policy must return Ok on Interrupt");
    let text: String = result
        .content
        .iter()
        .filter_map(|b| b.as_any().downcast_ref::<Text>())
        .map(|t| t.text.clone())
        .collect();
    assert_eq!(text, "hello");

    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn harness_agent_resolves_live_and_clears_on_finish() {
    // While the agent is running, Harness::agent(id) returns Some.
    // After the join task emits AgentFinished, the same call returns
    // None. The id we use is the one the harness allocated.
    let provider = ScriptedProvider::new(vec![ScriptStep::text("hi")]);
    let harness = Harness::builder().build();
    let agent = Agent::new(provider, Arc::new(Chat));
    let handle = harness.spawn(agent, Seed::Prompt("init".into())).execute().await.unwrap();
    let id = handle.id;

    let r = harness.agent(id);
    assert!(r.is_some(), "live agent must resolve");
    let aref = r.unwrap();
    let _snap = aref.snapshot();
    let _addr = aref.address();

    let _msg = handle.join().await.unwrap();

    // Give the join task's tail a moment to remove the entry.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while harness.agent(id).is_some() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(harness.agent(id).is_none(), "finished agent must be gone from the map");

    harness.shutdown().await;
}
