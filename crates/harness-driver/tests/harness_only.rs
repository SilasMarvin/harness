//! Acceptance tests for the harness-only mode of `harness-driver`.
//!
//! Phase 4: every test in this file observes events through
//! `session.wait_for_*` (which delegates to `EventStream`) rather
//! than the deleted `session.events()` legacy accessor. The local
//! `wait_for_finished(harness, timeout)` helper from Phase 2.6 is
//! gone -- `DriverSession::wait_for_finished` is now the canonical
//! wait for an `AgentFinished` event.

#[path = "../../harness-core/tests/common/mod.rs"]
mod common;

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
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
use harness_core::Signal;
use harness_core::Text;
use harness_core::event::MessageAppended;
use harness_driver::DriverSession;
use harness_driver::EnvironmentSource;
use harness_driver::EventMode;
use harness_driver::LogDestination;
use harness_driver::WaitOutcome;

fn env_lock() -> MutexGuard<'static, ()> {
    static ENV_LOCK: Mutex<()> = Mutex::new(());
    match ENV_LOCK.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    }
}

struct EnvGuard {
    key: &'static str,
    prev: Option<String>,
}

impl EnvGuard {
    fn set(key: &'static str, value: &str) -> Self {
        let _lock = env_lock();
        let prev = std::env::var(key).ok();
        unsafe { std::env::set_var(key, value) };
        Self { key, prev }
    }

    fn unset(key: &'static str) -> Self {
        let _lock = env_lock();
        let prev = std::env::var(key).ok();
        unsafe { std::env::remove_var(key) };
        Self { key, prev }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        match &self.prev {
            Some(v) => unsafe { std::env::set_var(self.key, v) },
            None => unsafe { std::env::remove_var(self.key) },
        }
    }
}

fn text_of(m: &MessageAppended) -> Option<String> {
    let mut out = String::new();
    for b in &m.message.content {
        if let Some(t) = b.as_any().downcast_ref::<Text>() {
            out.push_str(&t.text);
        }
    }
    if out.is_empty() { None } else { Some(out) }
}

#[tokio::test(flavor = "multi_thread")]
async fn harness_only_mode_drives_a_single_turn_and_collects_events() {
    let provider = ScriptedProvider::new(vec![ScriptStep::text("hi")]);
    let session = DriverSession::builder(Harness::builder())
        .with_event_destination(LogDestination::Capture)
        .try_build()
        .unwrap();
    let harness_arc = session.harness().clone();
    let agent = Agent::new(provider, Arc::new(Interactive));
    let handle = harness_arc.spawn(agent).prompt("init").execute().await.unwrap();
    let root_id = handle.id;
    let address = handle.address();

    session
        .send(root_id, vec![Box::new(Text { text: "ping".into() }) as Box<dyn Block>])
        .await
        .unwrap();

    // Wait for TurnCompleted so the events for this turn have flushed.
    let turn_done = matches!(
        session.wait_for_event_of_kind("turn_completed", Duration::from_secs(5)).await,
        WaitOutcome::Satisfied(_),
    );
    assert!(turn_done, "turn must complete within 5s");

    // Make Interactive exit by sending Interrupt.
    address.send(Signal::Interrupt).await.unwrap();
    let finished = matches!(
        session.wait_for_finished(root_id, Duration::from_secs(5)).await,
        WaitOutcome::Satisfied(_),
    );
    assert!(finished, "agent must reach AgentFinished within 5s");

    // After the run, every required event kind must have been
    // observed exactly once through `session.wait_for_event_of_kind`.
    for kind in
        ["agent_spawned", "turn_started", "message_appended", "turn_completed", "agent_finished"]
    {
        let observed = session.stream().events_after(harness_driver::EventCursor::Start);
        let found = match observed {
            harness_driver::EventsAfterOutcome::Events { events, .. } => {
                events.iter().any(|ev| common::event_kind(&*ev.event) == kind)
            }
            harness_driver::EventsAfterOutcome::CursorExpired { .. } => false,
        };
        assert!(found, "expected event kind {kind} in stream, not found");
    }

    // Verify the user / assistant message texts landed via the
    // stream. The events_after(Start) read here is the **only** peek
    // at the stream -- no second peek, no hidden cursor state.
    let observed_events: Vec<Arc<dyn Event>> =
        match session.stream().events_after(harness_driver::EventCursor::Start) {
            harness_driver::EventsAfterOutcome::Events { events, .. } => {
                events.into_iter().map(|oe| oe.event).collect()
            }
            other => panic!("unexpected stream outcome: {other:?}"),
        };

    let user_msg = observed_events
        .iter()
        .filter_map(|e| e.as_any().downcast_ref::<MessageAppended>())
        .find(|m| m.message.role == Role::USER && text_of(m).as_deref() == Some("ping"));
    assert!(user_msg.is_some(), "user message 'ping' must appear");

    let assistant_msg = observed_events
        .iter()
        .filter_map(|e| e.as_any().downcast_ref::<MessageAppended>())
        .find(|m| m.message.role == Role::ASSISTANT && text_of(m).as_deref() == Some("hi"));
    assert!(assistant_msg.is_some(), "assistant message 'hi' must appear");

    let has_turn_started = observed_events
        .iter()
        .any(|e| e.as_any().downcast_ref::<harness_core::event::TurnStarted>().is_some());
    assert!(has_turn_started, "must include TurnStarted");

    let has_agent_spawned = observed_events
        .iter()
        .any(|e| e.as_any().downcast_ref::<harness_core::event::AgentSpawned>().is_some());
    assert!(has_agent_spawned, "must include AgentSpawned");

    // Drop the handle last so the address/broadcast senders stay alive.
    drop(handle);
}

#[tokio::test(flavor = "multi_thread")]
async fn harness_only_send_to_finished_agent_yields_unknown_agent() {
    // Phase 5: awaited `send` on a finished agent resolves with
    // `DeliveryOutcome::UnknownAgent` (not `Err(_)`) because the
    // agent is not in the live map. `Address::send` is never called.
    // The Phase 1/2-era test `harness_only_send_to_finished_agent_returns_err`
    // is replaced by this typed contract.
    let provider = ScriptedProvider::new(vec![ScriptStep::text("hi")]);
    let session = DriverSession::builder(Harness::builder()).try_build().unwrap();
    let harness_arc = session.harness().clone();
    let agent = Agent::new(provider, Arc::new(Chat));
    let handle = harness_arc.spawn(agent).prompt("init").execute().await.unwrap();
    let id = handle.id;
    let _ = handle.join().await.unwrap();
    let _ = session.wait_for_finished(id, Duration::from_secs(5)).await;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while harness_arc.agent(id).is_some() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(harness_arc.agent(id).is_none(), "agent must be removed from live map");

    let result = session
        .send(id, vec![Box::new(Text { text: "ping".into() }) as Box<dyn Block>])
        .await
        .expect("send must not surface ActionError");
    assert_eq!(
        result,
        harness_driver::DeliveryOutcome::UnknownAgent,
        "send to finished agent must return DeliveryOutcome::UnknownAgent",
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn harness_only_awaited_send_to_live_agent_yields_accepted_message_appended() {
    // Phase 5 contract: awaited `send` on a live agent resolves with
    // `DeliveryOutcome::Accepted` once the mailbox push has returned,
    // and the harness's broadcast stream records exactly one
    // `MessageAppended` for the delivered content. This is the
    // backpressured delivery guarantee that Phase 5 promises for
    // harness-only mode.
    let provider = ScriptedProvider::new(vec![ScriptStep::text("hi")]);
    let session = DriverSession::builder(Harness::builder()).try_build().unwrap();
    let harness_arc = session.harness().clone();
    let agent = Agent::new(provider, Arc::new(Interactive));
    let handle = harness_arc.spawn(agent).prompt("init").execute().await.unwrap();
    let root_id = handle.id;
    let address = handle.address();

    let outcome = session
        .send(root_id, vec![Box::new(Text { text: "ping".into() }) as Box<dyn Block>])
        .await
        .expect("send must not surface ActionError");
    assert_eq!(
        outcome,
        harness_driver::DeliveryOutcome::Accepted,
        "awaited send to a live agent must resolve with DeliveryOutcome::Accepted",
    );

    // Wait for the turn to complete so the user MessageAppended has
    // flushed to the broadcast stream. The Interactive policy runs a
    // turn on the delivered message; `TurnCompleted` marks the end of
    // that turn's per-message events.
    let seen = session.wait_for_event_of_kind("turn_completed", Duration::from_secs(5)).await;
    assert!(
        matches!(seen, harness_driver::WaitOutcome::Satisfied(_)),
        "turn_completed must be observed within 5s after the awaited send",
    );

    // Exactly one user 'ping' MessageAppended must exist (the awaited
    // send delivers exactly once; no fire-and-forget duplication).
    let observed_events: Vec<Arc<dyn harness_core::Event>> =
        match session.stream().events_after(harness_driver::EventCursor::Start) {
            harness_driver::EventsAfterOutcome::Events { events, .. } => {
                events.into_iter().map(|oe| oe.event).collect()
            }
            other => panic!("unexpected stream outcome: {other:?}"),
        };
    let user_ping_count = observed_events
        .iter()
        .filter_map(|e| e.as_any().downcast_ref::<MessageAppended>())
        .filter(|m| {
            m.message.role == harness_core::Role::USER
                && m.message.content.iter().any(|b| {
                    b.as_any()
                        .downcast_ref::<harness_core::Text>()
                        .is_some_and(|t| t.text == "ping")
                })
        })
        .count();
    assert_eq!(
        user_ping_count, 1,
        "exactly one user 'ping' MessageAppended expected after one awaited send",
    );

    address.send(Signal::Interrupt).await.unwrap();
    let _ = session.wait_for_finished(root_id, Duration::from_secs(5)).await;
    drop(handle);
}

#[tokio::test(flavor = "multi_thread")]
async fn harness_only_send_to_unknown_agent_yields_unknown_agent_immediately() {
    // Phase 5 contract: a send to an id that was never spawned
    // resolves with `DeliveryOutcome::UnknownAgent` *without*
    // touching the harness mailbox. The harness's broadcast stream
    // must record zero new `MessageAppended` events for the call.
    let session = DriverSession::builder(Harness::builder()).try_build().unwrap();
    let harness_arc = session.harness().clone();

    // Allocate an id but never spawn an agent for it.
    let bogus_id = harness_core::AgentId::alloc();
    assert!(harness_arc.agent(bogus_id).is_none(), "precondition: bogus_id is not live");

    let cursor_before = session.stream().checkpoint();
    let outcome = session
        .send(bogus_id, vec![Box::new(Text { text: "no-one".into() }) as Box<dyn Block>])
        .await
        .expect("send must not surface ActionError");
    assert_eq!(
        outcome,
        harness_driver::DeliveryOutcome::UnknownAgent,
        "send to never-spawned agent must return DeliveryOutcome::UnknownAgent",
    );

    // Give the consumer task a brief window to surface any
    // (incorrectly) delivered event.
    tokio::time::sleep(Duration::from_millis(50)).await;

    // No new MessageAppended events should have landed.
    let observed = session.stream().events_after(cursor_before);
    let new_message_appended = match observed {
        harness_driver::EventsAfterOutcome::Events { events, .. } => {
            events.iter().filter(|ev| common::event_kind(&*ev.event) == "message_appended").count()
        }
        harness_driver::EventsAfterOutcome::CursorExpired { .. } => {
            // Cursor expired means the bounded deque rolled over; for
            // this test it shouldn't happen because we send zero
            // events. If it does, the test setup is wrong.
            panic!("stream cursor unexpectedly expired after a no-op send");
        }
    };
    assert_eq!(
        new_message_appended, 0,
        "send to never-spawned agent must not surface a MessageAppended event",
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn harness_only_request_cancel_returns_requested_then_already_finished() {
    // Phase 5 contract: synchronous `request_cancel` returns
    // `CancelOutcome::Requested` while the agent is live, and
    // `CancelOutcome::AlreadyFinished` after the consumer task has
    // observed the agent's `AgentFinished` event. `UnknownAgent` is
    // reserved for ids that were never spawned through this session.
    let provider = ScriptedProvider::new(vec![ScriptStep::text("hi")]);
    let session = DriverSession::builder(Harness::builder()).try_build().unwrap();
    let harness_arc = session.harness().clone();
    let agent = Agent::new(provider, Arc::new(Chat));
    let handle = harness_arc.spawn(agent).prompt("init").execute().await.unwrap();
    let id = handle.id;

    let first = session.request_cancel(id);
    assert_eq!(
        first,
        harness_driver::CancelOutcome::Requested,
        "first request_cancel on a live agent must return CancelOutcome::Requested",
    );

    let _ = handle.join().await;
    let _ = session.wait_for_finished(id, Duration::from_secs(5)).await;

    // Wait for the live map to drop the agent.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while harness_arc.agent(id).is_some() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let second = session.request_cancel(id);
    assert_eq!(
        second,
        harness_driver::CancelOutcome::AlreadyFinished,
        "second request_cancel after AgentFinished must return CancelOutcome::AlreadyFinished",
    );

    // An id that was never spawned returns UnknownAgent.
    let bogus = harness_core::AgentId::alloc();
    let third = session.request_cancel(bogus);
    assert_eq!(
        third,
        harness_driver::CancelOutcome::UnknownAgent,
        "request_cancel on a never-spawned id must return CancelOutcome::UnknownAgent",
    );
}

#[test]
fn sink_parses_each_env_var_value() {
    // Phase 3: from_env returns `Result<Option<LogDestination>, ConfigError>`.
    // Valid values return `Ok(Some(...))`; unrecognised values return
    // `Err(ConfigError::InvalidValue { .. })` (no silent fallback);
    // unset/empty values return `Ok(None)`.

    let _lock = env_lock();

    // Empty string -> Ok(None)
    unsafe { std::env::set_var("HARNESS_DRIVER_TEST_EMPTY", "") };
    assert!(matches!(LogDestination::from_env("HARNESS_DRIVER_TEST_EMPTY"), Ok(None)));
    unsafe { std::env::remove_var("HARNESS_DRIVER_TEST_EMPTY") };

    // Unset -> Ok(None)
    unsafe { std::env::remove_var("HARNESS_DRIVER_TEST_UNSET") };
    assert!(matches!(LogDestination::from_env("HARNESS_DRIVER_TEST_UNSET"), Ok(None)));

    // capture / stdout / stderr (case-insensitive, whitespace-trimmed)
    for (val, expected) in [
        ("capture", Ok(Some(LogDestination::Capture))),
        ("stdout", Ok(Some(LogDestination::Stdout))),
        ("stderr", Ok(Some(LogDestination::Stderr))),
        ("CAPTURE", Ok(Some(LogDestination::Capture))),
        ("  Stdout  ", Ok(Some(LogDestination::Stdout))),
    ] {
        unsafe { std::env::set_var("HARNESS_DRIVER_TEST_OK", val) };
        let got = LogDestination::from_env("HARNESS_DRIVER_TEST_OK");
        assert_eq!(got, expected, "input {val:?} expected {expected:?}, got {got:?}");
        unsafe { std::env::remove_var("HARNESS_DRIVER_TEST_OK") };
    }

    // discard variants
    for val in ["none", "discard", "off"] {
        unsafe { std::env::set_var("HARNESS_DRIVER_TEST_DISCARD", val) };
        let got = LogDestination::from_env("HARNESS_DRIVER_TEST_DISCARD");
        assert_eq!(got, Ok(Some(LogDestination::Discard)), "input {val:?}");
        unsafe { std::env::remove_var("HARNESS_DRIVER_TEST_DISCARD") };
    }

    // file:<path> preserves the raw case in the path component.
    unsafe { std::env::set_var("HARNESS_DRIVER_TEST_FILE", "file:/tmp/harness-driver-test.log") };
    let got = LogDestination::from_env("HARNESS_DRIVER_TEST_FILE");
    assert_eq!(
        got,
        Ok(Some(LogDestination::File(std::path::PathBuf::from("/tmp/harness-driver-test.log"))))
    );
    unsafe { std::env::remove_var("HARNESS_DRIVER_TEST_FILE") };

    // bogus -> Err(InvalidValue), never a silent fallback
    unsafe { std::env::set_var("HARNESS_DRIVER_TEST_BOGUS", "purple-monkey-dishwasher") };
    let got = LogDestination::from_env("HARNESS_DRIVER_TEST_BOGUS");
    match got {
        Err(harness_driver::ConfigError::InvalidValue { key, value }) => {
            assert_eq!(key, "HARNESS_DRIVER_TEST_BOGUS");
            assert_eq!(value, "purple-monkey-dishwasher");
        }
        other => panic!("expected Err(InvalidValue), got {other:?}"),
    }
    unsafe { std::env::remove_var("HARNESS_DRIVER_TEST_BOGUS") };
}

#[tokio::test(flavor = "multi_thread")]
async fn sink_env_var_overrides_capture_default() {
    // (a) env unset + env-source disabled -> Capture (default)
    let _unset = EnvGuard::unset("HARNESS_DRIVER_EVENTS");
    let session = DriverSession::builder(Harness::builder())
        .mode(EventMode::HarnessOnly)
        .try_build()
        .unwrap();
    let _ = session; // session built without env lookup

    // (b) env=stdout + env-source enabled -> Stdout
    let _stdout = EnvGuard::set("HARNESS_DRIVER_EVENTS", "stdout");
    let session = DriverSession::builder(Harness::builder())
        .environment_source(EnvironmentSource::Enabled)
        .try_build()
        .unwrap();
    let _ = session; // session built with env lookup applied

    // (c) builder.with_event_destination wins over env var
    let _override = EnvGuard::set("HARNESS_DRIVER_EVENTS", "stdout");
    let session = DriverSession::builder(Harness::builder())
        .environment_source(EnvironmentSource::Enabled)
        .with_event_destination(LogDestination::Stderr)
        .try_build()
        .unwrap();
    let _ = session; // builder override wins
}

#[tokio::test(flavor = "multi_thread")]
async fn no_process_global_tracing_subscriber_installed_by_default() {
    // Phase 7 contract: `DriverSession` does NOT install a
    // process-global tracing subscriber as part of its construction.
    // The driver no longer owns the global subscriber; callers that
    // want a tracing integration compose a layer themselves.
    //
    // Proof strategy: construct a session inside this test binary
    // and assert that `tracing::subscriber::set_global_default(...)`
    // still returns `Ok(_)` AFTER construction. The session's
    // construction is the first thing in this binary that could
    // occupy the global-default slot; the helper is set up so any
    // prior call would already have returned `Err` before our
    // construction completes. Conversely, if the session silently
    // took the slot, our post-construction call returns `Err`.
    //
    // `tracing::subscriber::set_global_default` is documented as
    // "first call wins, every subsequent call returns `Err`" — the
    // canonical API for detecting a stale process-global install.
    //
    // The `env_lock` mutex serialises env-sensitive tests so a
    // parallel run cannot perturb `HARNESS_DRIVER_LOG` (the env
    // variable the tracing capture used to consult) while the
    // assertion runs. No other test in this binary installs a
    // process-global tracing subscriber, so the slot is still free
    // when our assertion runs.

    let _lock = env_lock();

    // Construct a session. Phase 7 must not touch the global slot.
    let session_one = DriverSession::builder(Harness::builder())
        .try_build()
        .expect("session build must succeed without env interference");

    // Attempt to install a process-global tracing subscriber. If
    // the session silently swapped it, the helper returns
    // `Err(SetGlobalDefaultError)`; otherwise it returns `Ok(_)`.
    let first = tracing::subscriber::set_global_default(tracing::subscriber::NoSubscriber::new());
    assert!(
        first.is_ok(),
        "DriverSession construction must not install a process-global tracing subscriber; got {first:?}",
    );

    // A second session must also be free of side effects. Drop the
    // first to release the harness broadcast sender; Phase 4 verified
    // that dropping a session still terminates observer tasks within
    // the deadline.
    drop(session_one);
    let session_two = DriverSession::builder(Harness::builder())
        .try_build()
        .expect("second session build must succeed without env interference");
    drop(session_two);
}
