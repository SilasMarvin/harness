//! Smoke tests for the frontend-tui runtime. Uses the `test_seam` module to
//! construct a runtime, inject events, and verify the dispatch logic without
//! a real terminal or harness runtime.

use std::any::Any;
use std::sync::Arc;

use frontend_tui::Constraint;
use frontend_tui::Event;
use frontend_tui::Handled;
use frontend_tui::Message;
use frontend_tui::Panel;
use frontend_tui::PanelContext;
use frontend_tui::Placement;
use frontend_tui::Side;
use frontend_tui::TuiEvent;
use frontend_tui::test_seam;
use harness_core::AgentId;
use harness_core::Content;
use harness_core::Event as HarnessEvent;
use harness_core::Text;
use harness_core::event::AgentSpawned;
use harness_core::event::MessageAppended;
use ratatui::Frame;
use ratatui::layout::Rect;

#[derive(Default)]
struct RecordingPanel {
    events: Vec<String>,
    closed: bool,
}

impl RecordingPanel {
    fn new() -> Self {
        Self::default()
    }
}

impl Panel for RecordingPanel {
    fn placement(&self) -> Placement {
        Placement::Main
    }

    fn update(&mut self, event: &Event, _cx: &mut PanelContext<'_>) -> Handled {
        match event {
            Event::Harness(_) => self.events.push("harness".into()),
            Event::Tui(_) => self.events.push("tui".into()),
            Event::Input(_) => self.events.push("input".into()),
        }
        Handled::Ignored
    }

    fn draw(&mut self, _frame: &mut Frame, _area: Rect, _focused: bool) {
        if self.closed {
            return;
        }
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

fn spawn_event(agent: AgentId) -> Arc<dyn HarnessEvent> {
    Arc::new(AgentSpawned { agent, parent: None, policy: "Chat".into() }) as Arc<dyn HarnessEvent>
}

fn appended_event(agent: AgentId) -> Arc<dyn HarnessEvent> {
    Arc::new(MessageAppended { agent, message: Arc::new(harness_core::Message::user("hi")) })
        as Arc<dyn HarnessEvent>
}

#[tokio::test(flavor = "multi_thread")]
async fn panels_receive_broadcast_harness_events() {
    let mut rt = test_seam::runtime();
    let id = rt.open_panel(Box::new(RecordingPanel::new()));
    rt.commit_commands();

    // Reach into the panel via the registry and assert it saw the events.
    rt.inject_harness(spawn_event(AgentId::alloc()));
    rt.inject_harness(appended_event(AgentId::alloc()));
    let _ = rt.step_one();
    let _ = rt.step_one();
    rt.commit_commands();

    let panel = rt
        .panels()
        .get(&id)
        .expect("panel still registered")
        .panel
        .as_any()
        .downcast_ref::<RecordingPanel>()
        .expect("RecordingPanel downcast");
    // Filter to just the harness events we injected; the panel opening
    // generated a TuiEvent::PanelOpened that commit_commands also dispatched.
    let harness_events: Vec<&String> =
        panel.events.iter().filter(|e| e.as_str() == "harness").collect();
    assert_eq!(harness_events, vec![&"harness".to_string(), &"harness".to_string()]);
}

#[tokio::test(flavor = "multi_thread")]
async fn plugin_uses_tui_message_open_variant() {
    // The Message trait round-trips; this is the simple smoke that confirms
    // the trait object is usable.
    struct MyMsg;
    impl Message for MyMsg {
        fn as_any(&self) -> &dyn Any {
            self
        }
    }
    let mut rt = test_seam::runtime();
    rt.open_panel(Box::new(RecordingPanel::new()));
    rt.commit_commands();
    rt.emit(Box::new(MyMsg));
    rt.commit_commands();
    // Drain the queued Tui event through step_one to make sure it broadcasts.
    let _ = rt.step_one();
}

#[tokio::test(flavor = "multi_thread")]
async fn id_ownership_rule_rejects_orphan_close() {
    // Two unrelated panels: A and B. A tries to close B. The close must be
    // silently rejected.
    let mut rt = test_seam::runtime();
    let a = rt.open_panel(Box::new(RecordingPanel::new()));
    let b = rt.open_panel(Box::new(RecordingPanel::new()));
    rt.commit_commands();
    assert!(rt.panels().contains_key(&a));
    assert!(rt.panels().contains_key(&b));

    // A tries to close B: rejected by the ownership check.
    rt.queue_close_checked_pub(a, b);
    rt.commit_commands();
    assert!(rt.panels().contains_key(&b), "B must survive A's close attempt");
}

#[tokio::test(flavor = "multi_thread")]
async fn input_key_q_triggers_quit() {
    use crossterm::event::KeyCode;
    use crossterm::event::KeyEvent;
    use frontend_tui::InputEvent;
    let mut rt = test_seam::runtime();
    rt.open_panel(Box::new(RecordingPanel::new()));
    rt.commit_commands();
    rt.inject_input(InputEvent::Key(KeyEvent::new(
        KeyCode::Char('q'),
        crossterm::event::KeyModifiers::NONE,
    )));
    let outcome = rt.step_one();
    rt.commit_commands();
    assert_eq!(outcome, frontend_tui::test_seam::StepOutcome::Quit);
}

#[tokio::test(flavor = "multi_thread")]
async fn panel_opens_and_focuses_on_first_main() {
    let mut rt = test_seam::runtime();
    let id = rt.open_panel(Box::new(RecordingPanel::new()));
    rt.commit_commands();
    assert_eq!(rt.focus(), Some(id));
}

#[tokio::test(flavor = "multi_thread")]
async fn modal_opens_then_close_restores_focus() {
    let mut rt = test_seam::runtime();
    let main = rt.open_panel(Box::new(RecordingPanel::new()));
    rt.commit_commands();
    // A panel that places itself as a Modal.
    struct ModalPanel;
    impl frontend_tui::Panel for ModalPanel {
        fn placement(&self) -> frontend_tui::Placement {
            frontend_tui::Placement::Modal
        }
        fn update(&mut self, _e: &Event, _cx: &mut PanelContext<'_>) -> Handled {
            Handled::Ignored
        }
        fn draw(&mut self, _f: &mut ratatui::Frame, _a: ratatui::layout::Rect, _focused: bool) {}
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }
    let modal = rt.open_panel(Box::new(ModalPanel));
    rt.commit_commands();
    assert_eq!(rt.focus(), Some(modal));
    assert_eq!(rt.modal_stack(), &[modal]);
    rt.close_panel(modal);
    rt.commit_commands();
    assert_eq!(rt.focus(), Some(main));
    assert!(rt.modal_stack().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn broadcast_tui_event_reaches_every_panel() {
    let mut rt = test_seam::runtime();
    rt.open_panel(Box::new(RecordingPanel::new()));
    rt.open_panel(Box::new(RecordingPanel::new()));
    rt.open_panel(Box::new(RecordingPanel::new()));
    rt.commit_commands();
    rt.inject_tui(TuiEvent::Tick);
    let _ = rt.step_one();
    let mut count = 0;
    for (_, entry) in rt.panels() {
        let p = entry.panel.as_any().downcast_ref::<RecordingPanel>().unwrap();
        count += p.events.iter().filter(|e: &&String| e.as_str() == "tui").count();
    }
    // Each panel saw one TuiEvent::Tick. The panel openings also generated
    // TuiEvents (one per panel) but those are dispatched in commit_commands
    // *before* the tick is processed, so they're not double-counted here.
    assert!(count >= 3, "expected at least 3 tui events, got {count}");
}

#[tokio::test(flavor = "multi_thread")]
async fn sidebar_placement_does_not_become_focusable_until_cycle() {
    use frontend_tui::Placement;
    struct SidebarPanel;
    impl Panel for SidebarPanel {
        fn placement(&self) -> Placement {
            Placement::Sidebar { side: Side::Left, width: Constraint::Percent(20) }
        }
        fn update(&mut self, _event: &Event, _cx: &mut PanelContext<'_>) -> Handled {
            Handled::Ignored
        }
        fn draw(&mut self, _frame: &mut Frame, _area: Rect, _focused: bool) {}
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }
    let mut rt = test_seam::runtime();
    rt.open_panel(Box::new(SidebarPanel));
    rt.open_panel(Box::new(RecordingPanel::new()));
    rt.commit_commands();
    let focus_id = rt.focus().unwrap();
    let focused = rt.panels().get(&focus_id).unwrap().panel.as_any();
    assert!(focused.downcast_ref::<RecordingPanel>().is_some());
}

#[allow(dead_code)]
fn _content_type_check(_c: Content) {
    let _t: Text = Text { text: "x".into() };
    let _b: Box<dyn harness_core::Block> = Box::new(_t);
}
