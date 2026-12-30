//! What one agent holds cannot end the process, which every other agent shares. Each test runs in a
//! process of its own.

mod common;

use std::process::Command;
use std::sync::Arc;

use common::policy;
use common::provider;
use futures::FutureExt;
use harness_core::Agent;
use harness_core::Harness;
use harness_core::Message;
use harness_core::NoopJournal;
use harness_core::ToolValue;
use harness_core::text_content;

const CHILD: &str = "HARNESS_ABORT_TEST";

/// Run test `name` of this file in a process of its own.
fn survives(name: &str) {
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture"])
        .env(CHILD, "1")
        .output()
        .unwrap();
    let error = String::from_utf8_lossy(&output.stderr);
    let last: Vec<&str> = error.lines().rev().take(3).collect();
    assert!(output.status.success(), "{}: {last:?}", output.status);
}

/// An interrupt's note, a pushed message, a tool's value and a policy's result that nest too deep
/// are refused and taken apart. The content of a delivery is dropped by core just the same.
#[test]
fn a_delivery_that_nests_too_deep_is_refused_or_dropped_safely() {
    if std::env::var_os(CHILD).is_none() {
        return survives("a_delivery_that_nests_too_deep_is_refused_or_dropped_safely");
    }
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    rt.block_on(async {
        let harness = Harness::builder(Arc::new(NoopJournal)).build();
        let runs = policy(|_| async { Ok(Arc::new(Message::assistant("done"))) }.boxed());
        let inbox = harness.reserve_inbox();
        let mut value = serde_json::json!(0);
        for _ in 0..200_000 {
            value = serde_json::Value::Array(vec![value]);
        }
        // Refused or queued: core has the value either way.
        let content = ToolValue::Json(value).into_content();
        let _ = harness.endpoint().send(inbox.id(), content);
        let agent = Agent::new(provider([]), runs);
        let handle = harness.spawn(agent).inbox(&inbox).execute().await.unwrap();
        handle.join().await.unwrap();
        harness.shutdown().await;
    });
}

struct PanicsAsItDrops;

impl Drop for PanicsAsItDrops {
    fn drop(&mut self) {
        panic!("a drop of the user's");
    }
}

/// "User code fails alone. [...] the drops of users' values run with no lock of core's held [...].
/// A panic in one fails at most the call or agent it belongs to: every other waits, stops and
/// finishes as it would have."
#[test]
fn two_tools_whose_drops_panic_end_no_other_agent() {
    if std::env::var_os(CHILD).is_none() {
        return survives("two_tools_whose_drops_panic_end_no_other_agent");
    }
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    rt.block_on(async {
        let harness = Harness::builder(Arc::new(NoopJournal)).build();
        let echo = policy(|session| {
            async move { Ok(Arc::new(Message::assistant(session.recv().await?.text()))) }.boxed()
        });
        let other = harness.spawn(Agent::new(provider([]), echo.clone())).execute().await.unwrap();
        let tool = |name: &'static str| {
            let held = PanicsAsItDrops;
            common::tool(name, move |_, _| {
                let _ = &held;
                async { unreachable!("it is never called") }.boxed()
            })
        };
        let mut agent = Agent::new(provider([]), echo);
        for name in ["a", "b"] {
            agent = agent.tool(tool(name));
        }
        let id = harness.spawn(agent).execute().await.unwrap().id();
        // Only core holds the tools by the time the agent ends.
        harness.endpoint().send(id, text_content("finish")).unwrap();
        while harness.live_agents().len() > 1 {
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
        harness.endpoint().send(other.id(), text_content("still here")).unwrap();
        assert_eq!(other.join().await.unwrap().text(), "still here");
        harness.shutdown().await;
    });
}
