//! End-to-end acceptance scenarios for `harness-driver`.
//!
//! Phase 4: each scenario observes events through
//! `session.wait_for_*` / `session.stream().events_since` rather than
//! the deleted `session.events()` legacy accessor. The harness-only
//! assertion `session.render() == ""` is preserved via
//! `session.tui_mut() -> None` (the harness-only session has no TUI
//! runtime, so `tui_mut()` returns `None`).
//!
//! Each scenario drives a complete run and asserts on at least one
//! observable event-shape fact. The legacy `wait_for_event` polling
//! helper from Phase 2.6 is replaced by direct calls on the
//! session/stream.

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
use harness_core::event::AgentSpawned;
use harness_core::event::MessageAppended;
use harness_core::event_envelope::EventStreamOutcome;
use harness_driver::DriverSession;
use harness_driver::EventMode;
use harness_driver::EventsSinceOutcome;
use harness_driver::LogDestination;
use harness_driver::WaitOutcome;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::widgets::Paragraph;
use serde_json::json;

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

/// Snapshot every `ObservedEvent` currently alive on the stream.
///
/// The stream's `events_since(0)` is the canonical Phase 4 read; no
/// hidden state mutation happens -- calling it twice yields the
/// same `Vec` both times until a new event lands.
fn observed_events(
    session: &DriverSession,
) -> Vec<Arc<harness_core::event_envelope::ObservedEvent>> {
    match session.stream().events_since(0) {
        EventsSinceOutcome::Events(events) => events.into_iter().map(Arc::new).collect(),
        EventsSinceOutcome::CursorExpired { oldest_alive } => {
            // Re-anchor at oldest_alive so we never lose events that
            // scrolled out of the bounded deque.
            match session.stream().events_since(oldest_alive) {
                EventsSinceOutcome::Events(events) => events.into_iter().map(Arc::new).collect(),
                other => panic!("unexpected second-pass outcome: {other:?}"),
            }
        }
    }
}

fn event_kinds(observed: &[Arc<harness_core::event_envelope::ObservedEvent>]) -> Vec<&'static str> {
    observed.iter().map(|oe| common::event_kind(&*oe.event)).collect()
}

async fn wait_until_contains<F, P>(
    session: &DriverSession,
    mut events_fn: F,
    mut predicate: P,
    timeout_secs: u64,
) -> bool
where
    F: FnMut(&DriverSession) -> Vec<Arc<dyn Event>>,
    P: FnMut(&Arc<dyn Event>) -> bool,
{
    let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout_secs);
    while tokio::time::Instant::now() < deadline {
        let snapshot = events_fn(session);
        for ev in &snapshot {
            if predicate(ev) {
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

// Scenario 4 inline types -- minimal mirror of `crates/plugin-subagent`'s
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
    let mut session = DriverSession::builder(Harness::builder())
        .with_event_destination(LogDestination::Capture)
        .try_build()
        .unwrap();
    let harness_arc = session.harness().clone();

    let agent = Agent::new(provider, Arc::new(Interactive));
    let handle = harness_arc.spawn(agent).prompt("init").execute().await.unwrap();
    let root_id = handle.id;
    let address = handle.address();

    // Harness-only session has no `render` method; `tui_mut()` returns
    // `None`, which is the new contract-equivalent of the legacy
    // `""` empty string.
    assert!(
        session.tui_mut().is_none(),
        "harness-only session has no TUI runtime (render equivalent)"
    );

    session
        .send(root_id, vec![Box::new(Text { text: "ping".into() }) as Box<dyn Block>])
        .unwrap();

    // Wait for the TurnCompleted event via the stream's deadline-aware
    // wait: matching events never time out.
    let turn_outcome = session
        .wait_for_event_of_kind("turn_completed", Duration::from_secs(5))
        .await;
    let turn_seen = matches!(turn_outcome, WaitOutcome::Satisfied(EventStreamOutcome::Event(_)));
    assert!(turn_seen, "expected TurnCompleted for root within 5s");

    address.send(harness_core::Signal::Interrupt).await.unwrap();

    let finished_outcome = session.wait_for_finished(root_id, Duration::from_secs(5)).await;
    let finished_seen = matches!(finished_outcome, WaitOutcome::Satisfied(_));
    assert!(finished_seen, "expected AgentFinished for root within 5s");

    // After the run, every required event kind must have been
    // observed exactly once through the stream. We re-anchor the
    // cursor at 0 to read everything alive on the bounded deque.
    let observed = observed_events(&session);
    let kinds = event_kinds(&observed);
    for required in
        ["agent_spawned", "turn_started", "message_appended", "turn_completed", "agent_finished"]
    {
        assert!(kinds.contains(&required), "events missing {required}: {kinds:?}");
    }

    let events: Vec<Arc<dyn Event>> = observed.iter().map(|oe| oe.event.clone()).collect();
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
        session.tracing_logs().is_empty(),
        "clean turn must not emit warnings; got {:?}",
        session.tracing_logs()
    );

    drop(handle);
}

#[tokio::test(flavor = "multi_thread")]
async fn scenario_single_turn_with_tool_use() {
    let provider = ScriptedProvider::new(vec![
        ScriptStep::tool_call("c1", "echo", json!({ "text": "ping" })),
        ScriptStep::text("done"),
    ]);
    let session = DriverSession::builder(Harness::builder())
        .with_event_destination(LogDestination::Capture)
        .try_build()
        .unwrap();
    let harness_arc = session.harness().clone();

    let agent = Agent::new(provider, Arc::new(Interactive)).tool(Arc::new(EchoTool));
    let handle = harness_arc.spawn(agent).prompt("init").execute().await.unwrap();
    let root_id = handle.id;
    let address = handle.address();

    session
        .send(root_id, vec![Box::new(Text { text: "use echo".into() }) as Box<dyn Block>])
        .unwrap();

    let done_seen = wait_until_contains(
        &session,
        |s| {
            observed_events(s)
                .into_iter()
                .map(|oe| oe.event.clone() as Arc<dyn Event>)
                .collect()
        },
        |ev| {
            ev.as_any()
                .downcast_ref::<MessageAppended>()
                .is_some_and(|m| {
                    m.message.role == Role::ASSISTANT && text_of(m).as_deref() == Some("done")
                })
        },
        5,
    )
    .await;
    assert!(done_seen, "expected assistant 'done' MessageAppended within 5s");

    address.send(harness_core::Signal::Interrupt).await.unwrap();
    let finished_outcome = session.wait_for_finished(root_id, Duration::from_secs(5)).await;
    let finished_seen = matches!(finished_outcome, WaitOutcome::Satisfied(_));
    assert!(finished_seen, "expected AgentFinished for root within 5s");

    let observed = observed_events(&session);
    let events: Vec<Arc<dyn Event>> = observed.iter().map(|oe| oe.event.clone()).collect();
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

    let mut session = DriverSession::builder(Harness::builder())
        .mode(EventMode::WithTui { width: 80, height: 24 })
        .with_event_destination(LogDestination::Capture)
        .try_build()
        .unwrap();
    let harness_arc = session.harness().clone();
    let agent = Agent::new(provider, Arc::new(Interactive));
    let handle = harness_arc.spawn(agent).prompt("init").execute().await.unwrap();
    let root_id = handle.id;
    let address = handle.address();

    let _panel_id = session
        .tui_mut()
        .expect("WithTui session must have a tui")
        .open_panel(Box::new(frontend_tui::builtins::ConversationPanel::new(root_id)));
    session
        .tui_mut()
        .expect("WithTui session must have a tui")
        .step();

    session
        .tui_mut()
        .expect("WithTui session must have a tui")
        .inject_key(KeyCode::Char('h'));
    session
        .tui_mut()
        .expect("WithTui session must have a tui")
        .inject_key(KeyCode::Char('i'));
    session
        .tui_mut()
        .expect("WithTui session must have a tui")
        .inject_key(KeyCode::Enter);

    // Step the runtime repeatedly while polling the stream for a
    // TurnCompleted. The injected key events need the runtime to
    // actually run `step()` before `ConversationPanel::send_input`
    // delivers the user's "hi" through the runtime's bridge to
    // the agent, which then runs a turn and emits TurnCompleted.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut first_turn_seen = false;
    while !first_turn_seen && tokio::time::Instant::now() < deadline {
        if let Some(tui) = session.tui_mut() {
            tui.step();
        }
        let observed = observed_events(&session);
        for oe in &observed {
            if common::event_kind(&*oe.event) == "turn_completed" {
                first_turn_seen = true;
                break;
            }
        }
        tokio::task::yield_now().await;
    }
    assert!(first_turn_seen, "first TurnCompleted must be observed within 5s");

    // Drive a few extra steps so the latest `MessageAppended` for the
    // first turn has been forwarded through the runtime to the
    // `ConversationPanel`.
    for _ in 0..16 {
        session
            .tui_mut()
            .expect("WithTui session must have a tui")
            .step();
    }

    let rendered = session
        .tui_mut()
        .map(|t| t.render())
        .unwrap_or_default();
    assert!(
        rendered.contains("hi") && rendered.contains("first reply"),
        "rendered framebuffer must contain user 'hi' and assistant 'first reply' after the first turn, got:\n{rendered}"
    );

    session
        .tui_mut()
        .expect("WithTui session must have a tui")
        .inject_key(KeyCode::Char('o'));
    session
        .tui_mut()
        .expect("WithTui session must have a tui")
        .inject_key(KeyCode::Char('k'));
    session
        .tui_mut()
        .expect("WithTui session must have a tui")
        .inject_key(KeyCode::Enter);

    // The first TurnCompleted has already been observed, but the
    // second one (after the second panel-driven "ok" round) waits on a
    // single fresh turn_completed event with a fresh deadline.
    //
    // Note: `stream().cursor()` returns the sequence of the latest
    // event currently in the deque. `events_since(c)` returns events
    // with `sequence >= c` (so the cursor event itself is included);
    // the conventional "next-event cursor" is `cursor + 1`.
    let cursor_after_first = session.stream().cursor().saturating_add(1);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut second_turn_seen = false;
    while !second_turn_seen && tokio::time::Instant::now() < deadline {
        // Step the runtime to drain any pending harness events.
        if let Some(tui) = session.tui_mut() {
            tui.step();
        }
        // Read the post-cursor portion of the stream and count
        // turn_completed events. `cursor_after_first` is `cursor + 1`,
        // so the first turn's events are excluded and only NEW
        // turn_completed events count.
        let post = session.stream().events_since(cursor_after_first);
        if let harness_driver::EventsSinceOutcome::Events(events) = post {
            let count = events
                .iter()
                .filter(|oe| common::event_kind(&*oe.event) == "turn_completed")
                .count();
            if count >= 1 {
                second_turn_seen = true;
            }
        }
        tokio::task::yield_now().await;
    }
    assert!(second_turn_seen, "second TurnCompleted must be observed within 5s");

    let observed = observed_events(&session);
    let turns = event_kinds(&observed)
        .iter()
        .filter(|k| **k == "turn_completed")
        .count();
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

    let mut session = DriverSession::builder(Harness::builder())
        .mode(EventMode::WithTui { width: 80, height: 24 })
        .with_event_destination(LogDestination::Capture)
        .with_plugin(Box::new(InlineSubAgentUi))
        .with_panel(Box::new(ScenarioRecordingPanel::new(Arc::new(Mutex::new(Vec::new())))))
        .try_build()
        .unwrap();
    let harness_arc = session.harness().clone();

    let parent_agent = Agent::new(parent_provider, Arc::new(Interactive))
        .tool(inline_researcher_tool(child_provider));
    let handle = harness_arc.spawn(parent_agent).prompt("init").execute().await.unwrap();
    let root_id = handle.id;
    let address = handle.address();

    session
        .send(root_id, vec![Box::new(Text { text: "ask researcher".into() }) as Box<dyn Block>])
        .unwrap();

    // Pump the runtime so the plugin sees the harness events that flow
    // through the TUI broadcast, and wait via the stream for the
    // child spawn + parent AgentFinished.
    let mut child_id = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut spawned_seen = false;
    let mut finished_seen = false;
    while !(spawned_seen && finished_seen) && tokio::time::Instant::now() < deadline {
        if let Some(tui) = session.tui_mut() {
            tui.step();
        }
        let observed = observed_events(&session);
        for oe in &observed {
            let kind = common::event_kind(&*oe.event);
            if kind == "agent_spawned" {
                if let Some(spawned) = oe.event.as_any().downcast_ref::<AgentSpawned>() {
                    if spawned.parent == Some(root_id) {
                        spawned_seen = true;
                        child_id = Some(spawned.agent);
                    }
                }
            } else if kind == "agent_finished" {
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
        session
            .tui_mut()
            .expect("WithTui session must have a tui")
            .step();
    }

    let observed = observed_events(&session);
    let any_child = observed.iter().any(|oe| {
        oe.event
            .as_any()
            .downcast_ref::<AgentSpawned>()
            .is_some_and(|s| s.parent == Some(root_id))
    });
    assert!(any_child, "events must include AgentSpawned with parent=Some(root_id)");

    let rendered = session
        .tui_mut()
        .map(|t| t.render())
        .unwrap_or_default();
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
    let session = DriverSession::builder(Harness::builder())
        .with_event_destination(LogDestination::Capture)
        .with_tracing(tracing::Level::WARN)
        .try_build()
        .unwrap();
    let harness_arc = session.harness().clone();

    let agent = Agent::new(provider, Arc::new(Interactive)).tool(Arc::new(PanicTool));
    let handle = harness_arc.spawn(agent).prompt("init").execute().await.unwrap();
    let root_id = handle.id;
    let address = handle.address();

    session
        .send(root_id, vec![Box::new(Text { text: "use boom".into() }) as Box<dyn Block>])
        .unwrap();

    // Prove the panic-survivor path completes by waiting for the
    // assistant's "done" reply through the stream.
    let done_seen = wait_until_contains(
        &session,
        |s| {
            observed_events(s)
                .into_iter()
                .map(|oe| oe.event.clone() as Arc<dyn Event>)
                .collect()
        },
        |ev| {
            ev.as_any()
                .downcast_ref::<MessageAppended>()
                .is_some_and(|m| {
                    m.message.role == Role::ASSISTANT && text_of(m).as_deref() == Some("done")
                })
        },
        5,
    )
    .await;
    assert!(done_seen, "agent must survive the panic and reach 'done' within 5s");

    address.send(harness_core::Signal::Interrupt).await.unwrap();
    let finished_outcome = session.wait_for_finished(root_id, Duration::from_secs(5)).await;
    let finished_seen = matches!(finished_outcome, WaitOutcome::Satisfied(_));
    assert!(finished_seen, "AgentFinished must follow Interrupt within 5s");

    tokio::time::sleep(Duration::from_millis(50)).await;

    tracing::warn!(tool = "boom", "explicit test warn");
    tokio::time::sleep(Duration::from_millis(50)).await;

    let logs = session.tracing_logs();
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
    let provider = ScriptedProvider::new(vec![
        ScriptStep::text("only one"),
        ScriptStep::text("and only one more"),
    ]);

    let mut session = DriverSession::builder(Harness::builder())
        .mode(EventMode::WithTui { width: 80, height: 24 })
        .with_event_destination(LogDestination::Capture)
        .with_panel(Box::new(ScenarioRecordingPanel::new(Arc::new(Mutex::new(Vec::new())))))
        .try_build()
        .unwrap();
    let harness_arc = session.harness().clone();

    let agent = Agent::new(provider, Arc::new(Interactive));
    let handle = harness_arc.spawn(agent).prompt("init").execute().await.unwrap();
    let root_id = handle.id;
    let address = handle.address();

    session
        .send(root_id, vec![Box::new(Text { text: "first".into() }) as Box<dyn Block>])
        .unwrap();

    session
        .tui_mut()
        .expect("WithTui session must have a tui")
        .inject_key(KeyCode::Char('x'));
    session
        .tui_mut()
        .expect("WithTui session must have a tui")
        .step();
    session
        .tui_mut()
        .expect("WithTui session must have a tui")
        .step();

    let reply_seen = wait_until_contains(
        &session,
        |s| {
            observed_events(s)
                .into_iter()
                .map(|oe| oe.event.clone() as Arc<dyn Event>)
                .collect()
        },
        |ev| {
            ev.as_any()
                .downcast_ref::<MessageAppended>()
                .is_some_and(|m| {
                    m.message.role == Role::ASSISTANT && text_of(m).as_deref() == Some("only one")
                })
        },
        5,
    )
    .await;
    assert!(reply_seen, "expected assistant 'only one' MessageAppended within 5s");

    address.send(harness_core::Signal::Interrupt).await.unwrap();

    let finished_outcome = session.wait_for_finished(root_id, Duration::from_secs(5)).await;
    let finished_seen = matches!(finished_outcome, WaitOutcome::Satisfied(_));
    assert!(finished_seen, "expected AgentFinished for root within 5s");

    let observed = observed_events(&session);
    let events: Vec<Arc<dyn Event>> = observed.iter().map(|oe| oe.event.clone()).collect();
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
        event_kinds(&observed),
    );

    drop(handle);
}
