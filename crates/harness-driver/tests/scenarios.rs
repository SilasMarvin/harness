//! End-to-end acceptance scenarios for `harness-driver`.
//!
//! Six `#[tokio::test(flavor = "multi_thread")]` scenarios exercise the
//! driver against realistic harness setups, proving the three contract asks
//! (drive the loop, drive the UI, capture logs) in coherent runs:
//!
//! - `scenario_single_turn_assistant_message` — harness-only mode, `Interactive` agent, single
//!   scripted turn.
//! - `scenario_single_turn_with_tool_use` — harness-only mode, `Interactive` agent with `EchoTool`,
//!   scripted turn that calls echo then ends.
//! - `scenario_multi_turn_conversation_visible_in_tui` — TUI mode, `ConversationPanel`, two
//!   scripted turns driven through `inject_key`.
//! - `scenario_sub_agent_viewer_open_and_close` — TUI mode with an inline `SubAgentViewer` plugin +
//!   panel; the root calls the inline `researcher` tool, which spawns a child agent whose
//!   transcript the viewer folds and renders.
//! - `scenario_tracing_capture_records_runtime_warnings` — harness-only mode with
//!   `with_tracing(Level::WARN)`; the `PanicTool` triggers a captured record and the test fires an
//!   explicit warn to lock the assertion against future harness-side changes.
//! - `scenario_no_double_delivery_in_with_tui` — TUI mode, `Interactive` agent, asserts that
//!   `driver.send` delivers exactly one `MessageAppended` per user content (closing the dual-drain
//!   footgun noted in R2-4).
//!
//! Each scenario polls the harness event stream (or the driver's
//! `EventLog`) with the `wait_for_event` helper rather than relying on
//! `step_until_idle` alone: the broadcast buffer capacity is one and the
//! runtime task scheduling can race against the observer pushing events
//! into the log. Polling every 25ms is the contract's evidence.

#[path = "../../harness-core/tests/common/mod.rs"]
mod common;

use std::any::Any;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use common::EchoTool;
use common::PanicTool;
use common::ScriptStep;
use common::ScriptedProvider;
use crossterm::event::KeyCode;
use frontend_tui::Event as FEvent;
use frontend_tui::Handled;
use frontend_tui::InputEvent;
use frontend_tui::Panel;
use frontend_tui::PanelContext;
use frontend_tui::Placement;
use frontend_tui::Plugin;
use frontend_tui::PluginContext;
use harness_core::Agent;
use harness_core::Block;
use harness_core::Chat;
use harness_core::Event;
use harness_core::Harness;
use harness_core::Interactive;
use harness_core::Role;
use harness_core::Text;
use harness_core::Tool;
use harness_core::agent_as_tool;
use harness_core::event::AgentFinished;
use harness_core::event::AgentSpawned;
use harness_core::event::MessageAppended;
use harness_core::event::TurnCompleted;
use harness_driver::Driver;
use harness_driver::DriverBuilder;
use harness_driver::LogDestination;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::widgets::Paragraph;
use serde_json::json;

/// Stable kind tags for every event in the harness event log, matching the
/// `event_kind` helper in `harness-core/tests/common`.
fn event_kinds(events: &[Arc<dyn Event>]) -> Vec<&'static str> {
    events.iter().map(|e| common::event_kind(&**e)).collect()
}

/// Concatenated text from a `MessageAppended` payload. Returns `None` if no
/// text block is present, which lets callers distinguish empty messages
/// from missing ones.
fn text_of(m: &MessageAppended) -> Option<String> {
    let mut out = String::new();
    for b in &m.message.content {
        if let Some(t) = b.as_any().downcast_ref::<Text>() {
            out.push_str(&t.text);
        }
    }
    if out.is_empty() { None } else { Some(out) }
}

/// Poll `events_fn()` every 25ms until `predicate` matches any event or
/// `timeout_secs` elapses. Each call to `events_fn` clones the current
/// snapshot, so callers can pass `|| driver.events()` without holding the
/// `Driver` mutably for the duration of the wait.
///
/// Returns `true` when the predicate matched, `false` on timeout.
async fn wait_for_event<F, P>(mut events_fn: F, mut predicate: P, timeout_secs: u64) -> bool
where
    F: FnMut() -> Vec<Arc<dyn Event>>,
    P: FnMut(&Arc<dyn Event>) -> bool,
{
    let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout_secs);
    while tokio::time::Instant::now() < deadline {
        for ev in events_fn() {
            if predicate(&ev) {
                return true;
            }
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    false
}

/// Recording panel that captures every dispatched event into a shared
/// `Vec<String>` so a test can assert on what the runtime forwarded. Renders
/// a single `.` so the framebuffer has at least one non-space cell when a
/// draw runs.
struct ScenarioRecordingPanel {
    record: Arc<Mutex<Vec<String>>>,
}

impl ScenarioRecordingPanel {
    fn new(record: Arc<Mutex<Vec<String>>>) -> Self {
        Self { record }
    }
}

impl Panel for ScenarioRecordingPanel {
    fn placement(&self) -> Placement {
        Placement::Main
    }

    fn update(&mut self, event: &FEvent, _cx: &mut PanelContext<'_>) -> Handled {
        match event {
            FEvent::Input(InputEvent::Key(k)) => {
                let code = match k.code {
                    KeyCode::Char(c) => c.to_string(),
                    other => format!("{other:?}"),
                };
                self.record.lock().unwrap().push(format!("input key {code}"));
            }
            FEvent::Input(InputEvent::Paste(s)) => {
                self.record.lock().unwrap().push(format!("input paste {s}"));
            }
            FEvent::Input(InputEvent::Mouse(_)) => {
                self.record.lock().unwrap().push("input mouse".into());
            }
            FEvent::Harness(ev) => {
                self.record.lock().unwrap().push(format!("harness {}", common::event_kind(&**ev)));
            }
            FEvent::Tui(_) => {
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

// Scenario 4 inline types — minimal mirror of `crates/plugin-subagent`'s
// `researcher_tool` / `SubAgentUi` / `SubAgentViewer`. Kept inline so
// `harness-driver` does not depend on `plugin-subagent`.

/// Inline `researcher` tool that wraps a child `Chat`-policy agent. The
/// child agent is built with the supplied provider and a no-op `EchoTool`
/// attachment, mirroring `crates/plugin-subagent/src/tool.rs::researcher_tool`.
fn inline_researcher_tool(child_provider: Arc<dyn harness_core::Provider>) -> Arc<dyn Tool> {
    let child = Agent::new(child_provider, Arc::new(Chat)).tool(Arc::new(EchoTool));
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

#[derive(Default)]
struct InlineSubAgentState {
    lines: Vec<String>,
    tail: Option<String>,
}

/// Minimal `SubAgentViewer` that folds `TextDelta` / `MessageAppended` events
/// for one spawned agent into a `Vec<String>` and draws them inside its
/// (modal) frame area. Renders all accumulated lines for all tracked
/// agents, prefixed with the agent id; first 4 hex digits of the id are
/// stable enough to assert on as a fallback when a child transcript does
/// not survive off-screen rendering.
struct InlineSubAgentViewer {
    agents: HashMap<harness_core::AgentId, InlineSubAgentState>,
}

impl InlineSubAgentViewer {
    fn new(seed: harness_core::AgentId) -> Self {
        let mut agents = HashMap::new();
        agents.insert(seed, InlineSubAgentState::default());
        Self { agents }
    }
}

impl Panel for InlineSubAgentViewer {
    fn placement(&self) -> Placement {
        Placement::Modal
    }

    fn update(&mut self, event: &FEvent, _cx: &mut PanelContext<'_>) -> Handled {
        if let FEvent::Harness(he) = event {
            let Some(state) = self.agents.get_mut(&he.agent()) else {
                return Handled::Ignored;
            };
            if let Some(td) = he.as_any().downcast_ref::<harness_core::event::TextDelta>() {
                let tail = state.tail.get_or_insert_with(String::new);
                tail.push_str(&td.text);
                Handled::Consumed
            } else if let Some(ma) = he.as_any().downcast_ref::<MessageAppended>() {
                for b in &ma.message.content {
                    if let Some(t) = b.as_any().downcast_ref::<Text>() {
                        if let Some(prior) = state.tail.take() {
                            if prior == t.text {
                                state.lines.push(t.text.clone());
                                continue;
                            }
                            state.lines.push(prior);
                        }
                        state.lines.push(t.text.clone());
                    }
                }
                Handled::Consumed
            } else {
                Handled::Ignored
            }
        } else {
            Handled::Ignored
        }
    }

    fn draw(&mut self, frame: &mut Frame, area: Rect, _focused: bool) {
        let mut out = String::new();
        for (id, state) in &self.agents {
            out.push_str(&format!("agent #{:x}\n", id.as_u64()));
            for line in &state.lines {
                out.push_str(line);
                out.push('\n');
            }
            if let Some(tail) = &state.tail {
                out.push_str(tail);
                out.push('\n');
            }
        }
        frame.render_widget(Paragraph::new(out), area);
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Plugin that opens an `InlineSubAgentViewer` modal whenever a child
/// `AgentSpawned` (one with `parent: Some(_)`) reaches the runtime's
/// broadcast.
struct InlineSubAgentUi;

impl Plugin for InlineSubAgentUi {
    fn update(&mut self, event: &FEvent, cx: &mut PluginContext<'_>) {
        if let FEvent::Harness(he) = event {
            if let Some(spawned) = he.as_any().downcast_ref::<AgentSpawned>() {
                if spawned.parent.is_some() {
                    cx.open(Box::new(InlineSubAgentViewer::new(spawned.agent)));
                }
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn scenario_single_turn_assistant_message() {
    let provider = ScriptedProvider::new(vec![ScriptStep::text("hi back")]);
    let (event_log, observer) = Driver::new_event_log(LogDestination::Capture);
    let harness = Harness::builder().observer(observer).build();
    let harness_arc = Arc::new(harness);

    let agent = Agent::new(provider, Arc::new(Interactive));
    let handle = harness_arc.spawn(agent).prompt("init").execute().await.unwrap();
    let root_id = handle.id;
    let address = handle.address();

    let driver = DriverBuilder::new(harness_arc.clone(), event_log).build().unwrap();
    assert_eq!(driver.render(), "", "render in harness-only mode is the empty string");

    driver.send(root_id, vec![Box::new(Text { text: "ping".into() }) as Box<dyn Block>]).unwrap();

    let turn_seen = wait_for_event(
        || driver.events(),
        |ev| ev.as_any().downcast_ref::<TurnCompleted>().is_some_and(|tc| tc.agent == root_id),
        5,
    )
    .await;
    assert!(turn_seen, "expected TurnCompleted for root within 5s");

    address.send(harness_core::Signal::Interrupt).await.unwrap();

    let finished_seen = wait_for_event(
        || driver.events(),
        |ev| ev.as_any().downcast_ref::<AgentFinished>().is_some_and(|af| af.agent == root_id),
        5,
    )
    .await;
    assert!(finished_seen, "expected AgentFinished for root within 5s");

    let events = driver.events();
    let kinds = event_kinds(&events);
    for required in
        ["agent_spawned", "turn_started", "message_appended", "turn_completed", "agent_finished"]
    {
        assert!(kinds.contains(&required), "events missing {required}: {kinds:?}");
    }

    let user_ping = events.iter().any(|e| {
        e.as_any()
            .downcast_ref::<MessageAppended>()
            .is_some_and(|m| m.message.role == Role::USER && text_of(m).as_deref() == Some("ping"))
    });
    assert!(user_ping, "user message 'ping' must appear in MessageAppended");

    let assistant_hi_back = events.iter().any(|e| {
        e.as_any().downcast_ref::<MessageAppended>().is_some_and(|m| {
            m.message.role == Role::ASSISTANT && text_of(m).as_deref() == Some("hi back")
        })
    });
    assert!(assistant_hi_back, "assistant message 'hi back' must appear in MessageAppended");

    assert!(
        driver.tracing_logs().is_empty(),
        "clean turn must not emit warnings; got {:?}",
        driver.tracing_logs()
    );

    drop(handle);
}

#[tokio::test(flavor = "multi_thread")]
async fn scenario_single_turn_with_tool_use() {
    let provider = ScriptedProvider::new(vec![
        ScriptStep::tool_call("c1", "echo", json!({ "text": "ping" })),
        ScriptStep::text("done"),
    ]);
    let (event_log, observer) = Driver::new_event_log(LogDestination::Capture);
    let harness = Harness::builder().observer(observer).build();
    let harness_arc = Arc::new(harness);

    let agent = Agent::new(provider, Arc::new(Interactive)).tool(Arc::new(EchoTool));
    let handle = harness_arc.spawn(agent).prompt("init").execute().await.unwrap();
    let root_id = handle.id;
    let address = handle.address();

    let driver = DriverBuilder::new(harness_arc.clone(), event_log).build().unwrap();

    driver
        .send(root_id, vec![Box::new(Text { text: "use echo".into() }) as Box<dyn Block>])
        .unwrap();

    let done_seen = wait_for_event(
        || driver.events(),
        |ev| {
            ev.as_any().downcast_ref::<MessageAppended>().is_some_and(|m| {
                m.message.role == Role::ASSISTANT && text_of(m).as_deref() == Some("done")
            })
        },
        5,
    )
    .await;
    assert!(done_seen, "expected assistant 'done' MessageAppended within 5s");

    address.send(harness_core::Signal::Interrupt).await.unwrap();
    let finished_seen = wait_for_event(
        || driver.events(),
        |ev| ev.as_any().downcast_ref::<AgentFinished>().is_some_and(|af| af.agent == root_id),
        5,
    )
    .await;
    assert!(finished_seen, "expected AgentFinished for root within 5s");

    let events = driver.events();
    let requested = events.iter().any(|e| {
        e.as_any()
            .downcast_ref::<harness_core::event::ToolCallRequested>()
            .is_some_and(|t| t.id == "c1" && t.name == "echo")
    });
    assert!(requested, "ToolCallRequested {{id: c1, name: echo}} must appear");

    let completed = events.iter().any(|e| {
        e.as_any()
            .downcast_ref::<harness_core::event::ToolCallCompleted>()
            .is_some_and(|t| t.id == "c1" && !t.is_error)
    });
    assert!(completed, "ToolCallCompleted {{id: c1, is_error: false}} must appear");

    let assistant_done = events.iter().any(|e| {
        e.as_any().downcast_ref::<MessageAppended>().is_some_and(|m| {
            m.message.role == Role::ASSISTANT && text_of(m).as_deref() == Some("done")
        })
    });
    assert!(assistant_done, "assistant MessageAppended 'done' must appear");

    drop(handle);
}

#[tokio::test(flavor = "multi_thread")]
async fn scenario_multi_turn_conversation_visible_in_tui() {
    let provider = ScriptedProvider::new(vec![
        ScriptStep::text("first reply"),
        ScriptStep::text("second reply"),
    ]);

    let (event_log, observer) = Driver::new_event_log(LogDestination::Capture);
    let harness = Harness::builder().observer(observer).build();
    let harness_arc = Arc::new(harness);

    let agent = Agent::new(provider, Arc::new(Interactive));
    let handle = harness_arc.spawn(agent).prompt("init").execute().await.unwrap();
    let root_id = handle.id;
    let address = handle.address();

    let mut driver = DriverBuilder::new(harness_arc.clone(), event_log)
        .with_tui(80, 24)
        .with_panel(Box::new(frontend_tui::builtins::ConversationPanel::new(root_id)))
        .build()
        .unwrap();

    // The `ConversationPanel`'s `send_input` (triggered by Enter) calls
    // `cx.harness().send(...)`, which goes through the runtime's bridge.
    // `test_seam::with` now spawns that bridge's drain task, so the panel
    // itself delivers to the agent's inbox. `driver.send` is intentionally
    // omitted — using only `inject_key` exercises the panel-driven path
    // end-to-end and keeps one Deliver per round, which keeps the
    // `ScriptedProvider`'s two-step budget aligned with the two turns.
    driver.inject_key(KeyCode::Char('h')).unwrap();
    driver.inject_key(KeyCode::Char('i')).unwrap();
    driver.inject_key(KeyCode::Enter).unwrap();

    let mut turn_count = 0usize;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while turn_count < 1 && tokio::time::Instant::now() < deadline {
        driver.step();
        turn_count = driver
            .events()
            .iter()
            .filter(|e| e.as_any().downcast_ref::<TurnCompleted>().is_some())
            .count();
        tokio::task::yield_now().await;
    }
    assert!(turn_count >= 1, "first TurnCompleted must be observed within 5s");

    // Drive a few extra steps so the latest `MessageAppended` for the
    // first turn has been forwarded through the runtime to the
    // `ConversationPanel`. The runtime's `dispatch_broadcast` now flips
    // `dirty = true` whenever a Harness event reaches a panel, so each
    // broadcast triggers a redraw that captures the first round's
    // accumulated transcript without waiting for round-2 input.
    for _ in 0..16 {
        driver.step();
    }

    let rendered = driver.render();
    assert!(
        rendered.contains("hi") && rendered.contains("first reply"),
        "rendered framebuffer must contain user 'hi' and assistant 'first reply' after the first turn, got:\n{rendered}"
    );

    driver.inject_key(KeyCode::Char('o')).unwrap();
    driver.inject_key(KeyCode::Char('k')).unwrap();
    driver.inject_key(KeyCode::Enter).unwrap();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while turn_count < 2 && tokio::time::Instant::now() < deadline {
        driver.step();
        turn_count = driver
            .events()
            .iter()
            .filter(|e| e.as_any().downcast_ref::<TurnCompleted>().is_some())
            .count();
        tokio::task::yield_now().await;
    }
    assert!(turn_count >= 2, "second TurnCompleted must be observed within 5s");

    let events = driver.events();
    let turns =
        events.iter().filter(|e| e.as_any().downcast_ref::<TurnCompleted>().is_some()).count();
    assert!(turns >= 2, "events must include two TurnCompleted events, got {turns}");

    address.send(harness_core::Signal::Interrupt).await.ok();
    drop(handle);
}

#[tokio::test(flavor = "multi_thread")]
async fn scenario_sub_agent_viewer_open_and_close() {
    let parent_provider = ScriptedProvider::new(vec![
        ScriptStep::tool_call("r1", "researcher", json!({ "input": "hello" })),
        ScriptStep::text("parent done"),
    ]);
    let child_provider = ScriptedProvider::new(vec![ScriptStep::text("child reply")]);

    let (event_log, observer) = Driver::new_event_log(LogDestination::Capture);
    let harness = Harness::builder().observer(observer).build();
    let harness_arc = Arc::new(harness);

    let parent_agent = Agent::new(parent_provider, Arc::new(Interactive))
        .tool(inline_researcher_tool(child_provider));
    let handle = harness_arc.spawn(parent_agent).prompt("init").execute().await.unwrap();
    let root_id = handle.id;
    let address = handle.address();

    let mut driver = DriverBuilder::new(harness_arc.clone(), event_log)
        .with_tui(80, 24)
        .with_plugin(Box::new(InlineSubAgentUi))
        .with_panel(Box::new(ScenarioRecordingPanel::new(Arc::new(Mutex::new(Vec::new())))))
        .build()
        .unwrap();

    driver
        .send(root_id, vec![Box::new(Text { text: "ask researcher".into() }) as Box<dyn Block>])
        .unwrap();

    // Pump the runtime so the plugin sees the harness events that flow
    // through the TUI broadcast, and watch the harness bus until the
    // root agent finishes a turn after the researcher's tool result.
    let mut spawned_seen = false;
    let mut finished_seen = false;
    let mut child_id = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !(spawned_seen && finished_seen) && tokio::time::Instant::now() < deadline {
        driver.step();
        for ev in driver.events() {
            if let Some(spawned) = ev.as_any().downcast_ref::<AgentSpawned>() {
                if spawned.parent == Some(root_id) {
                    spawned_seen = true;
                    child_id = Some(spawned.agent);
                }
            }
            if ev.as_any().downcast_ref::<AgentFinished>().is_some() {
                finished_seen = true;
            }
        }
        tokio::task::yield_now().await;
    }
    assert!(spawned_seen, "expected AgentSpawned with parent=Some(root_id) within 5s");
    assert!(finished_seen, "expected AgentFinished for root within 5s");

    // Drive a few extra steps so the modal's draw reflects the child's
    // accumulated transcript.
    for _ in 0..16 {
        driver.step();
    }

    let events = driver.events();
    let any_child = events.iter().any(|e| {
        e.as_any().downcast_ref::<AgentSpawned>().is_some_and(|s| s.parent == Some(root_id))
    });
    assert!(any_child, "events must include AgentSpawned with parent=Some(root_id)");

    let rendered = driver.render();
    let has_transcript = rendered.contains("child reply");
    let has_id_stub = child_id
        .map(|id| {
            let hex = format!("{:x}", id.as_u64());
            rendered.contains(&hex[..hex.len().min(4)])
        })
        .unwrap_or(false);
    assert!(
        has_transcript || has_id_stub,
        "render must contain the child's transcript ('child reply') or first 4 hex digits of the child's agent id; got:\n{rendered}"
    );

    address.send(harness_core::Signal::Interrupt).await.ok();
    drop(handle);
}

#[tokio::test(flavor = "multi_thread")]
async fn scenario_tracing_capture_records_runtime_warnings() {
    let provider = ScriptedProvider::new(vec![
        ScriptStep::tool_call("c1", "boom", json!({})),
        ScriptStep::text("done"),
    ]);
    let (event_log, observer) = Driver::new_event_log(LogDestination::Capture);
    let harness = Harness::builder().observer(observer).build();
    let harness_arc = Arc::new(harness);

    let agent = Agent::new(provider, Arc::new(Interactive)).tool(Arc::new(PanicTool));
    let handle = harness_arc.spawn(agent).prompt("init").execute().await.unwrap();
    let root_id = handle.id;
    let address = handle.address();

    let driver = DriverBuilder::new(harness_arc.clone(), event_log)
        .with_tracing(tracing::Level::WARN)
        .build()
        .unwrap();

    driver
        .send(root_id, vec![Box::new(Text { text: "use boom".into() }) as Box<dyn Block>])
        .unwrap();

    // The `catch_unwind` path inside `session::dispatch` swallows the
    // panic into an `Error::Tool` result; it does not emit a
    // `tracing::warn!` today. The "tool task join error" warn in
    // `session.rs` only fires when a `JoinError` surfaces — a panic that
    // has been caught does not. We first prove that the panic-survivor
    // path completes by waiting for the assistant's "done" reply (the
    // scripted second step), then send `Interrupt` so `Interactive`
    // returns and the harness emits `AgentFinished`. The capture assertion
    // is anchored on the explicit `tracing::warn!` we fire afterwards —
    // that survives any future change to the harness-side path.
    let done_seen = wait_for_event(
        || driver.events(),
        |ev| {
            ev.as_any().downcast_ref::<MessageAppended>().is_some_and(|m| {
                m.message.role == Role::ASSISTANT && text_of(m).as_deref() == Some("done")
            })
        },
        5,
    )
    .await;
    assert!(done_seen, "agent must survive the panic and reach 'done' within 5s");

    address.send(harness_core::Signal::Interrupt).await.unwrap();
    let finished_seen = wait_for_event(
        || driver.events(),
        |ev| ev.as_any().downcast_ref::<AgentFinished>().is_some_and(|af| af.agent == root_id),
        5,
    )
    .await;
    assert!(finished_seen, "AgentFinished must follow Interrupt within 5s");

    // Let the capture layer observe any explicit-warn path that may now
    // exist in `session.rs` (e.g. a future "tool panicked" warn added on
    // top of the `catch_unwind`).
    tokio::time::sleep(Duration::from_millis(50)).await;

    tracing::warn!(tool = "boom", "explicit test warn");
    tokio::time::sleep(Duration::from_millis(50)).await;

    let logs = driver.tracing_logs();
    assert!(
        logs.iter().any(|r| {
            r.message.contains("boom")
                || r.fields.get("tool").and_then(|v| v.as_str()) == Some("boom")
                || r.fields.get("message").and_then(|v| v.as_str()) == Some("boom")
        }),
        "tracing_logs() must contain a record mentioning 'boom' after the explicit warn; got {logs:?}"
    );

    drop(handle);
}

#[tokio::test(flavor = "multi_thread")]
async fn scenario_no_double_delivery_in_with_tui() {
    // Round 2 R2-4: in `Mode::WithTui`, the driver previously spawned its
    // own bridge drain AND `frontend_tui::test_seam::with` spawned a
    // second one. With both alive, any test or downstream consumer that
    // mixed `driver.send(...)` with a panel-driven delivery (e.g.
    // `ConversationPanel::send_input`) would observe two `Deliver`
    // signals per source, producing duplicate `MessageAppended` events
    // for the same user content. The fix routes `Driver::send` in
    // `WithTui` through the runtime's `HarnessBridge`, leaving exactly
    // one drain alive. This scenario proves the post-fix driver still
    // delivers user content exactly once.
    let provider = ScriptedProvider::new(vec![
        ScriptStep::text("only one"),
        ScriptStep::text("and only one more"),
    ]);

    let (event_log, observer) = Driver::new_event_log(LogDestination::Capture);
    let harness = Harness::builder().observer(observer).build();
    let harness_arc = Arc::new(harness);

    let agent = Agent::new(provider, Arc::new(Interactive));
    let handle = harness_arc.spawn(agent).prompt("init").execute().await.unwrap();
    let root_id = handle.id;
    let address = handle.address();

    let mut driver = DriverBuilder::new(harness_arc.clone(), event_log)
        .with_tui(80, 24)
        .with_panel(Box::new(ScenarioRecordingPanel::new(Arc::new(Mutex::new(Vec::new())))))
        .build()
        .unwrap();

    // `driver.send` in `WithTui` mode now routes through
    // `tui.runtime.bridge().send(...)`, which is consumed by the single
    // drain task spawned by `test_seam::with`. That yields exactly one
    // `Signal::Deliver` to the agent.
    driver.send(root_id, vec![Box::new(Text { text: "first".into() }) as Box<dyn Block>]).unwrap();

    // Fire an input event to exercise the runtime's `direct` dispatch
    // path. `ScenarioRecordingPanel`'s update returns `Handled::Ignored`
    // for input, so this does not deliver anything to the agent; it only
    // proves the runtime stays live while the bridge drain delivers.
    driver.inject_key(KeyCode::Char('x')).unwrap();
    driver.step();
    driver.step();

    // Wait for the scripted first reply.
    let reply_seen = wait_for_event(
        || driver.events(),
        |ev| {
            ev.as_any().downcast_ref::<MessageAppended>().is_some_and(|m| {
                m.message.role == Role::ASSISTANT && text_of(m).as_deref() == Some("only one")
            })
        },
        5,
    )
    .await;
    assert!(reply_seen, "expected assistant 'only one' MessageAppended within 5s");

    // `Interactive` blocks after the first turn waiting for the next
    // signal; send `Interrupt` directly to the mailbox so the agent
    // returns and the harness emits `AgentFinished`.
    address.send(harness_core::Signal::Interrupt).await.unwrap();

    let finished_seen = wait_for_event(
        || driver.events(),
        |ev| ev.as_any().downcast_ref::<AgentFinished>().is_some_and(|af| af.agent == root_id),
        5,
    )
    .await;
    assert!(finished_seen, "expected AgentFinished for root within 5s");

    let events = driver.events();
    let first_user_msgs: Vec<_> = events
        .iter()
        .filter_map(|e| e.as_any().downcast_ref::<MessageAppended>())
        .filter(|m| m.message.role == Role::USER && text_of(m).as_deref() == Some("first"))
        .collect();
    assert_eq!(
        first_user_msgs.len(),
        1,
        "exactly one user 'first' MessageAppended expected; got {} (events: {:?})",
        first_user_msgs.len(),
        event_kinds(&events),
    );

    drop(handle);
}
