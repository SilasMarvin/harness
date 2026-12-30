//! Nothing takes stack in the length of a run or the depth of a tree. Overflowing it aborts the
//! process, so each test runs in one of its own.

mod common;

use std::process::Command;
use std::sync::Arc;

use async_trait::async_trait;
use common::policy;
use common::provider;
use futures::FutureExt;
use harness_core::Agent;
use harness_core::Error;
use harness_core::Harness;
use harness_core::Lifetime;
use harness_core::Message;
use harness_core::ModelParams;
use harness_core::ModelRequest;
use harness_core::NoopJournal;
use harness_core::Outcome;
use harness_core::StopReason;
use harness_core::Usage;
use harness_core::middleware::Middleware;
use harness_core::middleware::ModelCall;
use harness_core::middleware::ModelCallReq;
use harness_core::middleware::Next;

const CHILD: &str = "HARNESS_STACK_TEST";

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

struct Answers;

#[async_trait]
impl Middleware<ModelCall> for Answers {
    async fn handle(&self, _: ModelCallReq, _: Next<ModelCall>) -> harness_core::Result<Outcome> {
        let message = Arc::new(Message::assistant("ok"));
        Ok(Outcome::new(message, StopReason::EndTurn, Usage::default()))
    }
}

#[test]
fn a_long_run_of_samples_ends() {
    if std::env::var_os(CHILD).is_none() {
        return survives("a_long_run_of_samples_ends");
    }
    let samples = 20_000;
    let runs = policy(move |session| {
        async move {
            let request = ModelRequest {
                messages: session.history().to_vec(),
                tools: Vec::new(),
                params: ModelParams::default(),
            };
            for _ in 0..samples {
                session.sample(request.clone()).await?;
            }
            Ok(Arc::new(Message::assistant("done")))
        }
        .boxed()
    });
    let agent = Agent::new(provider([]), runs).layer_model(Arc::new(Answers));
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    rt.block_on(async {
        let harness = Harness::builder(Arc::new(NoopJournal)).build();
        let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
        handle.join().await.unwrap();
        harness.shutdown().await;
    });
}

/// Waits to be cancelled, once `levels` more agents run below it.
fn nested(levels: usize, bottom: Arc<tokio::sync::Notify>) -> Agent {
    let runs = policy(move |session| {
        let bottom = bottom.clone();
        async move {
            if levels == 0 {
                bottom.notify_one();
            } else {
                let child = nested(levels - 1, bottom);
                session.cx().spawn(child, Lifetime::Agent).execute().await?;
            }
            session.cx().cancel_token().cancelled().await;
            Err(Error::Cancelled)
        }
        .boxed()
    });
    Agent::new(provider([]), runs)
}

#[test]
fn a_deep_tree_is_cancelled() {
    if std::env::var_os(CHILD).is_none() {
        return survives("a_deep_tree_is_cancelled");
    }
    let levels = 2_000;
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    rt.block_on(async {
        let harness = Harness::builder(Arc::new(NoopJournal)).build();
        let bottom = Arc::new(tokio::sync::Notify::new());
        let handle = harness.spawn(nested(levels, bottom.clone())).execute().await.unwrap();
        bottom.notified().await;
        // From a task, whose stack is that of a worker thread.
        let cancelled = handle.clone();
        tokio::spawn(async move { cancelled.cancel() }).await.unwrap();
        assert!(handle.join().await.is_err());
        harness.shutdown().await;
    });
}

/// Its runtime, which runs the agents, is gone at once, so each is ended by whoever finds it over.
#[test]
fn a_deep_tree_that_loses_its_tasks_ends() {
    if std::env::var_os(CHILD).is_none() {
        return survives("a_deep_tree_that_loses_its_tasks_ends");
    }
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let (harness, handle) = rt.block_on(async {
        let harness = Harness::builder(Arc::new(NoopJournal)).build();
        let bottom = Arc::new(tokio::sync::Notify::new());
        let handle = harness.spawn(nested(2_000, bottom.clone())).execute().await.unwrap();
        bottom.notified().await;
        (harness, handle)
    });
    std::thread::spawn(move || drop(rt)).join().unwrap();
    futures::executor::block_on(async {
        assert!(handle.join().await.is_err());
        harness.shutdown().await;
    });
}
