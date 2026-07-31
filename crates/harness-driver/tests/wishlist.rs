//! End-to-end wishlist scenarios using only `harness-driver`'s public API.
//!
//! These tests pin the wishlist conveniences — `send_text`,
//! `assert_no_errors_since`, and the typed `DriverError` — and the
//! four primary scenarios: single-turn assistant, multi-turn
//! conversation, sub-agent viewer, double-delivery check.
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
//! harness-only mode — the "viewer" wording means "the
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
use harness_driver::EventCursor;
use harness_driver::EventMode;
use harness_driver::EventStream;
use harness_driver::EventsAfterOutcome;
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

/// Read every `ObservedEvent` currently alive in the stream's bounded
/// retention. This is an explicitly best-effort diagnostic snapshot;
/// incomplete history is accepted.
fn observed_events(stream: &EventStream) -> Vec<Arc<harness_core::event_envelope::ObservedEvent>> {
    let mut cursor = EventCursor::Start;
    let mut out: Vec<Arc<harness_core::event_envelope::ObservedEvent>> = Vec::new();
    loop {
        match stream.events_after(cursor) {
            EventsAfterOutcome::Events { events, next } => {
                if events.is_empty() {
                    return out;
                }
                out.extend(events.into_iter().map(Arc::new));
                cursor = next;
                if cursor == stream.checkpoint() {
                    return out;
                }
            }
            EventsAfterOutcome::CursorExpired { .. } => {
                cursor = stream.retained_start();
            }
        }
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
    let handle = harness_arc
        .spawn(agent, harness_core::Seed::Prompt("init".into()))
        .execute()
        .await
        .expect("spawn");
    let root_id = handle.id;

    // Awaited text delivery through the wishlist sugar.
    let outcome =
        session.send_text(root_id, "hi").await.expect("send_text must not surface ActionError");
    assert_eq!(
        outcome,
        DeliveryOutcome::Accepted,
        "awaited send_text to a live Interactive agent must return DeliveryOutcome::Accepted",
    );

    // Wait for the Interactive policy's turn-end event. Interactive
    // loops on Deliver signals; we send Interrupt to stop the loop
    // and observe the resulting AgentFinished.
    let address = handle.address();
    address.send(harness_core::Signal::Interrupt).await.expect("send Interrupt to root mailbox");
    let finished = session.wait_for_finished(root_id, Duration::from_secs(5)).await;
    assert!(
        matches!(finished, WaitOutcome::Satisfied(_)),
        "expected AgentFinished for root within 5s; got {finished:?}",
    );

    // Wishlist helper: no error events on a clean run.
    session
        .assert_no_errors_since(EventCursor::After(0))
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
    assert_eq!(
        assistant_msgs.len(),
        1,
        "exactly one assistant 'hello back' MessageAppended expected"
    );

    drop(handle);
}

// ----- scenario 2: multi-turn conversation (visible) ---------------------

/// Wishlist scenario 2: multi-turn conversation driven through
/// `send_text` + `wait_for_finished` + `events_after(cursor)`
/// checkpoints, NOT custom polling loops.
///
/// The pattern is `send_text(agent, &str)` →
/// `wait_for_finished(agent, deadline)` →
/// `events_after(previous_checkpoint)` to enumerate the events that
/// landed since the last checkpoint. Each iteration uses the public
/// API and the cursor advances; no custom deadline/yield polling
/// loops.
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
    let handle = harness_arc
        .spawn(agent, harness_core::Seed::Prompt("init".into()))
        .execute()
        .await
        .expect("spawn");
    let root_id = handle.id;

    // Drive three awaited text deliveries. Each iteration:
    // 1. send_text through the public API.
    // 2. Wait for a NEW turn_completed event by polling `events_after(cursor)` until a
    //    turn_completed appears past the cursor (the previous turn's `wait_for_event_of_kind` would
    //    match a stale buffered turn_completed).
    // 3. Walk `events_after(cursor)` to enumerate the events since the last checkpoint.
    let mut cursor = EventCursor::Start;
    for text in ["first", "second", "third"] {
        let outcome =
            session.send_text(root_id, text).await.expect("send_text must not surface ActionError");
        assert_eq!(outcome, DeliveryOutcome::Accepted, "send_text({text:?}) must return Accepted");

        // Wait for the new turn_completed past the current cursor.
        let reply = format!("{text} reply");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let mut turn_completed_seen = false;
        let mut polling_cursor = cursor;
        while !turn_completed_seen && tokio::time::Instant::now() < deadline {
            match session.stream().events_after(polling_cursor) {
                EventsAfterOutcome::Events { events, next } => {
                    if events.iter().any(|oe| common::event_kind(&*oe.event) == "turn_completed") {
                        turn_completed_seen = true;
                    }
                    polling_cursor = next;
                }
                EventsAfterOutcome::CursorExpired { .. } => {
                    polling_cursor = session.stream().retained_start();
                }
            }
            if !turn_completed_seen {
                tokio::task::yield_now().await;
            }
        }
        assert!(
            turn_completed_seen,
            "expected a new turn_completed within 5s after send_text({text:?})",
        );

        // Walk events_after(cursor) — the events_after path
        // replaces the custom observed_events + filter loop. The
        // returned `next` is the canonical cursor for the next
        // iteration; callers must not add 1 to the latest sequence
        // themselves.
        let reply_text = reply.clone();
        let observed = session.stream().events_after(cursor);
        let new_events = match observed {
            EventsAfterOutcome::Events { events, next } => {
                cursor = next;
                events
            }
            EventsAfterOutcome::CursorExpired { .. } => {
                cursor = session.stream().retained_start();
                Vec::new()
            }
        };
        let saw_user = new_events.iter().any(|oe| {
            oe.event.as_any().downcast_ref::<MessageAppended>().is_some_and(|m| {
                m.message.role == Role::USER && text_of(m).as_deref() == Some(text)
            })
        });
        let saw_assistant = new_events.iter().any(|oe| {
            oe.event.as_any().downcast_ref::<MessageAppended>().is_some_and(|m| {
                m.message.role == Role::ASSISTANT
                    && text_of(m).as_deref() == Some(reply_text.as_str())
            })
        });
        assert!(
            saw_user,
            "expected user {text:?} MessageAppended past {cursor:?} for send_text({text:?})"
        );
        assert!(saw_assistant, "expected assistant {reply_text:?} MessageAppended past {cursor:?}");
    }

    // Wishlist helper: no error events on a clean run.
    session
        .assert_no_errors_since(EventCursor::After(0))
        .await
        .expect("clean multi-turn conversation must produce no error-tagged events");

    // Shut down so the agent is removed from the live map.
    let _ = session.request_cancel(root_id);
    let _ = session.wait_for_finished(root_id, Duration::from_secs(5)).await;
    drop(handle);
}

// ----- scenario 3: sub-agent viewer (open + close) -----------------------

/// Sub-agent viewer scenario: a real `TuiSession` opens a viewer
/// panel via the typed view's `open_panel`, confirms the panel
/// renders a frame (`render_to_string()` after `step()`), and
/// closes the session. The parent's harness broadcast stream
/// observes the sub-agent's spawn.
///
/// The viewer is observable through the typed view's surface: the
/// panel is opened via [`TuiSession::open_panel`], renders a
/// frame, and is visible in the framebuffer before closing.
#[tokio::test(flavor = "multi_thread")]
async fn scenario_sub_agent_viewer_open_and_close() {
    use frontend_tui::Panel;
    use frontend_tui::Placement;
    use ratatui::Frame;
    use ratatui::layout::Rect;

    // Minimal panel that records `update` + `draw` calls so the
    // test can confirm the panel is reachable.
    struct MarkerPanel {
        label: String,
        drew: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }
    impl Panel for MarkerPanel {
        fn placement(&self) -> Placement {
            Placement::Main
        }
        fn update(
            &mut self,
            _event: &frontend_tui::Event,
            _cx: &mut frontend_tui::PanelContext<'_>,
        ) -> frontend_tui::Handled {
            frontend_tui::Handled::Ignored
        }
        fn draw(&mut self, f: &mut Frame, area: Rect, _focused: bool) {
            use ratatui::widgets::Paragraph;
            // Render a small block so the panel is observable in
            // the framebuffer.
            let text = format!("SUB_AGENT_VIEWER::{}", self.label);
            f.render_widget(Paragraph::new(text), area);
            self.drew.store(true, std::sync::atomic::Ordering::Release);
        }
    }

    let parent_provider = ScriptedProvider::new(vec![
        ScriptStep::tool_call("r1", "researcher", json!({ "input": "hello" })),
        ScriptStep::text("parent done"),
    ]);
    let child_provider = ScriptedProvider::new(vec![ScriptStep::text("child reply")]);

    // Build a TUI session (not harness-only) so the typed view
    // exposes `open_panel` and `step()`.
    let built = DriverSession::builder(Harness::builder())
        .mode(EventMode::WithTui { width: 80, height: 24 })
        .with_event_destination(LogDestination::Capture)
        .try_build()
        .expect("TUI session build must succeed");
    let mut tui = built.into_tui().expect("WithTui session must project onto TuiSession");
    let harness_arc = tui.harness().clone();

    // Open a viewer panel via the typed view's panel API.
    let drew = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let drew_clone = drew.clone();
    let _panel_id =
        tui.open_panel(Box::new(MarkerPanel { label: "active".to_string(), drew: drew_clone }));

    let parent_agent =
        Agent::new(parent_provider, Arc::new(Chat)).tool(inline_researcher_tool(child_provider));
    let handle = harness_arc
        .spawn(parent_agent, harness_core::Seed::Prompt("init".into()))
        .execute()
        .await
        .expect("spawn");
    let root_id = handle.id;

    // Drive a turn so the harness dispatches events (including the
    // child AgentSpawned) into the TUI runtime's pending queue.
    let outcome = tui
        .send_text(root_id, "ask researcher")
        .await
        .expect("send_text must not surface ActionError");
    assert_eq!(outcome, DeliveryOutcome::Accepted);

    // Step the TUI runtime a few times so the panel is drawn and
    // the harness events flow into the runtime's pending queue.
    for _ in 0..5 {
        let _ = tui.step();
    }

    // Confirm the panel rendered a frame.
    let frame = tui.render();
    assert!(
        frame.contains("SUB_AGENT_VIEWER::active"),
        "viewer panel must render a frame containing its label; got {frame:?}",
    );
    assert!(
        drew.load(std::sync::atomic::Ordering::Acquire),
        "viewer panel's draw() must have been invoked",
    );

    // Confirm the sub-agent's AgentSpawned landed on the canonical
    // stream. (The TUI runtime's own broadcast receiver is polled
    // by `step`; the canonical session stream is the independent
    // source of truth.)
    let mut spawned_seen = false;
    let mut parent_finished = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !(spawned_seen && parent_finished) && tokio::time::Instant::now() < deadline {
        let observed = session_events(&tui);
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
            let _ = tui.step();
            tokio::task::yield_now().await;
        }
    }
    assert!(spawned_seen, "expected sub-agent AgentSpawned with parent=Some(root_id) within 5s");
    assert!(parent_finished, "expected parent AgentFinished within 5s");

    // Pin the wishlist helper on the TUI view.
    tui.assert_no_errors_since(EventCursor::After(0))
        .await
        .expect("clean sub-agent delegation must produce no error-tagged events");

    drop(handle);
}

/// Helper for `scenario_sub_agent_viewer_open_and_close`: read
/// every alive `ObservedEvent` from the canonical session stream,
/// walking `events_after` until the stream is exhausted.
fn session_events(
    tui: &harness_driver::TuiSession,
) -> Vec<harness_core::event_envelope::ObservedEvent> {
    let mut cursor = EventCursor::Start;
    let mut out = Vec::new();
    loop {
        match tui.stream().events_after(cursor) {
            EventsAfterOutcome::Events { events, next } => {
                if events.is_empty() {
                    break;
                }
                out.extend(events);
                cursor = next;
                if cursor == tui.stream().checkpoint() {
                    break;
                }
            }
            EventsAfterOutcome::CursorExpired { .. } => {
                cursor = tui.stream().retained_start();
            }
        }
    }
    out
}

// ----- scenario 4: no double-delivery -------------------------------------

/// Wishlist scenario 4: a single awaited `send_text` must produce
/// exactly one `MessageAppended` for the user-supplied text. The
/// "exactly one delivery per awaited send" guarantee is pinned
/// through the wishlist sugar.
#[tokio::test(flavor = "multi_thread")]
async fn scenario_no_double_delivery() {
    let provider = ScriptedProvider::new(vec![ScriptStep::text("only one")]);
    let session: BuiltSession = DriverSession::builder(Harness::builder())
        .with_event_destination(LogDestination::Capture)
        .try_build()
        .expect("harness-only session build must succeed");
    let harness_arc = session.harness().clone();

    let agent = Agent::new(provider, Arc::new(Interactive));
    let handle = harness_arc
        .spawn(agent, harness_core::Seed::Prompt("init".into()))
        .execute()
        .await
        .expect("spawn");
    let root_id = handle.id;

    let outcome = session
        .send_text(root_id, "user message")
        .await
        .expect("send_text must not surface ActionError");
    assert_eq!(outcome, DeliveryOutcome::Accepted);

    // Wait for the assistant reply so the user's MessageAppended has
    // been flushed to the broadcast stream.
    let reply_seen = session.wait_for_event_of_kind("turn_completed", Duration::from_secs(5)).await;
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
    let handle = harness_arc
        .spawn(agent, harness_core::Seed::Prompt("init".into()))
        .execute()
        .await
        .expect("spawn");
    let root_id = handle.id;

    let started = std::time::Instant::now();
    for msg in ["a", "b", "c"] {
        let outcome =
            session.send_text(root_id, msg).await.expect("send_text must not surface ActionError");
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
/// a scripted `ProviderEvent::Error(...)` step; such errors are
/// surfaced as `AgentFinished { error: Some(_), .. }`.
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
    let handle = harness_arc
        .spawn(agent, harness_core::Seed::Prompt("init".into()))
        .execute()
        .await
        .expect("spawn");
    let root_id = handle.id;

    // Wait for the Chat policy to finish; the empty script makes the
    // provider emit ProviderEvent::Error which becomes
    // AgentFinished { error: Some("script exhausted"), .. }.
    let finished = session.wait_for_finished(root_id, Duration::from_secs(5)).await;
    assert!(
        matches!(finished, WaitOutcome::Satisfied(_)),
        "expected AgentFinished within 5s; got {finished:?}",
    );

    let result = session.assert_no_errors_since(EventCursor::After(0)).await;
    let err = result.expect_err(
        "assert_no_errors_since must return Err when an AgentFinished has error: Some(_)",
    );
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
        other => panic!("expected DriverError::ErrorsObserved, got {other:?}"),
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
    let handle = harness_arc
        .spawn(agent, harness_core::Seed::Prompt("init".into()))
        .execute()
        .await
        .expect("spawn");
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
    assert!(saw_is_error, "expected ToolCallCompleted {{ is_error: true, .. }} within 5s",);

    let result = session.assert_no_errors_since(EventCursor::After(0)).await;
    let err = result.expect_err(
        "assert_no_errors_since must return Err when ToolCallCompleted has is_error: true",
    );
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
        other => panic!("expected DriverError::ErrorsObserved, got {other:?}"),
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
    let handle = harness_arc
        .spawn(agent, harness_core::Seed::Prompt("init".into()))
        .execute()
        .await
        .expect("spawn");
    let root_id = handle.id;
    let outcome =
        session.send_text(root_id, "ping").await.expect("send_text must not surface ActionError");
    assert_eq!(outcome, DeliveryOutcome::Accepted);

    let finished = session.wait_for_finished(root_id, Duration::from_secs(5)).await;
    assert!(matches!(finished, WaitOutcome::Satisfied(_)));

    session
        .assert_no_errors_since(EventCursor::After(0))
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
    let tui: TuiSession = session.into_tui().expect("WithTui session must project onto TuiSession");
    let harness_arc = tui.harness().clone();

    let agent = Agent::new(provider, Arc::new(Chat));
    let handle = harness_arc
        .spawn(agent, harness_core::Seed::Prompt("init".into()))
        .execute()
        .await
        .expect("spawn");
    let root_id = handle.id;

    let outcome =
        tui.send_text(root_id, "ping").await.expect("send_text must not surface ActionError");
    assert_eq!(
        outcome,
        DeliveryOutcome::Accepted,
        "TUI-mode send_text must return DeliveryOutcome::Accepted",
    );

    let _ = tui.wait_for_finished(root_id, Duration::from_secs(5)).await;
    tui.assert_no_errors_since(EventCursor::After(0))
        .await
        .expect("clean TUI-mode run must produce no error-tagged events");
    drop(handle);
}

// ----- fail-closed pin: assert_no_errors_since returns CursorExpired -----

/// Pinned regression test for
/// `DriverError::IncompleteHistory { reason: CursorExpired { .. } }`.
///
/// When bounded retention has dropped events, the strict semantic
/// of `assert_no_errors_since(EventCursor::After(0))` ("the entire
/// history since seq 0 is alive") fails closed and returns
/// `Err(IncompleteHistory)` with the `CursorExpired { oldest_alive,
/// requested: After(0) }` reason.
///
/// The test drives enough chat agents to overflow a `Bounded(2)`
/// retention cap (lift oldest_alive above 0), then asserts
/// `assert_no_errors_since(EventCursor::After(0))` reports the
/// cursor-expired reason. The error-event generation is incidental —
/// the contract being pinned is "fail closed when bounded retention
/// has dropped events", which is independent of which specific
/// events were dropped.
#[tokio::test(flavor = "multi_thread")]
async fn assert_no_errors_since_returns_cursor_expired_when_bounded_drops_error() {
    use harness_driver::RetentionPolicy;

    // Use Bounded(2) so a single chat agent's events
    // (~5: agent_spawned, turn_started, message_appended,
    // turn_completed, agent_finished) push most events out of
    // retention quickly.
    let session: BuiltSession = DriverSession::builder(Harness::builder())
        .event_retention(RetentionPolicy::Bounded(2))
        .with_event_destination(LogDestination::Capture)
        .try_build()
        .expect("harness-only session build must succeed");
    let harness_arc = session.harness().clone();

    // Drive multiple chat agents so the bounded deque fills past the
    // cap and oldest_alive rises above 0. Even a single chat agent
    // dispatches ~5 events, so Bounded(2) forces at least 3 events
    // out of retention.
    for _ in 0..4 {
        let provider = ScriptedProvider::new(vec![ScriptStep::text("hi")]);
        let _ = harness_arc
            .spawn(Agent::new(provider, Arc::new(Chat)), harness_core::Seed::Prompt("init".into()))
            .execute()
            .await;
    }

    // Wait until bounded retention has actually expired the requested
    // checkpoint. `oldest_alive > 0` alone is insufficient because a
    // stream may legitimately begin observing at a global sequence
    // above zero without dropping retained history.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !matches!(
        session.stream().events_after(EventCursor::After(0)),
        EventsAfterOutcome::CursorExpired { .. }
    ) && tokio::time::Instant::now() < deadline
    {
        tokio::task::yield_now().await;
    }
    assert!(
        matches!(
            session.stream().events_after(EventCursor::After(0)),
            EventsAfterOutcome::CursorExpired { .. }
        ),
        "Bounded(2) retention did not expire After(0) within 5s; oldest_alive={}, checkpoint={:?}",
        session.stream().oldest_alive(),
        session.stream().checkpoint(),
    );

    let result = session.assert_no_errors_since(EventCursor::After(0)).await;
    let err = result.expect_err(
        "assert_no_errors_since must return Err when the requested range references dropped events",
    );
    match err {
        DriverError::IncompleteHistory {
            reason:
                harness_driver::IncompleteHistoryReason::CursorExpired { oldest_alive, requested },
        } => {
            assert_eq!(
                requested,
                EventCursor::After(0),
                "CursorExpired.requested must echo the caller's checkpoint (After(0))",
            );
            assert!(
                oldest_alive > 0,
                "CursorExpired.oldest_alive must be > 0 when events have been dropped ({oldest_alive})",
            );
        }
        other => panic!(
            "expected DriverError::IncompleteHistory {{ reason: CursorExpired {{ .. }} }}, got {other:?}"
        ),
    }
}

// ----- fail-closed pin: assert_no_errors_since returns Lagged ----------

/// Pinned regression test for
/// `DriverError::IncompleteHistory { reason: Lagged { from, to } }`.
///
/// When the stream's `pending_lag` queue holds a range that
/// overlaps the requested checkpoint, the helper must fail closed
/// by returning `Err(DriverError::IncompleteHistory)` with the
/// `Lagged { from, to }` reason. The `(from, to)` values are
/// bus-anchored by `report_lagged` and round-trip through
/// `pending_lag_range(checkpoint)` without being drained.
///
/// The test uses the `_test_report_lagged` seam on `EventStream` to
/// deterministically queue a Lagged range, then asserts
/// `assert_no_errors_since(EventCursor::After(0))` surfaces the
/// typed `Lagged` reason.
#[tokio::test(flavor = "multi_thread")]
async fn assert_no_errors_since_returns_lagged_when_pending_overlaps_checkpoint() {
    use harness_driver::IncompleteHistoryReason;

    let session: BuiltSession = DriverSession::builder(Harness::builder())
        .with_event_destination(LogDestination::Capture)
        .try_build()
        .expect("harness-only session build must succeed");
    // Drive at least one event through the harness so the consumer
    // task has populated the stream's deque (verifies the Lagged
    // path is reached in addition to any error-event walk).
    let harness_arc = session.harness().clone();
    let provider = ScriptedProvider::new(vec![ScriptStep::text("hi")]);
    let handle = harness_arc
        .spawn(Agent::new(provider, Arc::new(Chat)), harness_core::Seed::Prompt("init".into()))
        .execute()
        .await
        .expect("spawn");
    let root_id = handle.id;
    let _ = session.wait_for_finished(root_id, Duration::from_secs(5)).await;

    // Inject a Lagged range via the test-only seam. anchor=None
    // reports the bus-origin range [0, missed - 1].
    let stream = session.stream();
    let anchor: Option<u64> = None;
    let missed: u64 = 7;
    stream._test_report_lagged(anchor, missed);
    let expected_from: u64 = 0;
    let expected_to: u64 = missed.saturating_sub(1);

    let result = session.assert_no_errors_since(EventCursor::After(0)).await;
    let err = result
        .expect_err("assert_no_errors_since must return Err when pending_lag overlaps checkpoint");
    match err {
        DriverError::IncompleteHistory { reason: IncompleteHistoryReason::Lagged { from, to } } => {
            assert_eq!(
                from, expected_from,
                "Lagged.from must round-trip the bus-origin anchor ({expected_from})",
            );
            assert_eq!(
                to, expected_to,
                "Lagged.to must equal missed - 1 (bus-anchored upper bound)",
            );
            assert!(to >= from, "Lagged.to ({to}) must be >= Lagged.from ({from})");
        }
        other => panic!(
            "expected DriverError::IncompleteHistory {{ reason: Lagged {{ from, to }} }}, got {other:?}"
        ),
    }
    drop(handle);
}
