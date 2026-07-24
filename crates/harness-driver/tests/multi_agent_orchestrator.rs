//! Multi-agent orchestrator coverage.
//!
//! Real integration coverage for the APIs added in the bundle commit
//! (`cb185c9`) and exposed through the driver:
//!
//! 1. `Block::Reasoning` survives the `Done.content` pipeline and is observably distinct from
//!    `Block::Text` in both the snapshot payload and the `ConversationPanel` rendering.
//! 2. Raw `&lt;think&gt;...&lt;/think&gt;` text remains a `Block::Text` — the splitter is
//!    provider-side (`provider-openai`), not harness-side.
//! 3. `request_cancel` propagates `CancelReason::UserRequested` through `AgentFinished.error`.
//! 4. Dropping the dispatch-handle owner of a fresh `Harness` surfaces a `CancelReason` through
//!    `AgentFinished.error`. (See the `#[ignore]` annotation for the propagation gap.)
//! 5. `TuiSession::quit_handle().quit()` stops the step loop with `StepOutcome::Quit`.
//!
//! Coverage uses only the public API: `ScriptedProvider`, a
//! Notify-gated scripted provider for the determinism-sensitive
//! cancellation tests, and a custom scripted provider is fine here
//! because `Provider` is the public trait.
//!
//! The dropped-delta consumer path (`session.rs:309` silently drops
//! `Delta::Reasoning`) is a known follow-up — Test 1 covers only
//! `Block::Reasoning` arriving through the final `Done.content`
//! payload, not the delta consumer.

#[path = "../../harness-core/tests/common/mod.rs"]
mod common;

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use common::ScriptStep;
use common::ScriptedProvider;
use frontend_tui::builtins::ConversationPanel;
use futures::stream::BoxStream;
use harness_core::Agent;
use harness_core::AgentFinished;
use harness_core::AgentId;
use harness_core::AgentSpawned;
use harness_core::Chat;
use harness_core::Event;
use harness_core::Harness;
use harness_core::MessageAppended;
use harness_core::Reasoning;
use harness_core::Role;
use harness_core::Text;
use harness_core::event_envelope::EventStreamOutcome;
use harness_core::event_envelope::ObservedEvent;
use harness_core::provider::Delta;
use harness_core::provider::Provider;
use harness_core::provider::ProviderEvent;
use harness_core::provider::Request;
use harness_core::provider::StopReason;
use harness_core::provider::Usage;
use harness_driver::DriverSession;
use harness_driver::EventMode;
use harness_driver::StepOutcome;
use harness_driver::WaitOutcome;
use serde_json::json;
use tokio::sync::Notify;
use tools::task_tool;

/// Latch a deterministic-barrier scripted provider.
///
/// Emits exactly one `Delta::Text("a")` event, then awaits `gate`
/// before yielding the final `Done`. Used by the cancellation tests
/// to keep the agent in-flight for an arbitrarily long time window
/// so a `request_cancel` or owner-drop can land while the agent is
/// guaranteed to be running.
struct GatedScriptedProvider {
    text: &'static str,
    gate: Arc<Notify>,
}

#[async_trait]
impl Provider for GatedScriptedProvider {
    fn complete(&self, _request: Request) -> BoxStream<'static, ProviderEvent> {
        let text = self.text;
        let gate = self.gate.clone();
        Box::pin(async_stream::stream! {
            yield ProviderEvent::Delta(Delta::Text(text.into()));
            gate.notified().await;
            yield ProviderEvent::Done {
                content: vec![],
                stop: StopReason::EndTurn,
                usage: Usage { input_tokens: 1, output_tokens: 1 },
            };
        })
    }
}

impl GatedScriptedProvider {
    fn new(text: &'static str) -> (Arc<Self>, Arc<Notify>) {
        let gate = Arc::new(Notify::new());
        let provider = Arc::new(Self { text, gate: gate.clone() });
        (provider, gate)
    }
}

/// Test 1 — `scripted_provider_reasoning_block_survives_to_snapshot`.
///
/// Block::Reasoning in the final `Done.content` reaches the
/// `HistorySnapshot` and is rendered distinctly from `Block::Text`
/// in `ConversationPanel`.
#[tokio::test(flavor = "multi_thread")]
async fn scripted_provider_reasoning_block_survives_to_snapshot() {
    let session =
        DriverSession::builder(Harness::builder()).try_build().unwrap().into_harness().unwrap();
    let provider = ScriptedProvider::new(vec![ScriptStep::reasoning("deep thought")]);
    let handle = session
        .harness()
        .spawn(Agent::new(provider, Arc::new(Chat)))
        .prompt("reasoning")
        .execute()
        .await
        .unwrap();
    let agent = handle.id;

    let wait = session.wait_for_finished(agent, Duration::from_secs(5)).await;
    assert!(
        matches!(wait, WaitOutcome::Satisfied(_)),
        "scripted reasoning-only agent must reach AgentFinished within 5s",
    );

    let snapshot = handle.snapshot();
    let messages = snapshot.messages.clone();
    let assistant = messages
        .iter()
        .find(|m| m.role == Role::ASSISTANT)
        .expect("scripted provider must produce an assistant message");

    // Pin the exact Block surface: one Reasoning block, no Text
    // block with the same content.
    let reasoning_blocks: Vec<&Reasoning> =
        assistant.content.iter().filter_map(|b| b.as_any().downcast_ref::<Reasoning>()).collect();
    assert_eq!(
        reasoning_blocks.len(),
        1,
        "expected exactly one Reasoning block in assistant content, got {}. content_len={}",
        reasoning_blocks.len(),
        assistant.content.len(),
    );
    let bound = reasoning_blocks.first().expect("bound by the assertion above");
    assert_eq!(
        bound.text, "deep thought",
        "Reasoning block text must equal the value passed to ScriptStep::reasoning",
    );

    let text_blocks: Vec<&Text> =
        assistant.content.iter().filter_map(|b| b.as_any().downcast_ref::<Text>()).collect();
    assert!(
        text_blocks.is_empty(),
        "ScriptStep::reasoning must not produce any Text blocks; got {} Text block(s)",
        text_blocks.len(),
    );

    // ConversationPanel rendering bound: at least one rendered line
    // starts with "reasoning: " and contains the reasoning text.
    let panel = ConversationPanel::with_snapshot(agent, snapshot);
    let lines = panel.lines();
    let reasoning_line = lines.iter().find(|l| l.starts_with("reasoning: ")).unwrap_or_else(|| {
        panic!("ConversationPanel must render a 'reasoning: ' line; got lines={:?}", lines,)
    });
    assert!(
        reasoning_line.contains("deep thought"),
        "rendered reasoning line must contain the reasoning text; got {reasoning_line:?}",
    );

    let _ = session.shutdown().await;
}

/// Test 2 — `scripted_provider_text_with_think_tags_stays_as_text_block`.
///
/// Raw `&lt;think&gt;...&lt;/think&gt;` text on the text-only path stays a
/// single `Block::Text` with byte-exact equality. The harness-side
/// splitter is OUT of scope — splitting is `provider-openai`'s job —
/// so this pins the harness boundary precisely.
#[tokio::test(flavor = "multi_thread")]
async fn scripted_provider_text_with_think_tags_stays_as_text_block() {
    const RAW_PAYLOAD: &str = "<!-- think thinking --> answer";
    let session =
        DriverSession::builder(Harness::builder()).try_build().unwrap().into_harness().unwrap();
    let provider = ScriptedProvider::new(vec![ScriptStep::text(RAW_PAYLOAD)]);
    let handle = session
        .harness()
        .spawn(Agent::new(provider, Arc::new(Chat)))
        .prompt("think-tagged")
        .execute()
        .await
        .unwrap();
    let agent = handle.id;

    let wait = session.wait_for_finished(agent, Duration::from_secs(5)).await;
    assert!(matches!(wait, WaitOutcome::Satisfied(_)));

    let snapshot = handle.snapshot();
    let assistant = snapshot
        .messages
        .iter()
        .find(|m| m.role == Role::ASSISTANT)
        .expect("scripted text-only agent must produce an assistant message");

    let text_blocks: Vec<&Text> =
        assistant.content.iter().filter_map(|b| b.as_any().downcast_ref::<Text>()).collect();
    assert_eq!(
        text_blocks.len(),
        1,
        "raw think-tagged text must produce exactly one Text block; got {} Text block(s)",
        text_blocks.len(),
    );
    let bound = text_blocks.first().expect("bound by the assertion above");
    assert_eq!(
        bound.text, RAW_PAYLOAD,
        "Text block must equal the raw payload byte-for-byte (boundary pin: splitter is provider-openai-only)",
    );

    let reasoning_blocks: Vec<&Reasoning> =
        assistant.content.iter().filter_map(|b| b.as_any().downcast_ref::<Reasoning>()).collect();
    assert!(
        reasoning_blocks.is_empty(),
        "harness-side splitter must not engage on a ScriptStep::text payload; got {} Reasoning block(s)",
        reasoning_blocks.len(),
    );

    let _ = session.shutdown().await;
}

/// Helper for Test 3 — observe events directly off the bus so the
/// test can deterministically wait for at least one `TextDelta`
/// before issuing `request_cancel`. Avoids races against the
/// `session.stream()` lag-window arithmetic.
async fn observe_until_text_delta(
    mut rx: tokio::sync::broadcast::Receiver<Arc<ObservedEvent>>,
    deadline: tokio::time::Instant,
) -> Vec<Arc<dyn Event>> {
    let mut events: Vec<Arc<dyn Event>> = Vec::new();
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            panic!(
                "observe_until_text_delta: timed out without observing any TextDelta; got {events:?}",
            );
        }
        match tokio::time::timeout(remaining, rx.recv()).await {
            Ok(Ok(envelope)) => {
                let is_text_delta = envelope
                    .event
                    .as_any()
                    .downcast_ref::<harness_core::event::TextDelta>()
                    .is_some();
                events.push(envelope.event.clone());
                if is_text_delta {
                    return events;
                }
            }
            Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
            Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => {
                panic!("observe_until_text_delta: bus closed before any TextDelta; got {events:?}",);
            }
            Err(_) => panic!(
                "observe_until_text_delta: timed out without observing any TextDelta; got {events:?}",
            ),
        }
    }
}

/// Test 3 — `request_cancel_propagates_user_requested_reason`.
///
/// Deterministic-barrier cancellation: the scripted provider emits
/// exactly one `Delta::Text` before awaiting a `Notify`; the test
/// subscribes to the bus, waits for the `TextDelta` event, then
/// issues `request_cancel` while the agent is guaranteed to be
/// in-flight. The Notify is then released so the provider can emit
/// its terminal `Done`.
#[tokio::test(flavor = "multi_thread")]
async fn request_cancel_propagates_user_requested_reason() {
    let session =
        DriverSession::builder(Harness::builder()).try_build().unwrap().into_harness().unwrap();
    let (provider, gate) = GatedScriptedProvider::new("a");
    let rx = session.harness().subscribe();
    let handle = session
        .harness()
        .spawn(Agent::new(provider as Arc<dyn Provider>, Arc::new(Chat)))
        .prompt("cancel me")
        .execute()
        .await
        .unwrap();
    let agent = handle.id;

    // Wait until the scripted provider's first TextDelta has been
    // dispatched onto the bus. After this point the agent is
    // guaranteed to be blocked inside `complete().next()` awaiting
    // the gate Notify, which is the deterministic in-flight window.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let observed = observe_until_text_delta(rx.resubscribe(), deadline).await;
    assert!(
        observed
            .iter()
            .any(|ev| ev.as_any().downcast_ref::<harness_core::event::TextDelta>().is_some()),
        "barrier: scripted provider must have dispatched its TextDelta before we cancel",
    );

    let outcome = session.request_cancel(agent);
    assert_eq!(
        outcome,
        harness_driver::CancelOutcome::Requested,
        "request_cancel against the live in-flight agent must yield Requested",
    );

    // Release the provider gate so it can complete and emit
    // AgentFinished with the cancellation error. Without this the
    // agent stays parked and the wait below hangs.
    gate.notify_one();

    let wait = session.wait_for_finished(agent, Duration::from_secs(5)).await;
    let finished_event = match &wait {
        WaitOutcome::Satisfied(ev) => ev,
        WaitOutcome::Timeout => {
            panic!("request_cancel must surface AgentFinished within 5s; wait=Timeout",)
        }
        WaitOutcome::Closed => {
            panic!("request_cancel must surface AgentFinished within 5s; session stream closed",)
        }
    };
    let envelope_event = match finished_event {
        EventStreamOutcome::Event(envelope) => envelope.event.clone(),
        EventStreamOutcome::Lagged { from, to } => panic!(
            "unexpected Lagged outcome while waiting for AgentFinished: range=({from}, {to})",
        ),
        EventStreamOutcome::Closed => {
            panic!("session stream closed before AgentFinished was observed");
        }
    };
    let finished = envelope_event
        .as_any()
        .downcast_ref::<AgentFinished>()
        .expect("observed event is AgentFinished");
    let err = finished.error.clone().unwrap_or_else(|| {
        panic!("AgentFinished.error must be set after request_cancel; got None")
    });

    assert!(
        err.contains("UserRequested"),
        "AgentFinished.error must carry 'UserRequested' substring from \
         Error::Cancelled(CancelReason::UserRequested); got {err:?}",
    );
    assert!(
        err.contains("cancelled"),
        "AgentFinished.error must be flagged as a cancellation; got {err:?}",
    );

    // Diagnose bonus: the correlated diagnostic report observes the
    // join failure through the terminal event.
    let report = session.diagnose(agent, wait);
    assert!(
        report.agent_join.is_err(),
        "session.diagnose must surface the join error from the cancelled agent",
    );

    let _ = session.shutdown().await;
}

/// Test 4 — `owner_drop_propagates_owner_dropped_reason`.
///
/// Builds a fresh `Harness`, spawns a Notify-gated scripted provider
/// so the agent is guaranteed to be in-flight, then drops the
/// original `Harness` (the dispatch-handle owner — this is what the
/// `4ad8515` `Harness::Drop` fix gates on). The harness's
/// `cancel_root` cancels; the agent observes its `cancel` token and
/// exits through `Error::Cancelled(CancelReason::X)`.
///
/// KNOWN GAP — documented follow-up: the runtime emits
/// `CancelReason::UserRequested` for both `request_cancel` and
/// owner-drop paths. `CancelReason::OwnerDropped` is defined in
/// `harness-core/src/error.rs` and is the documented intent, but the
/// runtime does not distinguish the two sources today
/// (see `harness-core/src/session.rs:306`,
/// `harness-core/src/session.rs:163`,
/// `harness-core/src/session.rs:229` — all return
/// `CancelReason::UserRequested`). The strict `OwnerDropped`
/// assertion is marked `#[ignore]` until the propagation is wired
/// through.
#[tokio::test(flavor = "multi_thread")]
async fn owner_drop_propagates_owner_dropped_reason() {
    // Build a *fresh* Harness so we control the dispatch-handle
    // owner. Skip DriverSession: we want to observe the agent
    // through its own bus without an outer driver wrapper.
    let harness = Harness::builder().try_build().expect("harness build");
    let (provider, gate) = GatedScriptedProvider::new("a");

    // Subscribe before spawn so the broadcast channel has at least
    // one receiver when the dispatch task fires AgentFinished.
    let rx = harness.subscribe();
    let handle = harness
        .spawn(Agent::new(provider as Arc<dyn Provider>, Arc::new(Chat)))
        .prompt("drop me")
        .execute()
        .await
        .unwrap();

    // Wait until the scripted provider's first TextDelta has been
    // dispatched onto the bus. After this point the agent is
    // guaranteed to be blocked inside `complete().next()` awaiting
    // the gate Notify, which is the deterministic in-flight window.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let observed = observe_until_text_delta(rx.resubscribe(), deadline).await;
    assert!(
        observed
            .iter()
            .any(|ev| ev.as_any().downcast_ref::<harness_core::event::TextDelta>().is_some()),
        "barrier: scripted provider must have dispatched its TextDelta before we drop the owner",
    );

    // Drop the *original* Harness — this is the dispatch-handle
    // owner. Per `4ad8515`, this is the only drop that cancels
    // `cancel_root`. Non-owning clones do not cancel.
    drop(harness);

    // The deterministic, race-free observation channel is the
    // `AgentHandle::join()` future: it awaits the agent's join
    // task directly, which holds the policy result (the inner
    // `Error::Cancelled(...)` returned by `policy.run` after
    // observing `cancel.cancelled()`). `AgentFinished.error` is
    // sourced from the same `Err` via `err_str`; either path is
    // valid for observing the cancellation, but `handle.join()` is
    // immune to the dispatch-task teardown race that affects the
    // bus subscriber.
    let join_result = handle.join().await;
    let err = match join_result {
        Err(e) => e.to_string(),
        Ok(_) => panic!(
            "agent joined with Ok after owner drop; cancel must propagate to the policy's Err return",
        ),
    };
    assert!(
        err.contains("cancelled"),
        "agent's join error must carry 'cancelled' after owner drop; got {err:?}",
    );

    // The gate is never signalled on the drop path; release it so
    // the provider stream returns and the runtime reaches a
    // quiescent state under any leftover observers.
    gate.notify_one();
    let _ = rx; // explicit drop for clarity (rx was used by observe_until_text_delta)
}

/// Strict `OwnerDropped` propagation test.
///
/// Same harness as Test 4 above, but asserts the specific reason.
/// The runtime now threads the `cancel_root`-vs-`request_cancel`
/// distinction through to `Error::Cancelled` via
/// [`harness_core::CancelToken`]: `Harness::Drop` stamps
/// `OwnerDropped` on the shared root before cancelling, and each
/// session cancellation arm reads its token's reason rather than
/// hard-coding `UserRequested`.
#[tokio::test(flavor = "multi_thread")]
async fn owner_drop_emits_specific_owner_dropped_reason() {
    let harness = Harness::builder().try_build().expect("harness build");
    let (provider, gate) = GatedScriptedProvider::new("a");
    let rx = harness.subscribe();
    let handle = harness
        .spawn(Agent::new(provider as Arc<dyn Provider>, Arc::new(Chat)))
        .prompt("drop me")
        .execute()
        .await
        .unwrap();

    let _ = observe_until_text_delta(
        rx.resubscribe(),
        tokio::time::Instant::now() + Duration::from_secs(5),
    )
    .await;
    drop(harness);
    let join_result = handle.join().await;
    gate.notify_one();
    let err = match join_result {
        Err(e) => e.to_string(),
        Ok(_) => panic!(
            "agent joined with Ok after owner drop; cancel must propagate to the policy's Err return",
        ),
    };
    assert!(
        err.contains("OwnerDropped"),
        "agent's join error must carry 'OwnerDropped' substring after owner drop; got {err:?}",
    );
}

/// Test 5 — bus subscriber observes AgentFinished after owner drop.
#[tokio::test(flavor = "multi_thread")]
async fn bus_subscriber_observes_agent_finished_after_drop() {
    let harness = Harness::builder().try_build().expect("harness build");
    let (provider, gate) = GatedScriptedProvider::new("a");
    let mut rx = harness.subscribe();
    let handle = harness
        .spawn(Agent::new(provider as Arc<dyn Provider>, Arc::new(Chat)))
        .prompt("drop me")
        .execute()
        .await
        .unwrap();
    let agent = handle.id;
    let _ = observe_until_text_delta(
        rx.resubscribe(),
        tokio::time::Instant::now() + Duration::from_secs(5),
    )
    .await;
    drop(harness);
    let finished = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match rx.recv().await {
                Ok(envelope) => {
                    if let Some(event) = envelope.event.as_any().downcast_ref::<AgentFinished>() {
                        if event.agent == agent {
                            break true;
                        }
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(e) => panic!("bus closed before AgentFinished: {e}"),
            }
        }
    })
    .await
    .expect("timed out waiting for AgentFinished");
    assert!(finished, "AgentFinished must be observed for dropped agent");
    gate.notify_one();
}

/// Test 6 — multi-agent generalization of Test 5.
#[tokio::test(flavor = "multi_thread")]
async fn multi_agent_drop_observers_all_finished_events() {
    const N: usize = 8;

    let harness = Harness::builder().try_build().expect("harness build");
    let (provider, gate) = GatedScriptedProvider::new("a");
    let provider: Arc<dyn Provider> = provider as Arc<dyn Provider>;
    let mut rx = harness.subscribe();

    // Subscribe before spawn. Spawn N concurrent agents sharing the
    // same gate so all are pinned at the same deterministic barrier.
    let mut spawned: HashSet<AgentId> = HashSet::new();
    for _ in 0..N {
        let handle = harness
            .spawn(Agent::new(provider.clone() as Arc<dyn Provider>, Arc::new(Chat)))
            .prompt("drop me")
            .execute()
            .await
            .expect("agent spawn");
        spawned.insert(handle.id);
    }

    // Wait for each agent's MessageAppended envelope so we know each
    // is alive. Set-equality is the contract. The receive itself is
    // bounded by `timeout_at` so a sender-lifetime regression cannot
    // stall the test binary indefinitely.
    let deadline_live = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut live: HashSet<AgentId> = HashSet::new();
    loop {
        match tokio::time::timeout_at(deadline_live, rx.recv()).await {
            Err(_) => break, // deadline reached
            Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
            Ok(Err(_)) => break, // bus closed
            Ok(Ok(envelope)) => {
                if let Some(ev) = envelope.event.as_any().downcast_ref::<MessageAppended>() {
                    live.insert(ev.agent);
                }
            }
        }
    }
    assert_eq!(live, spawned, "all N agents must be live before drop");

    // Drop then release the gate so all N join tasks drain in parallel.
    drop(harness);
    gate.notify_waiters();

    // Observe AgentFinished for all N within 1 second. Collection
    // continues through the deadline (and bus closure) rather than
    // short-circuiting on `finished.len() == N`, so a spurious
    // `AgentFinished` arriving after the N expected IDs is also
    // observed and surfaced by the set-equality assertion.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
    let mut finished: HashSet<AgentId> = HashSet::new();
    loop {
        match tokio::time::timeout_at(deadline, rx.recv()).await {
            Err(_) => break, // deadline reached
            Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
            Ok(Err(_)) => break, // bus closed
            Ok(Ok(envelope)) => {
                if let Some(ev) = envelope.event.as_any().downcast_ref::<AgentFinished>() {
                    finished.insert(ev.agent);
                }
            }
        }
    }

    assert_eq!(
        finished, spawned,
        "every spawned agent must have its AgentFinished observed within 1s of drop; \
         missing: {:?}, spurious: {:?}, expected: {:?}",
        spawned.difference(&finished).collect::<Vec<_>>(),
        finished.difference(&spawned).collect::<Vec<_>>(),
        spawned,
    );
}

/// Test 7 — `tui_session_quit_handle_stops_step_loop`.
///
/// Programmatic quit through `TuiSession::quit_handle().quit()`. The
/// next `step()` returns `StepOutcome::Quit`; the loop exits
/// promptly (within a small iteration cap so a missing signal path
/// fails loudly with a tight bound).
#[tokio::test(flavor = "multi_thread")]
async fn tui_session_quit_handle_stops_step_loop() {
    let built = DriverSession::builder(Harness::builder())
        .mode(EventMode::WithTui { width: 40, height: 5 })
        .try_build()
        .unwrap();
    let mut tui = built.into_tui().expect("WithTui session must project onto TuiSession");

    // Plant the cancel before driving the loop so the first
    // observable step observes it.
    let handle = tui.quit_handle();
    handle.quit();

    let max_iters: usize = 32;
    let mut seen_quit = false;
    for i in 0..max_iters {
        match tui.step() {
            Ok(StepOutcome::Quit) => {
                seen_quit = true;
                break;
            }
            Ok(_) => {
                // Drew/NoOp are fine while waiting for the runtime
                // to observe the cancel signal.
            }
            Err(e) => panic!("step() must not fail on offscreen test backend: {e:?}"),
        }
        // Cap the wall-clock too in case the cancel propagation
        // misses a step path entirely.
        if i == max_iters - 1 {
            panic!("step loop never observed Quit within {max_iters} iterations");
        }
    }
    assert!(seen_quit, "step loop must return StepOutcome::Quit after quit_handle().quit()");
}

/// Test 8 — `scripted_provider_reasoning_deltas_drive_live_event_and_final_block`.
///
/// Exercises both halves of the ISS-002 fix in a single integration:
/// (a) the live `ReasoningDelta` event fires for each
/// `Delta::Reasoning(s)` the scripted provider emits, and (b) the
/// consumer accumulates those deltas into a `Block::Reasoning`
/// (because `Done.content` has no reasoning pre-seeded, the dedup
/// check passes and the consumer injects one). This is the strict
/// contract from the original plan: the test must observe the event
/// on the bus AND the reasoning block in the snapshot.
#[tokio::test(flavor = "multi_thread")]
async fn scripted_provider_reasoning_deltas_drive_live_event_and_final_block() {
    const REASONING_TEXT: &str = "deep thought";

    let session =
        DriverSession::builder(Harness::builder()).try_build().unwrap().into_harness().unwrap();

    // Subscribe BEFORE the agent spawns so every dispatched event is
    // observable through the broadcast receiver.
    let mut rx = session.harness().subscribe();

    let provider = ScriptedProvider::new(vec![ScriptStep::reasoning_deltas(REASONING_TEXT)]);
    let handle = session
        .harness()
        .spawn(Agent::new(provider, Arc::new(Chat)))
        .prompt("reasoning-deltas")
        .execute()
        .await
        .unwrap();
    let agent = handle.id;

    // Wait until the agent is finished so the snapshot is fully
    // materialised and the bus has dispatched every delta event.
    let wait = session.wait_for_finished(agent, Duration::from_secs(5)).await;
    assert!(matches!(wait, WaitOutcome::Satisfied(_)));

    // Drain the bus and collect all observed ReasoningDelta events.
    // The scripted provider chunks the text by character, so the
    // event bus should observe each character as its own event with
    // text equal to that character.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut reasoning_delta_texts: Vec<String> = Vec::new();
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        match tokio::time::timeout(remaining, rx.recv()).await {
            Ok(Ok(envelope)) => {
                if let Some(rd) =
                    envelope.event.as_any().downcast_ref::<harness_core::event::ReasoningDelta>()
                {
                    if rd.agent == agent {
                        reasoning_delta_texts.push(rd.text.clone());
                    }
                }
            }
            Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
            Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => break,
            Err(_) => break,
        }
    }

    // Pin the live event path: the event bus observed at least one
    // ReasoningDelta for the agent. (SC-4 / SC-7.)
    assert!(
        !reasoning_delta_texts.is_empty(),
        "expected at least one ReasoningDelta event for the agent; got {} (consumer did not fire the live event). AgentFinished observed? {}",
        reasoning_delta_texts.len(),
        matches!(wait, WaitOutcome::Satisfied(_)),
    );
    let concatenated: String = reasoning_delta_texts.iter().cloned().collect();
    assert_eq!(
        concatenated, REASONING_TEXT,
        "ReasoningDelta events must concatenate in delivery order to the full reasoning text. got events={:?} concatenated={:?}",
        reasoning_delta_texts, concatenated
    );

    // Pin the consumer accumulation path: the snapshot's assistant
    // message has exactly one `Block::Reasoning` (the dedup-injected
    // one because `Done.content` was empty) and that block's text is
    // the full reasoning string. (SC-1 / SC-2 / SC-7.)
    let snapshot = handle.snapshot();
    let assistant = snapshot
        .messages
        .iter()
        .find(|m| m.role == Role::ASSISTANT)
        .expect("scripted reasoning-deltas agent must produce an assistant message");

    let reasoning_blocks: Vec<&Reasoning> =
        assistant.content.iter().filter_map(|b| b.as_any().downcast_ref::<Reasoning>()).collect();
    assert_eq!(
        reasoning_blocks.len(),
        1,
        "expected exactly one Reasoning block in assistant content; got {} (dedup path: consumer injects when Done.content lacks reasoning).",
        reasoning_blocks.len(),
    );
    assert_eq!(
        reasoning_blocks.first().expect("bound by len==1").text,
        REASONING_TEXT,
        "consumer-accumulated Reasoning block text must equal the full reasoning text emitted as deltas",
    );

    // Pin SC-5: no Text block was produced by the reasoning-deltas
    // provider because reasoning MUST NOT drive TextDelta events and
    // the assistant's content does not contain text from reasoning.
    let text_blocks: Vec<&Text> =
        assistant.content.iter().filter_map(|b| b.as_any().downcast_ref::<Text>()).collect();
    assert!(
        text_blocks.is_empty(),
        "ScriptStep::reasoning_deltas must not produce any Text blocks (reasoning MUST NOT leak into assistant prose); got {} Text block(s)",
        text_blocks.len(),
    );

    // SC-6 (ConversationPanel reasoning rendering) lives in
    // `crates/frontend-tui/src/builtins/conversation.rs::tests`
    // where the private `handle_core_event` method is in scope.
    // This test focuses on (a) the live event and (b) the
    // consumer accumulation paths through the harness wire.

    let _ = session.shutdown().await;
}

/// Test 9 — `multi_agent_router_delegates_to_worker`.
///
/// End-to-end coverage for the customer-lens multi-agent pattern:
/// a router agent uses `task_tool(worker_agent)` to delegate work,
/// the worker returns a known response, the router's final answer
/// incorporates that response, and the bus sees both agents'
/// lifecycle events in the correct order. Existing unit tests in
/// `crates/tools/src/sub_agent.rs` cover the `task` tool's
/// mechanics in isolation; this test pins the driver-level
/// integration that no unit test currently covers.
///
/// Test shape:
/// 1. Build a scripted `worker_provider` that returns a known string
///    (`"worker-done-42"`).
/// 2. Wrap the worker as `task_tool(worker)` — the `task` tool
///    delegates a prompt to the worker and returns its final response.
/// 3. Build a scripted `router_provider` that yields a `task` tool
///    call on the first call (forcing the router's `Chat` policy
///    through the tool-call → result → final-answer path) followed
///    by a plain text reply that includes the worker's response.
/// 4. Subscribe to the bus BEFORE spawning the router so every
///    dispatched event is observable.
/// 5. Spawn the router via the public `Harness::spawn` API.
/// 6. Assert the router's final answer contains the worker's
///    response string.
/// 7. Drain the bus and assert the lifecycle event ordering:
///    `AgentSpawned(router)` → `AgentSpawned(worker)` →
///    `MessageAppended(worker)` → `AgentFinished(worker)` →
///    `MessageAppended(router)` → `AgentFinished(router)`.
///
/// The lifecycle ordering pins the task tool's `await` semantics:
/// the router's tool call blocks until the worker finishes, so the
/// worker's `AgentFinished` must precede the router's
/// `AgentFinished`. The worker's `MessageAppended` precedes its
/// `AgentFinished` because `session.call` pushes the message to
/// history and emits `MessageAppended` before the policy returns.
#[tokio::test(flavor = "multi_thread")]
async fn multi_agent_router_delegates_to_worker() {
    // 1. Worker: scripted provider returns a known string.
    let worker_response = "worker-done-42";
    let worker_provider = ScriptedProvider::new(vec![ScriptStep::text(worker_response)]);
    let worker = Agent::new(worker_provider, Arc::new(Chat));

    // 2. Router: scripted provider calls the `task` tool first
    //    (forcing the Chat policy through the tool-call path),
    //    then a plain text reply that incorporates the worker's
    //    response. The tool-call id is unique per call; the
    //    `ScriptStep::tool_call` constructor requires (id, name,
    //    input).
    let router_provider = ScriptedProvider::new(vec![
        ScriptStep::tool_call("task-call-1", "task", json!({ "prompt": "do the work" })),
        ScriptStep::text(format!("router received: {worker_response}")),
    ]);
    let router = Agent::new(router_provider, Arc::new(Chat)).tool(task_tool(worker));

    // 3. Build the harness; subscribe to the bus BEFORE spawning so
    //    every dispatched event is observable through the receiver.
    let harness = Harness::builder().try_build().expect("harness build");
    let mut rx = harness.subscribe();

    // 4. Spawn the router.
    let handle = harness
        .spawn(router)
        .prompt("delegate to the worker")
        .execute()
        .await
        .expect("router spawn");
    let router_id = handle.id;

    // 5. Assert the router joined OK and produced the expected text.
    let result = handle.join().await.expect("router join");
    let result_text = result.text();
    assert!(
        result_text.contains(worker_response),
        "router's final answer must include worker's response; got {result_text:?}",
    );

    // 6. Drain the bus and assert lifecycle event ordering. We
    //    expect both `AgentFinished` events to arrive within a
    //    small bounded window after `handle.join()` returns.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut observed: Vec<(String, harness_core::AgentId)> = Vec::new();
    let mut router_finished_seen = false;
    let mut worker_finished_seen = false;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if router_finished_seen && worker_finished_seen {
            break;
        }
        if remaining.is_zero() {
            panic!(
                "multi_agent_router_delegates_to_worker: bus drain timed out; observed={observed:?}",
            );
        }
        match tokio::time::timeout(remaining, rx.recv()).await {
            Ok(Ok(envelope)) => {
                let ev = &envelope.event;
                let agent = ev.agent();
                if let Some(spawned) = ev.as_any().downcast_ref::<AgentSpawned>() {
                    observed.push(("AgentSpawned".to_string(), spawned.agent));
                } else if let Some(appended) = ev.as_any().downcast_ref::<MessageAppended>() {
                    observed.push(("MessageAppended".to_string(), appended.agent));
                } else if let Some(finished) = ev.as_any().downcast_ref::<AgentFinished>() {
                    observed.push(("AgentFinished".to_string(), finished.agent));
                    if finished.agent == router_id {
                        router_finished_seen = true;
                    } else {
                        worker_finished_seen = true;
                    }
                }
                let _ = agent; // explicit read for clarity; agent id is captured per-kind above.
            }
            Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
            Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => break,
            Err(_) => panic!(
                "multi_agent_router_delegates_to_worker: bus drain timed out; observed={observed:?}",
            ),
        }
    }

    // 7. Discover worker_id from the second AgentSpawned event.
    //    The router's AgentSpawned is the first; the worker's is
    //    the second.
    let spawn_events: Vec<_> =
        observed.iter().filter(|(k, _)| k == "AgentSpawned").collect();
    assert_eq!(
        spawn_events.len(),
        2,
        "expected exactly two AgentSpawned events (router + worker); got {spawn_events:?}",
    );
    let discovered_router_id = spawn_events[0].1;
    let worker_id = spawn_events[1].1;
    assert_eq!(
        discovered_router_id, router_id,
        "first AgentSpawned must be the router; got {discovered_router_id:?}",
    );

    // 8. Pin the lifecycle ordering on the relative sequence of
    //    (kind, agent) pairs. This intentionally tolerates
    //    interleaved events like TurnStarted / ToolCallRequested
    //    that fall outside the asserted kinds; only the listed
    //    events' relative order is pinned.
    fn index_of(
        observed: &[(String, harness_core::AgentId)],
        kind: &str,
        agent: harness_core::AgentId,
    ) -> Option<usize> {
        observed.iter().position(|(k, a)| k == kind && *a == agent)
    }
    let router_spawn = index_of(&observed, "AgentSpawned", router_id)
        .expect("router AgentSpawned must be observed");
    let worker_spawn = index_of(&observed, "AgentSpawned", worker_id)
        .expect("worker AgentSpawned must be observed");
    let worker_message = index_of(&observed, "MessageAppended", worker_id)
        .expect("worker MessageAppended must be observed");
    let worker_finished = index_of(&observed, "AgentFinished", worker_id)
        .expect("worker AgentFinished must be observed");
    // The router emits multiple MessageAppended events: the seed
    // replay (user prompt), the first call's tool_use assistant
    // message, the dispatch's tool_results message, and the second
    // call's final text assistant message. The LAST router
    // MessageAppended is the final text reply — that's the one that
    // must arrive AFTER the worker's AgentFinished to satisfy the
    // task-tool's await semantics.
    let router_message = observed
        .iter()
        .enumerate()
        .filter(|(_, (k, a))| k == "MessageAppended" && *a == router_id)
        .last()
        .map(|(i, _)| i)
        .expect("at least one router MessageAppended must be observed");
    let router_finished = index_of(&observed, "AgentFinished", router_id)
        .expect("router AgentFinished must be observed");

    assert!(
        router_spawn < worker_spawn,
        "router AgentSpawned must precede worker AgentSpawned; observed={observed:?}",
    );
    assert!(
        worker_spawn < worker_message,
        "worker AgentSpawned must precede worker MessageAppended; observed={observed:?}",
    );
    assert!(
        worker_message < worker_finished,
        "worker MessageAppended must precede worker AgentFinished; observed={observed:?}",
    );
    assert!(
        worker_finished < router_message,
        "worker AgentFinished must precede the router's final MessageAppended \
         (router awaits the worker via the task tool); observed={observed:?}",
    );
    assert!(
        router_message < router_finished,
        "router's final MessageAppended must precede router AgentFinished; observed={observed:?}",
    );
}
