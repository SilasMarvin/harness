//! What a tool result says of why its call failed.

mod common;

use std::sync::Arc;

use async_trait::async_trait;
use common::calls;
use common::looping;
use common::tool;
use futures::FutureExt;
use harness_core::event::ToolCallCompleted;
use harness_core::middleware::Middleware;
use harness_core::middleware::Next;
use harness_core::middleware::ToolCall;
use harness_core::middleware::ToolCallReq;
use harness_core::*;
use harness_testing::MemoryJournal;
use harness_testing::Step;
use serde_json::json;

/// The kind of each tool result in `history`, under its call's id.
fn kinds(history: &[Arc<Message>]) -> Vec<(&str, Option<ToolErrorKind>)> {
    let results = history.iter().flat_map(|m| &m.content).filter_map(|b| b.as_tool_result());
    results
        .map(|r| {
            assert!(r.is_error || r.error_kind.is_none());
            (&*r.id, r.error_kind.clone())
        })
        .collect()
}

fn other(name: &str) -> Option<ToolErrorKind> {
    Some(ToolErrorKind::Other(name.into()))
}

/// Takes no arguments, never returns, and recovers a failure of a kind of its own.
struct Hangs {
    recovers: bool,
}

impl Tool for Hangs {
    type Input = Empty;
    type Output = String;

    fn name(&self) -> &str {
        "hangs"
    }
    fn description(&self) -> &str {
        "Hang."
    }
    async fn call(&self, _: Empty, _: Cx) -> Result<String, ToolError> {
        std::future::pending().await
    }
    async fn recover(&self, _: UnansweredCall) -> Option<Result<String, ToolError>> {
        let error = ToolError::message("never started");
        self.recovers.then(|| Err(error.of_kind(ToolErrorKind::Other("not_started".into()))))
    }
}

/// Refuses each call to `ok`.
struct Declines;

#[async_trait]
impl Middleware<ToolCall> for Declines {
    async fn handle(&self, req: ToolCallReq, next: Next<ToolCall>) -> Result<ToolValue, ToolError> {
        if req.name == "ok" {
            let declined = ToolErrorKind::Other("declined".into());
            return Err(ToolError::message("the user said no").of_kind(declined));
        }
        next.run(req).await
    }
}

#[tokio::test]
async fn a_result_says_why_its_call_failed() {
    let harness = Harness::builder(Arc::new(MemoryJournal::new())).build();
    let uses = [
        ("missing", "nowhere", json!({})),
        ("typed", "hangs", json!({"x": 1})),
        ("untyped", "fails", json!("text")),
        ("declined", "ok", json!({})),
        ("plain", "fails", json!({})),
        ("awaits", "awaits", json!({})),
    ];
    let steps = [Step::tool_uses(uses), Step::text("done")];
    // As one that waits for an agent that was cancelled.
    let awaits = tool("awaits", |_, _| async { Err(Error::Cancelled.into()) }.boxed());
    let agent = looping(steps)
        .tool(Arc::new(Hangs { recovers: false }))
        .tool(tool("fails", |_, _| async { Err(ToolError::message("it broke")) }.boxed()))
        .tool(common::ok_tool())
        .tool(awaits)
        .layer_tool(Arc::new(Declines));
    let mut events = harness.subscribe(common::cap(256));
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    handle.join().await.unwrap();
    let snapshot = handle.snapshot();
    let mut results = kinds(&snapshot.history);
    results.sort_by_key(|(id, _)| uses_at(id));
    let expected = [
        ("missing", Some(ToolErrorKind::UnknownTool)),
        ("typed", Some(ToolErrorKind::InvalidInput)),
        ("untyped", Some(ToolErrorKind::InvalidInput)),
        ("declined", other("declined")),
        ("plain", None),
        ("awaits", None),
    ];
    assert_eq!(results, expected);

    let mut completed = Vec::new();
    while let Some(event) = events.try_recv().unwrap() {
        if let Event::ToolCallCompleted(ToolCallCompleted { tool_use, error_kind, .. }) = &*event {
            completed.push((tool_use.clone(), error_kind.clone()));
        }
    }
    completed.sort_by_key(|(id, _)| uses_at(id));
    assert_eq!(completed, expected.map(|(id, kind)| (id.to_string(), kind)));
    harness.shutdown().await;
}

fn uses_at(id: &str) -> Option<usize> {
    ["missing", "typed", "untyped", "declined", "plain", "awaits"].iter().position(|u| *u == id)
}

#[tokio::test]
async fn a_call_that_is_stopped_says_so_and_one_that_is_lost_says_what_it_recovers() {
    let harness = Harness::builder(Arc::new(MemoryJournal::new())).build();
    let hanging = || looping([calls("hangs", &["a"])]).tool(Arc::new(Hangs { recovers: false }));
    for (stop, kind) in [
        ("cancel", ToolErrorKind::Cancelled),
        ("interrupt", ToolErrorKind::Cancelled),
        ("shutdown", ToolErrorKind::UnknownOutcome),
    ] {
        let mut events = harness.subscribe(common::cap(256));
        let handle = harness.spawn(hanging()).prompt("go").execute().await.unwrap();
        while !matches!(&*events.recv().await.unwrap(), Event::ToolCallStarted(_)) {}
        match stop {
            "cancel" => handle.cancel(),
            "interrupt" => {
                assert_eq!(handle.interrupt(None).await.unwrap(), Interrupt::Stopped);
            }
            _ => harness.shutdown().await,
        }
        let _ = handle.join().await;
        assert_eq!(kinds(&handle.snapshot().history), [("a", Some(kind))], "{stop}");
    }

    for (recovers, kind) in
        [(false, Some(ToolErrorKind::UnknownOutcome)), (true, other("not_started"))]
    {
        let journal = Arc::new(MemoryJournal::new());
        let id = AgentId::new();
        let call = ToolUse { id: "a".into(), name: "hangs".into(), input: json!({}) };
        let history = vec![Message::user("go"), Message::new(Role::Assistant, vec![call.into()])];
        for message in history {
            let message = Arc::new(message);
            let (usage, stop, counted) = (None, None, false);
            let appended = event::MessageAppended { agent: id, message, usage, stop, counted };
            journal.append(&[Arc::new(appended.into())]).await.unwrap();
        }
        let harness = Harness::builder(journal).build();
        let agent = looping([Step::text("done")]).tool(Arc::new(Hangs { recovers }));
        let handle = harness.resume(id, agent).execute().await.unwrap();
        handle.join().await.unwrap();
        assert_eq!(kinds(&handle.snapshot().history), [("a", kind)]);
        harness.shutdown().await;
    }
}
