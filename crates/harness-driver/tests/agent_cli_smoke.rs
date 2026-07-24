//! Smoke test for the `examples/agent-cli` spawn pattern.
//!
//! The example launches an `Interactive`-policy agent that sits
//! on its mailbox's `next_signal().await` until the user types
//! their first message. The harness's spawn builder refuses to
//! dispatch without one of `prompt()`, `history()`, or
//! `resume_from()` (see `crates/harness-core/src/spawn.rs:217-222`).
//! For a mailbox-driven agent, `.history(Vec::new())` is the
//! correct seed — there is no first message; the policy will
//! receive its first user input via a `Deliver` signal.
//!
//! This test pins that pattern without requiring an API key: a
//! scripted provider stands in for the model, and the test
//! observes the agent going through one full turn after the
//! mailbox signal lands.

#[path = "../../harness-core/tests/common/mod.rs"]
mod common;

use std::sync::Arc;
use std::time::Duration;

use common::ScriptStep;
use common::ScriptedProvider;
use harness_core::Agent;
use harness_core::Block;
use harness_core::Content;
use harness_core::Harness;
use harness_core::Interactive;
use harness_core::Signal;
use harness_core::Text;
use harness_core::event::AgentFinished;
use harness_core::event::MessageAppended;
use harness_core::mailbox::Delivery;
use harness_core::provider::Provider;

/// Spawns an `Interactive`-policy agent with `.history(Vec::new())`,
/// pushes a single `Deliver` signal through the public `Address`
/// API, observes the agent's first turn (user message echoed,
/// scripted assistant reply), and then sends `Interrupt` to
/// terminate the policy (Interactive never self-finishes — it
/// loops on `next_signal().await` until interrupted or the
/// harness shuts down).
#[tokio::test(flavor = "multi_thread")]
async fn agent_cli_spawn_with_empty_history_then_one_turn() {
    let provider: Arc<dyn Provider> = ScriptedProvider::new(vec![ScriptStep::text("reply-42")]);
    let harness = Harness::builder().try_build().expect("harness build");

    let agent = Agent::new(provider, Arc::new(Interactive));

    // Requirement 1: spawns without a first prompt.
    let handle = harness
        .spawn(agent)
        .history(Vec::new())
        .execute()
        .await
        .expect("Interactive agent must spawn with empty history");
    let root_id = handle.id;

    // After spawn, the Interactive policy is parked on
    // `next_signal().await`. Push a Deliver to unblock it.
    let user_message: Content =
        vec![Box::new(Text { text: "hello".into() }) as Box<dyn Block>];
    handle
        .address()
        .send(Signal::Deliver(Delivery {
            from: root_id,
            content: user_message,
            correlation: None,
            reply_to: None,
        }))
        .await
        .expect("send Deliver signal to root mailbox");

    // Drain until both the user echo and the assistant reply have
    // been observed, then send Interrupt to terminate the policy.
    let mut rx = harness.subscribe();
    let outcome = tokio::time::timeout(Duration::from_secs(2), async {
        let mut user_seen = false;
        let mut assistant_seen = false;
        loop {
            match rx.recv().await {
                Ok(envelope) => {
                    let event = envelope.event.clone();
                    if let Some(m) =
                        event.as_any().downcast_ref::<MessageAppended>()
                    {
                        if m.agent != root_id {
                            continue;
                        }
                        let mut text = String::new();
                        for b in &m.message.content {
                            if let Some(t) = b.as_any().downcast_ref::<Text>() {
                                text.push_str(&t.text);
                            }
                        }
                        if text == "hello" {
                            user_seen = true;
                        } else if text.contains("reply-42") {
                            assistant_seen = true;
                        }
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(_) => break,
            }
            if user_seen && assistant_seen {
                break;
            }
        }
        (user_seen, assistant_seen)
    })
    .await
    .expect("agent should produce one turn within 2s of Deliver signal");

    handle
        .address()
        .send(Signal::Interrupt)
        .await
        .expect("send Interrupt to terminate the policy");

    // Wait briefly for AgentFinished so the harness can drain
    // cleanly. The test doesn't assert on this, but waiting
    // guards against leaks across tests.
    let _ = tokio::time::timeout(Duration::from_millis(500), async {
        while let Ok(envelope) = rx.recv().await {
            if envelope
                .event
                .as_any()
                .downcast_ref::<AgentFinished>()
                .is_some()
            {
                break;
            }
        }
    })
    .await;

    assert!(outcome.0, "MessageAppended for the user 'hello' must be observed");
    assert!(
        outcome.1,
        "MessageAppended with the scripted provider reply 'reply-42' must be observed"
    );
}

/// Sanity: spawn succeeds and the agent ID is usable. Cheap
/// pre-assertion for the larger story above.
#[tokio::test(flavor = "multi_thread")]
async fn agent_cli_spawn_with_empty_history_returns_usable_handle() {
    let provider: Arc<dyn Provider> = ScriptedProvider::new(vec![ScriptStep::text("ok")]);
    let harness = Harness::builder().try_build().expect("harness build");
    let agent = Agent::new(provider, Arc::new(Interactive));

    let handle = harness
        .spawn(agent)
        .history(Vec::new())
        .execute()
        .await
        .expect("spawn must succeed with empty history");

    assert!(handle.id.as_u64() != 0, "AgentId must be non-zero");
    assert!(
        handle.address().send(Signal::Interrupt).await.is_ok(),
        "Address::send must accept Interrupt on a freshly-spawned agent"
    );
}
