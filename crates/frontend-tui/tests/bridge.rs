//! Direct test for [`HarnessBridge::snapshot`](frontend_tui::HarnessBridge::snapshot).
//!
//! Pins the three-state contract end-to-end through the public
//! [`Tui::builder`](frontend_tui::Tui::builder) construction path:
//!
//! - `snapshot(live_agent_id)` returns `Some(snapshot)` with the user-prompt message already in
//!   `messages` while the provider is mid-call.
//! - `snapshot(unknown_agent_id)` returns `None` for an id the runtime never knew about.
//! - `snapshot(finished_agent_id)` returns `None` after the `AgentFinished` event has been observed
//!   on the harness bus.
//!
//! The "live" assertion uses a `Notify`-gated scripted provider so
//! the test deterministically observes the agent mid-stream rather
//! than racing the scripted provider's natural completion. Mirrors
//! the `GatedScriptedProvider` pattern from
//! `harness-driver/tests/multi_agent_orchestrator.rs`.

#[path = "../../harness-core/tests/common/mod.rs"]
mod common;

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use common::ScriptStep;
use common::ScriptedProvider;
use frontend_tui::Tui;
use futures::stream::BoxStream;
use harness_core::Agent;
use harness_core::AgentId;
use harness_core::Chat;
use harness_core::Harness;
use harness_core::ObservedEvent;
use harness_core::Provider;
use harness_core::Role;
use harness_core::Text;
use harness_core::event::AgentFinished;
use harness_core::event::TextDelta;
use harness_core::provider::Delta;
use harness_core::provider::ProviderEvent;
use harness_core::provider::Request;
use harness_core::provider::StopReason;
use harness_core::provider::Usage;
use tokio::sync::Notify;

/// User prompt that drives the scripted agent under test. Pinned here so
/// the snapshot assertions can match byte-for-byte.
const PROMPT: &str = "bridge-snapshot-prompt";

/// Assistant text the gated provider emits on `Done`. Used by the
/// separate "finished" check below.
const RESPONSE: &str = "bridge-snapshot-response";

/// A scripted provider that yields exactly one `Delta::Text` and then
/// blocks on a `Notify` gate before emitting the terminal `Done`.
///
/// Mirrors `GatedScriptedProvider` from
/// `harness-driver/tests/multi_agent_orchestrator.
/// rs::request_cancel_propagates_user_requested_reason`, trimmed down to the bridge-snapshot test:
/// one delta + a gate, no tooling, no cancellation paths.
struct GatedScriptedProvider {
    response: &'static str,
    gate: Arc<Notify>,
}

#[async_trait]
impl Provider for GatedScriptedProvider {
    fn complete(&self, _request: Request) -> BoxStream<'static, ProviderEvent> {
        let response = self.response;
        let gate = self.gate.clone();
        Box::pin(async_stream::stream! {
            yield ProviderEvent::Delta(Delta::Text("a".into()));
            gate.notified().await;
            yield ProviderEvent::Done {
                content: vec![Box::new(Text { text: response.into() })],
                stop: StopReason::EndTurn,
                usage: Usage { input_tokens: 1, output_tokens: 1 },
            };
        })
    }
}

impl GatedScriptedProvider {
    fn new(response: &'static str) -> (Arc<Self>, Arc<Notify>) {
        let gate = Arc::new(Notify::new());
        let provider = Arc::new(Self { response, gate: gate.clone() });
        (provider, gate)
    }
}

/// Drain the harness envelope bus until at least one `TextDelta` has
/// been dispatched, with a 5s deadline. Once this returns the agent is
/// guaranteed to be parked inside `complete()` awaiting the gate
/// `Notify`, so the caller has a deterministic in-flight window to
/// query `bridge.snapshot(agent_id)`.
async fn observe_until_text_delta(
    rx: &mut tokio::sync::broadcast::Receiver<Arc<ObservedEvent>>,
    deadline: tokio::time::Instant,
) {
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            panic!("observe_until_text_delta: deadline reached before any TextDelta");
        }
        match tokio::time::timeout(remaining, (*rx).recv()).await {
            Ok(Ok(envelope)) => {
                if envelope.event.as_any().downcast_ref::<TextDelta>().is_some() {
                    return;
                }
            }
            Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
            Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => {
                panic!("observe_until_text_delta: bus closed before any TextDelta");
            }
            Err(_) => panic!("observe_until_text_delta: timed out without any TextDelta"),
        }
    }
}

/// Drain the envelope bus until at least `expected` `AgentFinished`
/// events have been observed, with a 5s deadline.
async fn await_agent_finished(
    rx: &mut tokio::sync::broadcast::Receiver<Arc<ObservedEvent>>,
    expected: usize,
) {
    let res = tokio::time::timeout(Duration::from_secs(5), async {
        let mut seen = 0usize;
        while seen < expected {
            match (*rx).recv().await {
                Ok(envelope) => {
                    if envelope.event.as_any().downcast_ref::<AgentFinished>().is_some() {
                        seen += 1;
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
        seen
    })
    .await;
    let seen = res.unwrap_or_else(|_| panic!("await_agent_finished: timed out after 5s"));
    assert!(seen >= expected, "expected at least {expected} AgentFinished, observed {seen}",);
}

/// `HarnessBridge::snapshot` returns `Some(snapshot)` while the agent
/// is in-flight (with a populated history), `None` for an unknown id,
/// and `None` again after the agent has finished.
#[tokio::test(flavor = "multi_thread")]
async fn bridge_snapshot_returns_some_for_live_none_for_unknown_and_finished() {
    let harness = Harness::builder().try_build().expect("harness build");
    let tui = Tui::builder().build(&harness);
    let bridge = tui.bridge();

    // Subscribe before spawn so the broadcast channel has a receiver
    // when `AgentSpawned`, `TextDelta`, and `AgentFinished` fire.
    let mut rx = harness.subscribe();

    let (provider, gate) = GatedScriptedProvider::new(RESPONSE);
    let handle = harness
        .spawn(
            Agent::new(provider as Arc<dyn Provider>, Arc::new(Chat)),
            harness_core::Seed::Prompt(PROMPT.into()),
        )
        .execute()
        .await
        .expect("spawn should succeed");
    let agent_id = handle.id;

    // Step 1 — live agent: wait until the scripted provider has
    // dispatched its single TextDelta. After this point the agent is
    // parked inside `complete().next()` awaiting the gate Notify,
    // so `bridge.snapshot(agent_id)` sees the live agent with the
    // user-prompt message already in history.
    observe_until_text_delta(&mut rx, tokio::time::Instant::now() + Duration::from_secs(5)).await;

    let live =
        bridge.snapshot(agent_id).expect("snapshot of live in-flight agent must return Some");
    let live_messages = live.messages.clone();
    assert!(!live_messages.is_empty(), "live snapshot must contain at least the user prompt",);
    let user = live_messages
        .iter()
        .find(|m| m.role == Role::USER)
        .expect("live snapshot must contain the user message from the Seed::Prompt(PROMPT)");
    assert_eq!(user.text(), PROMPT, "user message text must equal the prompt byte-for-byte",);

    // Step 2 — unknown id: alloc an id the runtime never knew about
    // and confirm `snapshot` returns `None`.
    let unknown_id = AgentId::alloc();
    assert!(
        bridge.snapshot(unknown_id).is_none(),
        "snapshot of an unknown agent id must return None",
    );

    // Step 3 — finished agent: release the gate, await AgentFinished,
    // then poll `snapshot` until it returns `None` (the runtime
    // removes the agent from the live map as part of the
    // AgentFinished emission).
    gate.notify_one();
    await_agent_finished(&mut rx, 1).await;

    let mut finished_snapshot = bridge.snapshot(agent_id);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while finished_snapshot.is_some() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
        finished_snapshot = bridge.snapshot(agent_id);
    }
    assert!(
        finished_snapshot.is_none(),
        "snapshot of a finished agent must return None after AgentFinished",
    );

    // Step 4 — sanity: the unknown id remains None after the
    // finished agent drops out of the live map.
    assert!(
        bridge.snapshot(unknown_id).is_none(),
        "snapshot of an unknown agent id must still return None",
    );

    drop(tui);
    let _ = harness.shutdown().await;
}

/// `HarnessBridge::snapshot` returns `Some(snapshot)` for a freshly
/// completed scripted agent via the standard (non-gated) provider.
///
/// This second test exists so the finished-state contract is also
/// pinned against the simpler scripted provider — no `Notify`, no
/// async-stream emission — to catch regressions in the basic path.
/// It uses the same `ScriptedProvider` from
/// `crates/harness-core/tests/common/mod.rs` that every other
/// harness-core test consumes.
#[tokio::test(flavor = "multi_thread")]
async fn bridge_snapshot_pins_finished_state_for_non_gated_provider() {
    let harness = Harness::builder().try_build().expect("harness build");
    let tui = Tui::builder().build(&harness);
    let bridge = tui.bridge();
    let mut rx = harness.subscribe();

    let provider = ScriptedProvider::new(vec![ScriptStep::text(RESPONSE)]);
    let handle = harness
        .spawn(Agent::new(provider, Arc::new(Chat)), harness_core::Seed::Prompt(PROMPT.into()))
        .execute()
        .await
        .expect("spawn should succeed");
    let agent_id = handle.id;

    await_agent_finished(&mut rx, 1).await;

    // Once AgentFinished has been observed, the agent is gone from
    // the live map; snapshot must reflect that.
    let mut finished_snapshot = bridge.snapshot(agent_id);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while finished_snapshot.is_some() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
        finished_snapshot = bridge.snapshot(agent_id);
    }
    assert!(
        finished_snapshot.is_none(),
        "snapshot must return None after AgentFinished for the non-gated scripted provider",
    );

    let unknown_id = AgentId::alloc();
    assert!(bridge.snapshot(unknown_id).is_none());

    drop(tui);
    let _ = harness.shutdown().await;
}
