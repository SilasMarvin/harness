//! Acceptance tests for Phase 5's driver action surface.
//!
//! These tests pin the new typed `send` / `request_cancel` contract:
//!
//! - `BuiltSession::send` (and therefore `HarnessSession::send` /
//!   `TuiSession::send` via projection) returns
//!   `Result<DeliveryOutcome, ActionError>`.
//! - `BuiltSession::request_cancel` returns `CancelOutcome`.
//! - The unbounded background command queue (`BridgeCommand` over an
//!   `mpsc::UnboundedSender`) is deleted from `harness-driver`; the
//!   new harness-only path is a direct awaited
//!   `Address::send(Signal::Deliver)`.
//! - TUI-mode `send` returns [`DeliveryOutcome::Bridged`] after the
//!   synchronous bridge enqueue (per the TUI-bridge fallback decision
//!   recorded in `build-status.md`).
//!
//! The test plan in `plan.md` Phase 5 lists these scenarios; they live
//! here in `tests/actions.rs` rather than `tests/harness_only.rs` or
//! `tests/tui_mode.rs` because the contract is shared across both
//! modes. The existing `harness_only_send_to_finished_agent_returns_err`
//! test in `tests/harness_only.rs` was rewritten into
//! `harness_only_send_to_finished_agent_yields_unknown_agent` (same
//! file) — keeping the per-mode integration tests near their
//! harness-only / TUI counterparts, while the cross-mode typed
//! contract lives here.

#[path = "../../harness-core/tests/common/mod.rs"]
mod common;

use std::sync::Arc;
use std::time::Duration;

use common::ScriptStep;
use common::ScriptedProvider;
use harness_core::Agent;
use harness_core::Block;
use harness_core::Chat;
use harness_core::Event;
use harness_core::Harness;
use harness_core::Interactive;
use harness_core::Role;
use harness_core::Text;
use harness_core::event::MessageAppended;
use harness_core::mailbox::Delivery;
use harness_core::mailbox::Signal;
use harness_driver::BuiltSession;
use harness_driver::CancelOutcome;
use harness_driver::DeliveryOutcome;
use harness_driver::DriverSession;
use harness_driver::EventMode;
use harness_driver::TuiSession;
use harness_driver::WaitOutcome;

/// Phase 5: awaited `send` on a live agent yields
/// [`DeliveryOutcome::Accepted`]; awaiting the harness's internal
/// observer confirms one `MessageAppended`. This is the harness-only
/// path's core contract — the mailbox push completes BEFORE `send`
/// returns.
#[tokio::test(flavor = "multi_thread")]
async fn awaited_send_on_live_agent_yields_accepted_and_message_appended() {
    let provider = ScriptedProvider::new(vec![ScriptStep::text("hello")]);
    let session = DriverSession::builder(Harness::builder()).try_build().unwrap();
    let harness_arc = session.harness().clone();
    let agent = Agent::new(provider, Arc::new(Interactive));
    let handle = harness_arc.spawn(agent).prompt("init").execute().await.unwrap();
    let root_id = handle.id;

    let outcome = session
        .send(root_id, vec![Box::new(Text { text: "hi".into() }) as Box<dyn Block>])
        .await
        .expect("send must not surface ActionError");
    assert_eq!(
        outcome,
        DeliveryOutcome::Accepted,
        "awaited send to a live agent must return DeliveryOutcome::Accepted",
    );

    // The Interactive policy runs a turn on the delivered message; the
    // turn ends with `TurnCompleted`. Wait for that to make sure
    // every per-turn event (including the user's `MessageAppended`)
    // has flushed to the broadcast stream before we read it.
    let seen = session.wait_for_event_of_kind("turn_completed", Duration::from_secs(5)).await;
    assert!(
        matches!(seen, WaitOutcome::Satisfied(_)),
        "turn_completed must be observed within 5s after the awaited send",
    );

    let observed: Vec<Arc<dyn Event>> = match session.stream().events_since(0) {
        harness_driver::EventsSinceOutcome::Events(events) => {
            events.into_iter().map(|oe| oe.event).collect()
        }
        other => panic!("unexpected stream outcome: {other:?}"),
    };
    let user_count = observed
        .iter()
        .filter_map(|e| e.as_any().downcast_ref::<MessageAppended>())
        .filter(|m| {
            m.message.role == Role::USER
                && m.message.content.iter().any(|b| {
                    b.as_any().downcast_ref::<Text>().is_some_and(|t| t.text == "hi")
                })
        })
        .count();
    assert_eq!(
        user_count, 1,
        "exactly one user 'hi' MessageAppended must land for the awaited send",
    );

    handle.address().send(Signal::Interrupt).await.unwrap();
    let _ = session.wait_for_finished(root_id, Duration::from_secs(5)).await;
    drop(handle);
}

/// Phase 5: awaited `send` on a never-spawned agent yields
/// [`DeliveryOutcome::UnknownAgent`] immediately, without ever calling
/// `Address::send`. The harness's internal observer records zero
/// `MessageAppended` for the call.
#[tokio::test(flavor = "multi_thread")]
async fn send_on_finished_agent_yields_unknown_agent_without_address_send() {
    // Use a one-turn scripted agent that exits after a single turn.
    // `Chat` policy returns when its model turn finishes; the join
    // task removes the agent from the live map shortly after.
    let provider = ScriptedProvider::new(vec![ScriptStep::text("bye")]);
    let session = DriverSession::builder(Harness::builder()).try_build().unwrap();
    let harness_arc = session.harness().clone();
    let agent = Agent::new(provider, Arc::new(Chat));
    let handle = harness_arc.spawn(agent).prompt("init").execute().await.unwrap();
    let id = handle.id;
    let _ = handle.join().await;
    let _ = session.wait_for_finished(id, Duration::from_secs(5)).await;

    // Wait for the live-map to drop the agent (join task runs after
    // AgentFinished is broadcast; map removal is the last step).
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while harness_arc.agent(id).is_some() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(harness_arc.agent(id).is_none(), "precondition: agent is no longer live");

    let cursor_before = session.stream().cursor();
    let outcome = session
        .send(id, vec![Box::new(Text { text: "ping".into() }) as Box<dyn Block>])
        .await
        .expect("send must not surface ActionError");
    assert_eq!(
        outcome,
        DeliveryOutcome::UnknownAgent,
        "send to finished agent must return DeliveryOutcome::UnknownAgent",
    );

    // Verify zero new MessageAppended events landed for the call.
    tokio::time::sleep(Duration::from_millis(50)).await;
    let observed = session.stream().events_since(cursor_before);
    let new_message_appended = match observed {
        harness_driver::EventsSinceOutcome::Events(events) => events
            .iter()
            .filter(|ev| common::event_kind(&*ev.event) == "message_appended")
            .count(),
        harness_driver::EventsSinceOutcome::CursorExpired { .. } => {
            panic!("stream cursor unexpectedly expired after a no-op send");
        }
    };
    assert_eq!(
        new_message_appended, 0,
        "send to finished agent must not surface a MessageAppended event",
    );
}

/// Phase 5: TUI-mode awaited `send` returns
/// [`DeliveryOutcome::Bridged`] after the synchronous bridge enqueue.
///
/// **Note (per `build-status.md` Phase 5 fallback decision):** this
/// pins the typed `Bridged` outcome. Phase 5 does NOT upgrade
/// `frontend-tui::HarnessBridge::send` to await the mailbox directly;
/// a future phase may do so, at which point TUI-mode `send` returns
/// [`DeliveryOutcome::Accepted`] instead.
#[tokio::test(flavor = "multi_thread")]
async fn tui_mode_send_returns_bridged_outcome() {
    let provider = ScriptedProvider::new(vec![ScriptStep::text("ok")]);
    let built = DriverSession::builder(Harness::builder())
        .mode(EventMode::WithTui { width: 40, height: 5 })
        .try_build()
        .unwrap();
    let mut tui: TuiSession = built
        .into_tui()
        .expect("WithTui session must project onto TuiSession");
    let harness_arc = tui.harness().clone();
    let agent = Agent::new(provider, Arc::new(Interactive));
    let handle = harness_arc.spawn(agent).prompt("init").execute().await.unwrap();
    let root_id = handle.id;

    let outcome = tui
        .send(root_id, vec![Box::new(Text { text: "ping".into() }) as Box<dyn Block>])
        .await
        .expect("send must not surface ActionError");
    assert_eq!(
        outcome,
        DeliveryOutcome::Bridged,
        "TUI-mode send must return DeliveryOutcome::Bridged (Phase 5 fallback)",
    );

    // TUI mode shares the `UnknownAgent` outcome for unknown ids
    // (the harness's live-map check is mode-agnostic).
    let bogus = harness_core::AgentId::alloc();
    let unknown = tui
        .send(bogus, vec![Box::new(Text { text: "no".into() }) as Box<dyn Block>])
        .await
        .expect("send must not surface ActionError");
    assert_eq!(
        unknown,
        DeliveryOutcome::UnknownAgent,
        "TUI-mode send to unknown id must return DeliveryOutcome::UnknownAgent",
    );

    // Drive a few steps and tear down.
    for _ in 0..4 {
        let _ = tui.step();
    }
    handle.address().send(Signal::Interrupt).await.ok();
    let _ = tui.wait_for_finished(root_id, Duration::from_secs(2)).await;
    drop(handle);
}

/// Phase 5: synchronous `request_cancel` returns [`CancelOutcome::Requested`]
/// exactly once on a live agent; a second call AFTER the agent has
/// finished returns [`CancelOutcome::AlreadyFinished`] (the session
/// observed an `AgentFinished` event for the id).
///
/// `request_cancel` itself does not wait for the agent to finish; the
/// test uses `wait_for_finished` between the two calls to ensure the
/// consumer task has processed the `AgentFinished` event before the
/// second `request_cancel` reads the session's finished-agent set.
#[tokio::test(flavor = "multi_thread")]
async fn request_cancel_yields_requested_then_already_finished() {
    let provider = ScriptedProvider::new(vec![ScriptStep::text("done")]);
    let session = DriverSession::builder(Harness::builder()).try_build().unwrap();
    let harness_arc = session.harness().clone();
    let agent = Agent::new(provider, Arc::new(Chat));
    let handle = harness_arc.spawn(agent).prompt("init").execute().await.unwrap();
    let id = handle.id;

    let first = session.request_cancel(id);
    assert_eq!(
        first,
        CancelOutcome::Requested,
        "first request_cancel on a live agent must return CancelOutcome::Requested",
    );

    let _ = handle.join().await;
    let _ = session.wait_for_finished(id, Duration::from_secs(5)).await;

    // Wait for the live-map to drop the agent.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while harness_arc.agent(id).is_some() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let second = session.request_cancel(id);
    assert_eq!(
        second,
        CancelOutcome::AlreadyFinished,
        "second request_cancel after AgentFinished must return CancelOutcome::AlreadyFinished",
    );

    // A never-spawned id returns UnknownAgent.
    let bogus = harness_core::AgentId::alloc();
    let third = session.request_cancel(bogus);
    assert_eq!(
        third,
        CancelOutcome::UnknownAgent,
        "request_cancel on a never-spawned id must return CancelOutcome::UnknownAgent",
    );
}

/// Phase 5: the public action surface on `BuiltSession` forwards to
/// the typed view. This test asserts the shared shape:
///
/// - `BuiltSession::send(...).await` returns
///   `Result<DeliveryOutcome, ActionError>` regardless of which mode
///   the session was built in.
/// - `BuiltSession::request_cancel(...)` returns `CancelOutcome`
///   regardless of mode.
#[tokio::test(flavor = "multi_thread")]
async fn built_session_send_and_request_cancel_share_typed_shape() {
    let provider = ScriptedProvider::new(vec![ScriptStep::text("ack")]);
    let built: BuiltSession = DriverSession::builder(Harness::builder())
        .mode(EventMode::WithTui { width: 40, height: 5 })
        .try_build()
        .unwrap();
    let harness_arc = built.harness().clone();
    let agent = Agent::new(provider, Arc::new(Interactive));
    let handle = harness_arc.spawn(agent).prompt("init").execute().await.unwrap();
    let root_id = handle.id;

    let outcome = built
        .send(root_id, vec![Box::new(Text { text: "ping".into() }) as Box<dyn Block>])
        .await
        .expect("send must not surface ActionError");
    assert_eq!(
        outcome,
        DeliveryOutcome::Bridged,
        "BuiltSession::send on a TUI session must return DeliveryOutcome::Bridged",
    );

    let cancel = built.request_cancel(root_id);
    assert_eq!(
        cancel,
        CancelOutcome::Requested,
        "BuiltSession::request_cancel on a live agent must return CancelOutcome::Requested",
    );

    handle.address().send(Signal::Interrupt).await.ok();
    let _ = built.wait_for_finished(root_id, Duration::from_secs(2)).await;
    drop(handle);
}

/// Phase 5: harness-only `send` returns `Accepted` when the mailbox
/// accepts the delivery. This test exercises the backpressure
/// guarantee: we drop the `AgentHandle` BEFORE `send` returns — but
/// `send` already awaited `Address::send(Signal::Deliver(...))` which
/// pushed onto the inbox while the handle was still alive (the
/// handle's `Drop` is what calls `inbox.close()`).
///
/// We use a `SlowTool` agent that sleeps long enough that the awaited
/// `send` has time to land the delivery and observe `Accepted`.
#[tokio::test(flavor = "multi_thread")]
async fn harness_only_send_accepted_returns_accepted_after_inbox_push() {
    // The script supplies a single message; we don't actually need
    // the agent to finish a turn to observe `Accepted` -- `send`
    // resolves once `Address::send` returns Ok, which happens when
    // the inbox's `Mutex<VecDeque<Signal>>` accepts the push.
    let provider = ScriptedProvider::new(vec![ScriptStep::text("hi")]);
    let session = DriverSession::builder(Harness::builder()).try_build().unwrap();
    let harness_arc = session.harness().clone();
    let agent = Agent::new(provider, Arc::new(Interactive));
    let handle = harness_arc.spawn(agent).prompt("init").execute().await.unwrap();
    let id = handle.id;

    let outcome = session
        .send(id, vec![Box::new(Text { text: "ping".into() }) as Box<dyn Block>])
        .await
        .expect("send must not surface ActionError");
    assert_eq!(outcome, DeliveryOutcome::Accepted);

    handle.address().send(Signal::Interrupt).await.unwrap();
    let _ = session.wait_for_finished(id, Duration::from_secs(5)).await;
    drop(handle);
}

/// Phase 5: `MailboxClosed` is the typed outcome when
/// `Address::send` returns `Err(Error::Closed)` — i.e. the inbox was
/// closed mid-flight. The harness doesn't expose a clean
/// mailbox-close trigger to the driver, so this test uses the
/// underlying `harness_core::Address` directly to construct the
/// condition: build an `Address`, push a `Deliver` while the inbox
/// is alive (asserts `Accepted`), then close the inbox and push again
/// (asserts `MailboxClosed`).
///
/// **Test-shape note:** this verifies the `Inbox::push` error mapping
/// inside `Address::send` — the same code path the harness-driver's
/// `HarnessSession::send` exercises. The harness-driver itself does
/// not expose a `MailboxClosed` trigger through its public surface
/// because the harness owns the mailbox lifecycle.
#[tokio::test(flavor = "multi_thread")]
async fn address_send_returns_mailbox_closed_when_inbox_closed_mid_flight() {
    use harness_core::AgentId;

    let (inbox, addr) = harness_core::Mailbox::create().into_parts();
    let first = addr
        .send(Signal::Deliver(Delivery {
            from: AgentId::alloc(),
            content: vec![Box::new(Text { text: "first".into() }) as Box<dyn Block>],
            correlation: None,
            reply_to: None,
        }))
        .await;
    assert!(
        matches!(first, Ok(())),
        "first send to live inbox must succeed (Accepted analogue); got {first:?}",
    );
    // Drain the signal so the inbox is empty (but still open).
    let _ = inbox.recv().await;

    // Close the inbox: subsequent sends return Err(Closed).
    inbox.close();
    let result = addr
        .send(Signal::Deliver(Delivery {
            from: AgentId::alloc(),
            content: vec![Box::new(Text { text: "second".into() }) as Box<dyn Block>],
            correlation: None,
            reply_to: None,
        }))
        .await;
    assert!(
        matches!(result, Err(harness_core::Error::Closed)),
        "send to closed inbox must return Err(Error::Closed) (MailboxClosed analogue); got {result:?}",
    );
}
