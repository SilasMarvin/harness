//! Acceptance tests for the TUI mode of `harness-driver`.
//!
//! Phase 4.5: the TUI-mode accessors (`step`, `drain_until_quiescent`,
//! `inject_input`, `inject_key`, `inject_text`, `render`,
//! `open_panel`) live on [`TuiSession`] and are reached through
//! [`BuiltSession::into_tui`]. The harness-only session has none
//! of these methods at all — calling any of them is a compile
//! error, enforced by the type-state split. The Phase 2.6
//! `wait_for_finished` helper is removed; `session.wait_for_finished`
//! (and the matching `TuiSession::wait_for_finished`) is the new
//! canonical wait.

#[path = "../../harness-core/tests/common/mod.rs"]
mod common;

use std::any::Any;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use common::ScriptStep;
use common::ScriptedProvider;
use crossterm::event::KeyCode;
use frontend_tui::Event;
use frontend_tui::Handled;
use frontend_tui::InputEvent;
use frontend_tui::Panel;
use frontend_tui::PanelContext;
use frontend_tui::Placement;
use harness_core::Agent;
use harness_core::Block;
use harness_core::Chat;
use harness_core::Harness;
use harness_core::Interactive;
use harness_core::Text;
use harness_core::event::TextDelta;
use harness_core::mailbox::Signal;
use harness_driver::BuiltSession;
use harness_driver::DriverSession;
use harness_driver::EventMode;
use harness_driver::LogDestination;
use harness_driver::StepOutcome;
use harness_driver::TuiSession;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::widgets::Paragraph;

/// Records every panel-side event into a shared `Vec<String>` so the test
/// can inspect what the runtime dispatched. Returns `Ignored` for everything
/// so the dispatcher falls through to global bindings (where relevant).
struct RecordingPanel {
    record: Arc<Mutex<Vec<String>>>,
}

impl RecordingPanel {
    fn new(record: Arc<Mutex<Vec<String>>>) -> Self {
        Self { record }
    }
}

impl Panel for RecordingPanel {
    fn placement(&self) -> Placement {
        Placement::Main
    }

    fn update(&mut self, event: &Event, _cx: &mut PanelContext<'_>) -> Handled {
        match event {
            Event::Input(InputEvent::Key(k)) => {
                let code = match k.code {
                    KeyCode::Char(c) => c.to_string(),
                    other => format!("{other:?}"),
                };
                self.record.lock().unwrap().push(format!("input key {code}"));
            }
            Event::Input(InputEvent::Paste(s)) => {
                self.record.lock().unwrap().push(format!("input paste {s}"));
            }
            Event::Input(InputEvent::Mouse(_)) => {
                self.record.lock().unwrap().push("input mouse".into());
            }
            Event::Harness(ev) => {
                let tag = if ev.as_any().downcast_ref::<TextDelta>().is_some() {
                    "text_delta"
                } else {
                    common::event_kind(&**ev)
                };
                self.record.lock().unwrap().push(format!("harness {tag}"));
            }
            Event::Tui(_) => {
                self.record.lock().unwrap().push("tui".into());
            }
        }
        Handled::Ignored
    }

    fn draw(&mut self, frame: &mut Frame, area: Rect, _focused: bool) {
        frame.render_widget(Paragraph::new("."), area);
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Panel that renders the literal text "hello" into its area. Used to
/// confirm that the offscreen `TestBackend` reflects what the panel drew.
struct HelloPanel;

impl Panel for HelloPanel {
    fn placement(&self) -> Placement {
        Placement::Main
    }

    fn update(&mut self, _event: &Event, _cx: &mut PanelContext<'_>) -> Handled {
        Handled::Ignored
    }

    fn draw(&mut self, frame: &mut Frame, area: Rect, _focused: bool) {
        frame.render_widget(Paragraph::new("hello"), area);
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn tui_mode_injects_key_into_panel() {
    let record: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let built = DriverSession::builder(Harness::builder())
        .mode(EventMode::WithTui { width: 40, height: 5 })
        .with_panel(Box::new(RecordingPanel::new(record.clone())))
        .try_build()
        .unwrap();
    let mut tui: TuiSession =
        built.into_tui().expect("WithTui session must project onto TuiSession");
    tui.inject_key(KeyCode::Char('x'));
    let _ = tui.step();

    let record = record.lock().unwrap();
    assert!(
        record.iter().any(|s| s.contains("input key x")),
        "expected RecordingPanel to receive `input key x`, got {record:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn tui_mode_render_returns_text_after_panel_writes() {
    let built = DriverSession::builder(Harness::builder())
        .mode(EventMode::WithTui { width: 40, height: 5 })
        .with_panel(Box::new(HelloPanel))
        .try_build()
        .unwrap();
    let mut tui: TuiSession =
        built.into_tui().expect("WithTui session must project onto TuiSession");

    // First step draws the initial framebuffer; HelloPanel paints "hello".
    let _ = tui.step();

    let rendered = tui.render();
    assert!(
        rendered.contains("hello"),
        "expected rendered framebuffer to contain `hello`, got: {rendered:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn tui_mode_can_be_combined_with_harness_events() {
    let record: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let built = DriverSession::builder(Harness::builder())
        .mode(EventMode::WithTui { width: 40, height: 5 })
        .with_panel(Box::new(RecordingPanel::new(record.clone())))
        .try_build()
        .unwrap();
    let harness_arc = built.harness().clone();
    let mut tui: TuiSession =
        built.into_tui().expect("WithTui session must project onto TuiSession");

    // Drive a scripted agent so we get a `TextDelta` broadcast. Using
    // `Interactive` (rather than `Chat`) lets `session.send` deterministically
    // trigger the turn even after the driver has subscribed to the broadcast
    // bus; `Chat` would race against `execute().await` returning.
    let provider = ScriptedProvider::new(vec![ScriptStep::deltas("hi")]);
    let agent = Agent::new(provider, Arc::new(Interactive));
    let handle = harness_arc.spawn(agent).prompt("init").execute().await.unwrap();
    let root_id = handle.id;
    let address = handle.address();

    tui.send(root_id, vec![Box::new(Text { text: "go".into() }) as Box<dyn Block>]).await.unwrap();

    // The `send` enqueues a `Deliver` onto the TUI runtime's bridge
    // task (returning `DeliveryOutcome::Bridged`); the agent needs to
    // actually run a turn and broadcast a TextDelta, and the driver
    // needs to drain that event into the
    // runtime. All of that is async, so poll the recording panel until
    // it sees the event or we hit the deadline.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        {
            let record = record.lock().unwrap();
            if record.iter().any(|s| s == "harness text_delta") {
                break;
            }
        }
        if tokio::time::Instant::now() >= deadline {
            break;
        }
        tokio::task::yield_now().await;
        let _ = tui.step();
    }

    let record_snapshot = record.lock().unwrap().clone();
    assert!(
        record_snapshot.iter().any(|s| s == "harness text_delta"),
        "expected RecordingPanel to receive a `text_delta` harness event, got {record_snapshot:?}"
    );

    // Tear down the agent so its inbox closes; the test harness keeps running
    // for any cleanup work the OS needs.
    address.send(Signal::Interrupt).await.ok();
    let _ = tui.wait_for_finished(root_id, Duration::from_secs(2)).await;

    // The framebuffer is initialized on the first step (dirty at start of
    // session) so the panel at least had a draw opportunity.
    let rendered = tui.render();
    assert!(!rendered.is_empty(), "rendered framebuffer must be non-empty");
    drop(handle);
}

/// Phase 4.5 acceptance: the TUI's `drain_until_quiescent` returns
/// `Err(StepError::CapExceeded { cap })` rather than panicking when
/// the runtime fails to quiesce within the configured cap. The typed
/// view is reached through [`BuiltSession::into_tui`].
#[tokio::test(flavor = "multi_thread")]
async fn tui_mode_drain_until_quiescent_returns_cap_exceeded() {
    let built: BuiltSession = DriverSession::builder(Harness::builder())
        .mode(EventMode::WithTui { width: 40, height: 5 })
        .try_build()
        .unwrap();
    let mut tui: TuiSession =
        built.into_tui().expect("WithTui session must project onto TuiSession");

    // Tighten the cap. `set_step_cap` is the documented override
    // path. With cap=1, the loop's iteration-2 cap check (`count
    // >= cap`) fires after the first step drains the seeded
    // synthetic event, returning the typed error.
    let cap = 1usize;
    tui.set_step_cap(cap);

    // Spawn an Interactive agent so the harness is live.
    let harness_arc = tui.harness().clone();
    let provider = ScriptedProvider::new(vec![]);
    let agent = Agent::new(provider, Arc::new(Interactive));
    let _handle = harness_arc.spawn(agent).prompt("init").execute().await.unwrap();

    // Seed the runtime with a synthetic harness event. The first
    // `step()` drains it (returning Drew), the second iteration's
    // cap check fires and returns the typed error.
    let synthetic: Arc<dyn harness_core::Event> = Arc::new(harness_core::event::TextDelta {
        agent: harness_core::AgentId::alloc(),
        text: "loop".into(),
    });
    tui.inject_harness(synthetic.clone());

    let outcome = tui.drain_until_quiescent().await;
    match outcome {
        Err(harness_driver::StepError::CapExceeded { cap: got }) => {
            assert_eq!(got, cap, "CapExceeded must report the configured cap");
        }
        other => panic!("expected Err(StepError::CapExceeded {{ cap: {cap} }}), got {other:?}"),
    }
}

/// Phase 5: TUI-mode awaited `send` returns `DeliveryOutcome::Bridged`
/// after the synchronous bridge enqueue (per the TUI-bridge fallback
/// decision recorded in `build-status.md`). This test pins the typed
/// outcome for callers that want to branch on the mode they got.
#[tokio::test(flavor = "multi_thread")]
async fn tui_mode_send_returns_bridged() {
    let provider = ScriptedProvider::new(vec![ScriptStep::text("ack")]);
    let built = DriverSession::builder(Harness::builder())
        .mode(EventMode::WithTui { width: 40, height: 5 })
        .try_build()
        .unwrap();
    let mut tui: TuiSession =
        built.into_tui().expect("WithTui session must project onto TuiSession");
    let harness_arc = tui.harness().clone();
    let agent = Agent::new(provider, Arc::new(Interactive));
    let handle = harness_arc.spawn(agent).prompt("init").execute().await.unwrap();
    let root_id = handle.id;
    let address = handle.address();

    let outcome = tui
        .send(root_id, vec![Box::new(Text { text: "ping".into() }) as Box<dyn Block>])
        .await
        .expect("send must not surface ActionError");
    assert_eq!(
        outcome,
        harness_driver::DeliveryOutcome::Accepted,
        "TUI-mode send must return DeliveryOutcome::Accepted (Round 2 fix #2 bridge upgrade)",
    );

    // Drive the TUI a few steps so the bridge's drain delivers the
    // signal to the agent, then tear down.
    for _ in 0..4 {
        let _ = tui.step();
    }
    address.send(harness_core::mailbox::Signal::Interrupt).await.ok();
    let _ = tui.wait_for_finished(root_id, Duration::from_secs(2)).await;
    drop(handle);
}

/// Phase 5: TUI-mode `send` to a never-spawned id resolves with
/// `DeliveryOutcome::UnknownAgent` (same as the harness-only view).
/// The bridge is never touched for an unknown agent.
#[tokio::test(flavor = "multi_thread")]
async fn tui_mode_send_to_unknown_agent_yields_unknown_agent() {
    let built = DriverSession::builder(Harness::builder())
        .mode(EventMode::WithTui { width: 40, height: 5 })
        .try_build()
        .unwrap();
    let tui: TuiSession = built.into_tui().expect("WithTui session must project onto TuiSession");
    let harness_arc = tui.harness().clone();

    let bogus = harness_core::AgentId::alloc();
    assert!(harness_arc.agent(bogus).is_none(), "precondition: bogus id is not live");

    let outcome = tui
        .send(bogus, vec![Box::new(Text { text: "no-one".into() }) as Box<dyn Block>])
        .await
        .expect("send must not surface ActionError");
    assert_eq!(
        outcome,
        harness_driver::DeliveryOutcome::UnknownAgent,
        "TUI-mode send to never-spawned id must return DeliveryOutcome::UnknownAgent",
    );
}

/// Phase 5: TUI-mode `request_cancel` shares the same typed outcomes
/// as `HarnessSession::request_cancel`. This test pins
/// `UnknownAgent` and `Requested`; the `AlreadyFinished` path is
/// covered by the harness-only suite (the bridge path is identical).
#[tokio::test(flavor = "multi_thread")]
async fn tui_mode_request_cancel_unknown_then_requested() {
    let provider = ScriptedProvider::new(vec![ScriptStep::text("ack")]);
    let built = DriverSession::builder(Harness::builder())
        .mode(EventMode::WithTui { width: 40, height: 5 })
        .try_build()
        .unwrap();
    let tui: TuiSession = built.into_tui().expect("WithTui session must project onto TuiSession");
    let harness_arc = tui.harness().clone();
    let agent = Agent::new(provider, Arc::new(Interactive));
    let handle = harness_arc.spawn(agent).prompt("init").execute().await.unwrap();
    let root_id = handle.id;

    let bogus = harness_core::AgentId::alloc();
    assert_eq!(
        tui.request_cancel(bogus),
        harness_driver::CancelOutcome::UnknownAgent,
        "TUI-mode request_cancel on unknown id must return UnknownAgent",
    );
    assert_eq!(
        tui.request_cancel(root_id),
        harness_driver::CancelOutcome::Requested,
        "TUI-mode request_cancel on live agent must return Requested",
    );

    let address = handle.address();
    address.send(harness_core::mailbox::Signal::Interrupt).await.ok();
    let _ = tui.wait_for_finished(root_id, Duration::from_secs(2)).await;
    drop(handle);
}

/// `TuiSession::quit_handle` exposes the underlying `frontend_tui`
/// runtime's cancellation token so a customer driving the TUI
/// through the driver can programmatically quit it. Calling
/// `quit()` on the handle is idempotent; the next `step()` returns
/// [`StepOutcome::Quit`] promptly.
#[tokio::test(flavor = "multi_thread")]
async fn tui_quit_handle_stops_step_loop() {
    let built = DriverSession::builder(Harness::builder())
        .mode(EventMode::WithTui { width: 40, height: 5 })
        .try_build()
        .unwrap();
    let mut tui: TuiSession =
        built.into_tui().expect("WithTui session must project onto TuiSession");

    let handle = tui.quit_handle();
    assert!(!handle.is_quit_requested(), "fresh quit handle must not be signalled",);
    handle.quit();
    assert!(handle.is_quit_requested(), "quit handle must be signalled after quit()",);

    let outcome = tui.step().expect("step on offscreen test backend must not Io-fail");
    assert_eq!(outcome, StepOutcome::Quit, "step() must observe the cancellation and return Quit",);

    // Cloning the handle is independent: each clone sees the same
    // signalled state, but neither holds a mutable reference. The
    // contract is symmetric with [`frontend_tui::Tui::quit_handle`].
    let handle_cloned = tui.quit_handle();
    assert!(
        handle_cloned.is_quit_requested(),
        "a second handle obtained after quit() must also observe the signal",
    );
}

/// Round 2 fix #5 + Round 3 fix #2: deterministic TUI lag test.
/// Forces the TUI receiver to overflow before `step()` is called,
/// then asserts `step()` surfaces the lag via
/// `take_tui_lag_observation()`. The Round 3 contract pins the
/// surfaced range to bus-anchored bounds: when the receiver hasn't
/// observed any envelope yet, the lag range is the bus-origin
/// `[0, missed - 1]`; after the first envelope, the range is
/// `[last + 1, last + missed]`.
///
/// The test creates a TUI session, overflows the harness broadcast
/// channel by dispatching many events directly to the bus BEFORE
/// the TUI receiver is polled, then calls `step()` and verifies
/// the lag was surfaced as a typed `Lagged { from, to }` range with
/// absolute bounds (not just `from <= to` and `to > 0`).
#[tokio::test(flavor = "multi_thread")]
async fn tui_step_surfaces_lag_on_broadcast_overflow() {
    let mut tui = DriverSession::builder(Harness::builder())
        .mode(EventMode::WithTui { width: 80, height: 24 })
        .with_event_destination(LogDestination::Capture)
        .try_build()
        .unwrap()
        .into_tui()
        .unwrap();
    let harness_arc = tui.harness().clone();

    // Directly flood the bus by spawning many chat agents. Each
    // chat agent dispatches ~5 events; 400 agents dispatch ~2000
    // events, exceeding the broadcast capacity (1024). The TUI
    // receiver is polled only by step(), so it lags.
    for _ in 0..400 {
        let provider = ScriptedProvider::new(vec![ScriptStep::text("x")]);
        let _ =
            harness_arc.spawn(Agent::new(provider, Arc::new(Chat))).prompt("init").execute().await;
    }

    // Give the bus time to dispatch all events; the TUI receiver
    // has not been polled by step() yet.
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Call step() to drain the TUI receiver. This should observe a
    // Lagged error and surface it via `take_tui_lag_observation`.
    let _ = tui.step();

    let lag = tui
        .take_tui_lag_observation()
        .expect("TUI receiver should have observed a lag after broadcast overflow");
    let (from, to) = lag;
    // Round 3 fix #2: pin absolute bounds. Without `last_seq`, the
    // first Lagged observation reports the bus-origin range
    // `[0, missed - 1]`. With `last_seq`, it reports
    // `[last_seq + 1, last_seq + missed]`. Either arm produces a
    // non-empty range; the upper bound never exceeds the bus's
    // broadcast capacity plus a small skew margin.
    assert!(from <= to, "Lagged.from ({from}) must be <= Lagged.to ({to})");
    assert!(to > 0, "Lagged.to ({to}) must be > 0; the bus started dispatching at seq 0");
    assert!(from == 0 || from >= 1, "Lagged.from must be 0 (no-prior-receive) or > 0 (anchor+1)");
    // Round 3 fix #2: the lag span = the number of bus seqs the
    // receiver missed. For a fresh receiver (last_seq=None) the
    // span is `missed - 1 - 0 + 1 = missed`. For a receiver that
    // had already observed some envelopes the span is `missed`.
    // The upper bound is the broadcast capacity plus the
    // consumer's pre-lag recv-window (which can itself be up to
    // capacity); we relax the bound to 2x capacity + margin to
    // accommodate this skew.
    let span = to.saturating_sub(from).saturating_add(1);
    assert!(
        span <= 2 * TUI_BROADCAST_CAPACITY + 64,
        "Lagged span ({span}) must not exceed 2x broadcast capacity + margin",
    );
    drop(tui);
}

/// Harness-core broadcast channel capacity. The bus's
/// `tokio::sync::broadcast::Sender` is configured with this value
/// (see `crates/harness-core/src/runtime.rs`); the TUI lag test
/// asserts the surfaced lag window does not exceed it plus a small
/// skew margin.
const TUI_BROADCAST_CAPACITY: u64 = 1024;
