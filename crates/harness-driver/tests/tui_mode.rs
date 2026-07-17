//! Acceptance tests for the TUI mode of `harness-driver`.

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
use harness_core::Harness;
use harness_core::Interactive;
use harness_core::Text;
use harness_core::event::AgentFinished;
use harness_core::event::TextDelta;
use harness_core::mailbox::Signal;
use harness_driver::Driver;
use harness_driver::DriverBuilder;
use harness_driver::LogDestination;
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

async fn wait_for_finished(harness: &Harness, timeout: Duration) -> bool {
    let mut rx = harness.subscribe();
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return false;
        }
        match tokio::time::timeout(remaining, rx.recv()).await {
            Ok(Ok(observed)) => {
                if observed.event.as_any().downcast_ref::<AgentFinished>().is_some() {
                    return true;
                }
            }
            _ => return false,
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn tui_mode_injects_key_into_panel() {
    let record: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let (event_log, observer) = Driver::new_event_log(LogDestination::Capture);
    let harness = Harness::builder().observer(observer).build();
    let harness_arc = Arc::new(harness);

    let mut driver = DriverBuilder::new(harness_arc, event_log)
        .with_tui(40, 5)
        .with_panel(Box::new(RecordingPanel::new(record.clone())))
        .build()
        .unwrap();

    driver.inject_key(KeyCode::Char('x')).unwrap();
    driver.step();

    let record = record.lock().unwrap();
    assert!(
        record.iter().any(|s| s.contains("input key x")),
        "expected RecordingPanel to receive `input key x`, got {record:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn tui_mode_render_returns_text_after_panel_writes() {
    let (event_log, observer) = Driver::new_event_log(LogDestination::Capture);
    let harness = Harness::builder().observer(observer).build();
    let harness_arc = Arc::new(harness);

    let mut driver = DriverBuilder::new(harness_arc, event_log)
        .with_tui(40, 5)
        .with_panel(Box::new(HelloPanel))
        .build()
        .unwrap();

    // First step draws the initial framebuffer; HelloPanel paints "hello".
    driver.step();

    let rendered = driver.render();
    assert!(
        rendered.contains("hello"),
        "expected rendered framebuffer to contain `hello`, got: {rendered:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn tui_mode_can_be_combined_with_harness_events() {
    let record: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let (event_log, observer) = Driver::new_event_log(LogDestination::Capture);
    let harness = Harness::builder().observer(observer).build();
    let harness_arc = Arc::new(harness);

    // Drive a scripted agent so we get a `TextDelta` broadcast. Using
    // `Interactive` (rather than `Chat`) lets `driver.send` deterministically
    // trigger the turn even after the driver has subscribed to the broadcast
    // bus; `Chat` would race against `execute().await` returning.
    let provider = ScriptedProvider::new(vec![ScriptStep::deltas("hi")]);
    let agent = Agent::new(provider, Arc::new(Interactive));
    let handle = harness_arc.spawn(agent).prompt("init").execute().await.unwrap();
    let root_id = handle.id;
    let address = handle.address();

    let mut driver = DriverBuilder::new(harness_arc.clone(), event_log)
        .with_tui(40, 5)
        .with_panel(Box::new(RecordingPanel::new(record.clone())))
        .build()
        .unwrap();

    driver.send(root_id, vec![Box::new(Text { text: "go".into() }) as Box<dyn Block>]).unwrap();

    // The `send` only enqueues a `Deliver` onto the driver's bridge task;
    // the agent needs to actually run a turn and broadcast a TextDelta, and
    // the driver needs to drain that event into the runtime. All of that is
    // async, so poll the recording panel until it sees the event or we hit
    // the deadline.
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
        driver.step();
    }

    let record_snapshot = record.lock().unwrap().clone();
    assert!(
        record_snapshot.iter().any(|s| s == "harness text_delta"),
        "expected RecordingPanel to receive a `text_delta` harness event, got {record_snapshot:?}"
    );

    // Tear down the agent so its inbox closes; the test harness keeps running
    // for any cleanup work the OS needs.
    address.send(Signal::Interrupt).await.ok();
    let _ = wait_for_finished(&harness_arc, Duration::from_secs(2)).await;

    // The framebuffer is initialized on the first step (dirty at start of
    // session) so the panel at least had a draw opportunity.
    let rendered = driver.render();
    assert!(!rendered.is_empty(), "rendered framebuffer must be non-empty");
    drop(handle);
}
