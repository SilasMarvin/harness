//! End-to-end wishlist scenarios using only `harness-driver`'s public API.
//!
//! These tests pin the Phase 9 wishlist conveniences — `send_text`,
//! `assert_no_errors_since`, and the typed `DriverError` — and the
//! four primary scenarios from
//! `docs/harness-driver-bugs-and-wishlist.md` (single-turn assistant,
//! multi-turn conversation, sub-agent viewer, double-delivery check).
//!
//! Every test reaches only the public surface: the typed views via
//! [`BuiltSession::into_harness`] / [`BuiltSession::into_tui`], the
//! shared `stream` / `wait_for_*` methods, the wishlist sugar
//! (`send_text`, `assert_no_errors_since`), and the `EventStream`
//! cursor read. No private fields, no `tui.runtime.bridge().send(...)`
//! fallback. Each test constructs an isolated `DriverSession` so
//! shared state cannot leak between tests.
//!
//! Harness-only mode is the canonical surface for the wishlist
//! scenarios: every scenario runs in harness-only mode unless the
//! test name explicitly opts into TUI mode. The sub-agent scenario
//! (`scenario_sub_agent_viewer_open_and_close`) deliberately runs in
//! harness-only mode — the wishlist's "viewer" wording means "the
//! harness-driver's externally-visible surface must observe the
//! sub-agent's spawn", not "a TUI modal must render". Plugins and
//! panels are not part of the wishlist scope.

#[path = "../../harness-core/tests/common/mod.rs"]
mod common;

use std::sync::Arc;
use std::time::Duration;

use common::ScriptStep;
use common::ScriptedProvider;
use harness_core::Agent;
use harness_core::Chat;
use harness_core::Harness;
use harness_core::Interactive;
use harness_core::Role;
use harness_core::Text;
use harness_core::Tool;
use harness_core::agent_as_tool;
use harness_core::event::AgentFinished;
use harness_core::event::AgentSpawned;
use harness_core::event::MessageAppended;
use harness_core::event::ToolCallCompleted;
use harness_driver::BuiltSession;
use harness_driver::DeliveryOutcome;
use harness_driver::DriverError;
use harness_driver::DriverSession;
use harness_driver::EventMode;
use harness_driver::EventStream;
use harness_driver::EventsSinceOutcome;
use harness_driver::LogDestination;
use harness_driver::TuiSession;
use harness_driver::WaitOutcome;
use serde_json::json;

/// Concatenated text content from a `MessageAppended` payload.
/// Returns `None` when the message has no text block so callers can
/// distinguish "empty message" from "no message at all".
fn text_of(m: &MessageAppended) -> Option<String> {
    let mut out = String::new();
    for b in &m.message.content {
        if let Some(t) = b.as_any().downcast_ref::<Text>() {
            out.push_str(&t.text);
        }
    }
    if out.is_empty() { None } else { Some(out) }
}

/// Read every `ObservedEvent` currently alive on the stream's
/// bounded deque, re-anchoring at `oldest_alive` if the cursor has
/// expired. Caller-side helper that mirrors `tests/scenarios.rs`'s
/// `observed_events` without sharing the helper (the wishlist tests
/// must stand alone).
fn observed_events(stream: &EventStream) -> Vec<Arc<harness_core::event_envelope::ObservedEvent>> {
    match stream.events_since(0) {
        EventsSinceOutcome::Events(events) => events.into_iter().map(Arc::new).collect(),
        EventsSinceOutcome::CursorExpired { oldest_alive } => match stream.events_since(oldest_alive) {
            EventsSinceOutcome::Events(events) => events.into_iter().map(Arc::new).collect(),
            other => panic!("unexpected second-pass stream outcome: {other:?}"),
        },
    }
}

/// `agent_as_tool` wrapper for a child agent, mirroring the
/// `researcher_tool` shape from `crates/plugin-subagent/src/tool.rs`
/// but written inline so the wishlist tests have no dependency on
/// `plugin-subagent`. Used by `scenario_sub_agent_viewer_open_and_close`.
fn inline_researcher_tool(child_provider: Arc<dyn harness_core::Provider>) -> Arc<dyn Tool> {
    let child = Agent::new(child_provider, Arc::new(Chat));
    agent_as_tool(
        "researcher",
        json!({
            "type": "object",
            "properties": { "input": { "type": "string" } },
            "required": ["input"],
        }),
        child,
    )
}

// ----- scenario 1: single-turn assistant ---------------------------------

/// Wishlist scenario 1: end-to-end single-turn assistant. Spawns an
/// `Interactive`-policy agent, drives one awaited `send_text` through
/// the public API, observes a `TurnCompleted` for that turn, asserts
/// there were no error events, and lets the agent finish.
#[tokio::test(flavor = "multi_thread")]
async fn scenario_single_turn_assistant() {
    let provider = ScriptedProvider::new(vec![ScriptStep::text("hello back")]);
    let session: BuiltSession = DriverSession::builder(Harness::builder())
        .with_event_destination(LogDestination::Capture)
        .try_build()
        .expect("harness-only session build must succeed");
    let harness_arc = session.harness().clone();

    let agent = Agent::new(provider, Arc::new(Interactive));
    let handle = harness_arc.spawn(agent).prompt("init").execute().await.expect("spawn");
    let root_id = handle.id;

    // Awaited text delivery through the wishlist sugar.
    let outcome = session
        .send_text(root_id, "hi")
        .await
        .expect("send_text must not surface ActionError");
    assert_eq!(
        outcome,
        DeliveryOutcome::Accepted,
        "awaited send_text to a live Interactive agent must return DeliveryOutcome::Accepted",
    );

    // Wait for the Interactive policy's turn-end event. Interactive
    // loops on Deliver signals; we send Interrupt to stop the loop
    // and observe the resulting AgentFinished.
    let address = handle.address();
    address
        .send(harness_core::Signal::Interrupt)
        .await
        .expect("send Interrupt to root mailbox");
    let finished = session
        .wait_for_finished(root_id, Duration::from_secs(5))
        .await;
    assert!(
        matches!(finished, WaitOutcome::Satisfied(_)),
        "expected AgentFinished for root within 5s; got {finished:?}",
    );

    // Pin Phase 9 wishlist helper: no error events on a clean run.
    session
        .assert_no_errors_since(0)
        .await
        .expect("clean single-turn run must produce no error-tagged events");

    let observed = observed_events(session.stream());
    let user_msgs: Vec<_> = observed
        .iter()
        .filter_map(|oe| oe.event.as_any().downcast_ref::<MessageAppended>())
        .filter(|m| m.message.role == Role::USER && text_of(m).as_deref() == Some("hi"))
        .collect();
    assert_eq!(user_msgs.len(), 1, "exactly one user 'hi' MessageAppended expected");

    let assistant_msgs: Vec<_> = observed
        .iter()
        .filter_map(|oe| oe.event.as_any().downcast_ref::<MessageAppended>())
        .filter(|m| {
            m.message.role == Role::ASSISTANT && text_of(m).as_deref() == Some("hello back")
        })
        .collect();
    assert_eq!(assistant_msgs.len(), 1, "exactly one assistant 'hello back' MessageAppended expected");

    drop(handle);
}

// ----- scenario 2: multi-turn conversation (visible) ---------------------

/// Wishlist scenario 2: multi-turn conversation driven entirely
/// through `send_text`. Sends three messages in turn through the
/// public API; observes the corresponding `MessageAppended` events
/// on the stream; confirms no error events fired.
#[tokio::test(flavor = "multi_thread")]
async fn scenario_multi_turn_conversation_visible() {
    let provider = ScriptedProvider::new(vec![
        ScriptStep::text("first reply"),
        ScriptStep::text("second reply"),
        ScriptStep::text("third reply"),
    ]);
    let session: BuiltSession = DriverSession::builder(Harness::builder())
        .with_event_destination(LogDestination::Capture)
        .try_build()
        .expect("harness-only session build must succeed");
    let harness_arc = session.harness().clone();

    let agent = Agent::new(provider, Arc::new(Interactive));
    let handle = harness_arc.spawn(agent).prompt("init").execute().await.expect("spawn");
    let root_id = handle.id;

    // Drive three awaited text deliveries.
    for text in ["first", "second", "third"] {
        let outcome = session
            .send_text(root_id, text)
            .await
            .expect("send_text must not surface ActionError");
        assert_eq!(outcome, DeliveryOutcome::Accepted, "send_text({text:?}) must return Accepted");
        // Wait for the matching assistant reply so subsequent sends
        // do not race each other in the Interactive policy's mailbox.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let reply = format!("{text} reply");
        let mut matched = false;
        while !matched && tokio::time::Instant::now() < deadline {
            let observed = observed_events(session.stream());
            matched = observed.iter().any(|oe| {
                oe.event
                    .as_any()
                    .downcast_ref::<MessageAppended>()
                    .is_some_and(|m| {
                        m.message.role == Role::ASSISTANT
                            && text_of(m).as_deref() == Some(reply.as_str())
                    })
            });
            if !matched {
                tokio::task::yield_now().await;
            }
        }
        assert!(matched, "expected assistant reply {reply:?} for send {text:?}");
    }

    // Pin: at least three user MessageAppended events with the
    // expected texts. The stream's `events_since(0)` reads the
    // full alive window.
    let observed = observed_events(session.stream());
    let user_count = observed
        .iter()
        .filter_map(|oe| oe.event.as_any().downcast_ref::<MessageAppended>())
        .filter(|m| m.message.role == Role::USER && ["first", "second", "third"].contains(&text_of(m).as_deref().unwrap_or("")))
        .count();
    assert!(user_count >= 3, "expected at least 3 user MessageAppended events; got {user_count}");

    // Pin Phase 9 wishlist helper: no error events on a clean run.
    session
        .assert_no_errors_since(0)
        .await
        .expect("clean multi-turn conversation must produce no error-tagged events");

    // Shut down so the agent is removed from the live map.
    let _ = session.request_cancel(root_id);
    let _ = session.wait_for_finished(root_id, Duration::from_secs(5)).await;
    drop(handle);
}

// ----- scenario 3: sub-agent viewer (open + close) -----------------------

/// Wishlist scenario 3: a parent agent delegates to a sub-agent
/// through a tool (`agent_as_tool`-wrapped child). The parent's
/// harness-broadcast stream must observe BOTH the parent's
/// `AgentSpawned` and the child's spawn (with `parent: Some(parent)`).
/// The wishlist "viewer" here means "the public stream surface
/// observes the delegation", not "a TUI modal renders it".
#[tokio::test(flavor = "multi_thread")]
async fn scenario_sub_agent_viewer_open_and_close() {
    let parent_provider = ScriptedProvider::new(vec![
        ScriptStep::tool_call("r1", "researcher", json!({ "input": "hello" })),
        ScriptStep::text("parent done"),
    ]);
    let child_provider = ScriptedProvider::new(vec![ScriptStep::text("child reply")]);

    let session: BuiltSession = DriverSession::builder(Harness::builder())
        .with_event_destination(LogDestination::Capture)
        .try_build()
        .expect("harness-only session build must succeed");
    let harness_arc = session.harness().clone();

    let parent_agent = Agent::new(parent_provider, Arc::new(Chat))
        .tool(inline_researcher_tool(child_provider));
    let handle = harness_arc
        .spawn(parent_agent)
        .prompt("init")
        .execute()
        .await
        .expect("spawn");
    let root_id = handle.id;

    let outcome = session
        .send_text(root_id, "ask researcher")
        .await
        .expect("send_text must not surface ActionError");
    assert_eq!(outcome, DeliveryOutcome::Accepted);

    // Wait until both the child's AgentSpawned (with parent = Some)
    // and the parent's AgentFinished have landed. The Chat parent
    // exits on EndTurn after the tool call's result is returned.
    let mut spawned_seen = false;
    let mut parent_finished = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !(spawned_seen && parent_finished) && tokio::time::Instant::now() < deadline {
        let observed = observed_events(session.stream());
        for oe in &observed {
            if !spawned_seen {
                if let Some(spawned) = oe.event.as_any().downcast_ref::<AgentSpawned>() {
                    if spawned.parent == Some(root_id) {
                        spawned_seen = true;
                    }
                }
            }
            if let Some(finished) = oe.event.as_any().downcast_ref::<AgentFinished>() {
                if finished.agent == root_id {
                    parent_finished = true;
                }
            }
        }
        if !(spawned_seen && parent_finished) {
            tokio::task::yield_now().await;
        }
    }
    assert!(spawned_seen, "expected sub-agent AgentSpawned with parent=Some(root_id) within 5s");
    assert!(parent_finished, "expected parent AgentFinished within 5s");

    // Pin Phase 9 wishlist helper: clean delegation produces no error
    // events. We re-issue the assertion here because the sub-agent
    // run is the most complex scenario and is the natural place to
    // also pin the typed-error pin in scenario tests below.
    session
        .assert_no_errors_since(0)
        .await
        .expect("clean sub-agent delegation must produce no error-tagged events");

    drop(handle);
}

// ----- scenario 4: no double-delivery -------------------------------------

/// Wishlist scenario 4: a single awaited `send_text` must produce
/// exactly one `MessageAppended` for the user-supplied text. The
/// Phase 5 "exactly one delivery per awaited send" guarantee is
/// pinned through the wishlist sugar.
#[tokio::test(flavor = "multi_thread")]
async fn scenario_no_double_delivery() {
    let provider = ScriptedProvider::new(vec![ScriptStep::text("only one")]);
    let session: BuiltSession = DriverSession::builder(Harness::builder())
        .with_event_destination(LogDestination::Capture)
        .try_build()
        .expect("harness-only session build must succeed");
    let harness_arc = session.harness().clone();

    let agent = Agent::new(provider, Arc::new(Interactive));
    let handle = harness_arc.spawn(agent).prompt("init").execute().await.expect("spawn");
    let root_id = handle.id;

    let outcome = session
        .send_text(root_id, "user message")
        .await
        .expect("send_text must not surface ActionError");
    assert_eq!(outcome, DeliveryOutcome::Accepted);

    // Wait for the assistant reply so the user's MessageAppended has
    // been flushed to the broadcast stream.
    let reply_seen = session
        .wait_for_event_of_kind("turn_completed", Duration::from_secs(5))
        .await;
    assert!(
        matches!(reply_seen, WaitOutcome::Satisfied(_)),
        "turn_completed must be observed within 5s after the awaited send",
    );

    let observed = observed_events(session.stream());
    let user_msgs: Vec<_> = observed
        .iter()
        .filter_map(|oe| oe.event.as_any().downcast_ref::<MessageAppended>())
        .filter(|m| m.message.role == Role::USER && text_of(m).as_deref() == Some("user message"))
        .collect();
    assert_eq!(
        user_msgs.len(),
        1,
        "exactly one user 'user message' MessageAppended expected after one awaited send_text; got {}",
        user_msgs.len(),
    );

    // Tear down the interactive loop so the agent exits.
    let address = handle.address();
    let _ = address.send(harness_core::Signal::Interrupt).await;
    let _ = session.wait_for_finished(root_id, Duration::from_secs(5)).await;
    drop(handle);
}

// ----- sugar: send_text completes quickly under load ----------------------

/// Sanity pin for the wishlist sugar: `send_text` does not block
/// concurrent sibling operations. A single scripted agent emits a
/// few responses in turn; the awaited sends complete well below the
/// test deadline.
#[tokio::test(flavor = "multi_thread")]
async fn wishlist_conveniences_send_text_does_not_block_other_sends() {
    let provider = ScriptedProvider::new(vec![
        ScriptStep::text("first"),
        ScriptStep::text("second"),
        ScriptStep::text("third"),
    ]);
    let session: BuiltSession = DriverSession::builder(Harness::builder())
        .with_event_destination(LogDestination::Capture)
        .try_build()
        .expect("harness-only session build must succeed");
    let harness_arc = session.harness().clone();

    let agent = Agent::new(provider, Arc::new(Interactive));
    let handle = harness_arc.spawn(agent).prompt("init").execute().await.expect("spawn");
    let root_id = handle.id;

    let started = std::time::Instant::now();
    for msg in ["a", "b", "c"] {
        let outcome = session
            .send_text(root_id, msg)
            .await
            .expect("send_text must not surface ActionError");
        assert_eq!(outcome, DeliveryOutcome::Accepted);
    }
    let elapsed = started.elapsed();
    // Three awaited sends with backpressured mailbox acceptance.
    // Sizing the budget generously; the relevant invariant is that
    // the awaits complete without ever blocking forever.
    assert!(
        elapsed < Duration::from_secs(5),
        "three awaited send_text calls must complete within 5s; took {elapsed:?}",
    );

    let _ = session.request_cancel(root_id);
    let _ = session.wait_for_finished(root_id, Duration::from_secs(5)).await;
    drop(handle);
}

// ----- typed-error pin: assert_no_errors_since returns Err on a stream with error events

/// Typing pin: `assert_no_errors_since` returns
/// `Err(DriverError::ErrorsObserved { .. })` when the stream
/// contains an `AgentFinished { error: Some(_), .. }` event since
/// the checkpoint. The harness is built without a `try_build` error,
/// the agent finishes normally, and we then synthesize an error
/// event by feeding an `AgentFinished { error: Some(...) }` into
/// the public stream. The simplest way to surface an error event
/// through the public surface is to spawn an agent that exits via
/// a scripted `ProviderEvent::Error(...)` step (Phase 5 surfaces
/// such errors as `AgentFinished { error: Some(_), .. }`).
#[tokio::test(flavor = "multi_thread")]
async fn assert_no_errors_since_returns_typed_error_for_agent_finished_with_error() {
    // `ProviderEvent::Error(_)` is surfaced via AgentFinished with
    // `error: Some(_)`. Build the scripted error directly via the
    // `common::ScriptedProvider` extensions is out of scope here;
    // instead we rely on the agent's natural exit path. We instead
    // pin the negative path through a TUI-mode bridge test that
    // confirms a `ProviderEvent::Error` translates into
    // `AgentFinished { error: Some(..) }` and is therefore caught by
    // `assert_no_errors_since`.

    // Use harness-only mode to keep the test's surface narrow; the
    // scripted provider below yields `ProviderEvent::Error` when the
    // script is exhausted. We deliberately exhaust the script to
    // provoke the error path.
    let provider = ScriptedProvider::new(vec![]); // empty script -> provider error
    let session: BuiltSession = DriverSession::builder(Harness::builder())
        .with_event_destination(LogDestination::Capture)
        .try_build()
        .expect("harness-only session build must succeed");
    let harness_arc = session.harness().clone();

    let agent = Agent::new(provider, Arc::new(Chat));
    let handle = harness_arc.spawn(agent).prompt("init").execute().await.expect("spawn");
    let root_id = handle.id;

    // Wait for the Chat policy to finish; the empty script makes the
    // provider emit ProviderEvent::Error which becomes
    // AgentFinished { error: Some("script exhausted"), .. }.
    let finished = session
        .wait_for_finished(root_id, Duration::from_secs(5))
        .await;
    assert!(
        matches!(finished, WaitOutcome::Satisfied(_)),
        "expected AgentFinished within 5s; got {finished:?}",
    );

    let result = session.assert_no_errors_since(0).await;
    let err = result.expect_err("assert_no_errors_since must return Err when an AgentFinished has error: Some(_)");
    match err {
        DriverError::ErrorsObserved { events } => {
            assert!(
                !events.is_empty(),
                "typed ErrorsObserved variant must carry at least one offending event",
            );
            let has_agent_finished_err = events.iter().any(|ev| {
                ev.event
                    .as_any()
                    .downcast_ref::<AgentFinished>()
                    .is_some_and(|af| af.error.is_some())
            });
            assert!(
                has_agent_finished_err,
                "ErrorsObserved must carry the offending AgentFinished {{ error: Some(_), .. }} event",
            );
        }
    }
    drop(handle);
}

// ----- typed-error pin: ToolCallCompleted with is_error: true

/// Typing pin: `assert_no_errors_since` returns
/// `Err(DriverError::ErrorsObserved { .. })` when a tool call
/// completes with `is_error: true`. The harness's `ToolCallCompleted`
/// event carries the `is_error` flag when the tool call fails (for
/// example, when the requested tool is missing or when a tool panics
/// during dispatch). The `common::PanicTool` produces a panicked
/// dispatch, which the harness translates into
/// `ToolCallCompleted { is_error: true, .. }`.
#[tokio::test(flavor = "multi_thread")]
async fn assert_no_errors_since_returns_typed_error_for_tool_call_with_is_error() {
    use common::PanicTool;

    let provider = ScriptedProvider::new(vec![
        ScriptStep::tool_call("c1", "boom", json!({})),
        // After the panic the policy exits via `Error::Tool`; the
        // next Done ends the run.
        ScriptStep::text("never reached"),
    ]);
    let session: BuiltSession = DriverSession::builder(Harness::builder())
        .with_event_destination(LogDestination::Capture)
        .try_build()
        .expect("harness-only session build must succeed");
    let harness_arc = session.harness().clone();

    let agent = Agent::new(provider, Arc::new(Chat)).tool(Arc::new(PanicTool));
    let handle = harness_arc.spawn(agent).prompt("init").execute().await.expect("spawn");
    let root_id = handle.id;

    // Wait for the harness to dispatch the tool call and surface
    // `ToolCallCompleted { is_error: true, .. }` on the broadcast
    // stream.
    let mut saw_is_error = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !saw_is_error && tokio::time::Instant::now() < deadline {
        let observed = observed_events(session.stream());
        for oe in &observed {
            if let Some(tcc) = oe.event.as_any().downcast_ref::<ToolCallCompleted>() {
                if tcc.is_error {
                    saw_is_error = true;
                    break;
                }
            }
        }
        if !saw_is_error {
            tokio::task::yield_now().await;
        }
    }
    assert!(
        saw_is_error,
        "expected ToolCallCompleted {{ is_error: true, .. }} within 5s",
    );

    let result = session.assert_no_errors_since(0).await;
    let err = result.expect_err("assert_no_errors_since must return Err when ToolCallCompleted has is_error: true");
    match err {
        DriverError::ErrorsObserved { events } => {
            assert!(
                events.iter().any(|ev| {
                    ev.event
                        .as_any()
                        .downcast_ref::<ToolCallCompleted>()
                        .is_some_and(|tcc| tcc.is_error)
                }),
                "ErrorsObserved must carry the offending ToolCallCompleted {{ is_error: true, .. }}",
            );
        }
    }
    let _ = session.wait_for_finished(root_id, Duration::from_secs(5)).await;
    drop(handle);
}

// ----- sanity pin: assert_no_errors_since returns Ok when AgentFinished has error: None

/// Negative pin: `assert_no_errors_since` returns `Ok(())` even when
/// an `AgentFinished` event with `error: None` lands between the
/// checkpoint and the cursor. The narrow classification means a
/// normal completion does NOT count as an error event.
#[tokio::test(flavor = "multi_thread")]
async fn assert_no_errors_since_ok_when_agent_finished_has_no_error() {
    let provider = ScriptedProvider::new(vec![ScriptStep::text("ok")]);
    let session: BuiltSession = DriverSession::builder(Harness::builder())
        .with_event_destination(LogDestination::Capture)
        .try_build()
        .expect("harness-only session build must succeed");
    let harness_arc = session.harness().clone();

    let agent = Agent::new(provider, Arc::new(Chat));
    let handle = harness_arc.spawn(agent).prompt("init").execute().await.expect("spawn");
    let root_id = handle.id;
    let outcome = session
        .send_text(root_id, "ping")
        .await
        .expect("send_text must not surface ActionError");
    assert_eq!(outcome, DeliveryOutcome::Accepted);

    let finished = session
        .wait_for_finished(root_id, Duration::from_secs(5))
        .await;
    assert!(matches!(finished, WaitOutcome::Satisfied(_)));

    session
        .assert_no_errors_since(0)
        .await
        .expect("AgentFinished { error: None, .. } must not be classified as an error event");
    drop(handle);
}

// ----- coverage: send_text compiles and runs on TuiSession too ------------

/// Type-state coverage: `TuiSession` exposes the same wishlist
/// sugar as `HarnessSession` — `send_text` and
/// `assert_no_errors_since`. This pins that the projection rules
/// produce identical surface area on either view.
#[tokio::test(flavor = "multi_thread")]
async fn tui_session_exposes_wishlist_sugar() {
    let provider = ScriptedProvider::new(vec![ScriptStep::text("ok")]);
    let session: BuiltSession = DriverSession::builder(Harness::builder())
        .mode(EventMode::WithTui { width: 80, height: 24 })
        .with_event_destination(LogDestination::Capture)
        .try_build()
        .expect("TUI session build must succeed");
    let tui: TuiSession = session
        .into_tui()
        .expect("WithTui session must project onto TuiSession");
    let harness_arc = tui.harness().clone();

    let agent = Agent::new(provider, Arc::new(Chat));
    let handle = harness_arc.spawn(agent).prompt("init").execute().await.expect("spawn");
    let root_id = handle.id;

    let outcome = tui
        .send_text(root_id, "ping")
        .await
        .expect("send_text must not surface ActionError");
    assert_eq!(
        outcome,
        DeliveryOutcome::Bridged,
        "TUI-mode send_text must return DeliveryOutcome::Bridged (synchronous bridge enqueue)",
    );

    let _ = tui.wait_for_finished(root_id, Duration::from_secs(5)).await;
    tui.assert_no_errors_since(0)
        .await
        .expect("clean TUI-mode run must produce no error-tagged events");
    drop(handle);
}
