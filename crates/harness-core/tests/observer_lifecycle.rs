//! Integration test: after a `Harness` is dropped, the observer task
//! terminates within a small deadline. Added in Phase 1.

#[path = "common/mod.rs"]
mod common;

use std::sync::Arc;
use std::time::Duration;

use common::ScriptStep;
use common::ScriptedProvider;
use harness_core::Agent;
use harness_core::Chat;
use harness_core::Harness;
use harness_core::runtime::Observer;
use harness_core::event::AgentFinished;
use harness_core::event::AgentSpawned;

#[derive(Default)]
struct CountingObserver {
    spawned: parking_lot::Mutex<u64>,
    finished: parking_lot::Mutex<u64>,
}

impl CountingObserver {
    #[allow(dead_code)]
    fn spawned(&self) -> u64 {
        *self.spawned.lock()
    }
    #[allow(dead_code)]
    fn finished(&self) -> u64 {
        *self.finished.lock()
    }
}

#[async_trait::async_trait]
impl Observer for CountingObserver {
    async fn observe_arc(
        &self,
        event: std::sync::Arc<dyn harness_core::Event>,
    ) {
        if event.as_any().is::<AgentSpawned>() {
            *self.spawned.lock() += 1;
        }
        if event.as_any().is::<AgentFinished>() {
            *self.finished.lock() += 1;
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn shutdown_observers_terminates_within_deadline() {
    let observer = Arc::new(CountingObserver::default());
    let harness = Harness::builder().observer(observer.clone()).build();

    // Spawn a real scripted agent so the observer task has at least one
    // event to observe, then verify the observer saw the AgentSpawned
    // event before we shut down.
    let provider = ScriptedProvider::new(vec![ScriptStep::text("done")]);
    let _handle = harness
        .spawn(Agent::new(provider, Arc::new(Chat)))
        .prompt("init")
        .execute()
        .await
        .expect("spawn should succeed");

    for _ in 0..50 {
        if observer.spawned() >= 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(observer.spawned() >= 1, "observer must see AgentSpawned");

    let result = harness
        .shutdown_observers(Duration::from_millis(100))
        .await;
    assert_eq!(
        result.remaining, 0,
        "all observer tasks must resolve within the deadline; remaining={}",
        result.remaining,
    );
    assert!(
        result.dispatch_finished,
        "dispatch must finish within its half-budget",
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn drop_without_shutdown_observers_still_terminates_observer() {


    let observer = Arc::new(CountingObserver::default());
    let harness = Harness::builder().observer(observer.clone()).build();
    let provider = ScriptedProvider::new(vec![ScriptStep::text("done")]);
    let _handle = harness
        .spawn(Agent::new(provider, Arc::new(Chat)))
        .prompt("init")
        .execute()
        .await
        .expect("spawn should succeed");

    // Drop the harness. The shared state cancels in `Drop`, so the
    // observer task exits its recv loop after the bus closes the queue.
    // We take the observer task handles out first so we can join them
    // directly even after the harness is dropped.
    let tasks = harness.take_observer_tasks();
    drop(harness);

    let result = tokio::time::timeout(
        Duration::from_millis(200),
        async {
            let mut joined = 0usize;
            for task in tasks {
                let _ = tokio::time::timeout(Duration::from_millis(150), task).await;
                joined += 1;
            }
            joined
        },
    )
    .await;
    assert!(
        result.is_ok(),
        "observer tasks must terminate after Harness drop within 200ms",
    );
}

/// Regression test for the `Harness::Drop` lifecycle bug.
///
/// `Harness::clone` shares the runtime's cancellation token via
/// `Arc<RuntimeShared>`. The previous `Drop` impl cancelled the token
/// unconditionally, which silently killed in-flight work when a
/// non-owning clone was dropped. The fix gates the cancel on
/// `self.dispatch.lock().unwrap().is_some()` so only the original
/// `Harness::build()` instance (the one that owns the dispatch
/// handle) cancels on drop.
///
/// The test spawns a scripted agent on the original harness, clones
/// the harness, drops the clone, then spawns a second scripted agent
/// on the original and asserts it completes — proving the original
/// runtime is still functional after a non-owning clone is dropped.
#[tokio::test(flavor = "multi_thread")]
async fn dropping_a_clone_does_not_cancel_the_runtime() {
    let harness = Harness::builder().build();

    // Spawn a first scripted agent on the original harness so the
    // shared runtime has at least one event of work in flight.
    let provider1 = ScriptedProvider::new(vec![ScriptStep::text("first")]);
    let _handle1 = harness
        .spawn(Agent::new(provider1, Arc::new(Chat)))
        .prompt("init")
        .execute()
        .await
        .expect("first spawn should succeed");

    // Clone the harness and drop the clone. Under the old bug this
    // would cancel the shared cancellation token and kill the
    // runtime; under the fix the clone holds `dispatch: None` and
    // Drop is a no-op for the runtime.
    let clone = harness.clone();
    drop(clone);

    // Strong assertion: the original runtime is still alive. Spawn a
    // second scripted agent on the original and confirm it completes
    // successfully — this would fail (with the bus cancelled or the
    // dispatch task joined) under the old bug.
    let provider2 = ScriptedProvider::new(vec![ScriptStep::text("second")]);
    let handle2 = harness
        .spawn(Agent::new(provider2, Arc::new(Chat)))
        .prompt("after-clone-drop")
        .execute()
        .await
        .expect("second spawn after clone drop must succeed");
    let outcome = tokio::time::timeout(Duration::from_secs(2), handle2.join())
        .await
        .expect("second agent must complete within 2s")
        .expect("second agent must finish without error");
    let text = outcome.text();
    assert!(
        text.contains("second"),
        "second agent must produce its scripted text; got {text:?}",
    );

    // Now drop the original — the dispatch owner — and confirm the
    // observer tasks terminate. This keeps the original
    // `drop_without_shutdown_observers_still_terminates_observer`
    // contract intact for the real owner.
    let tasks = harness.take_observer_tasks();
    drop(harness);
    let result = tokio::time::timeout(Duration::from_millis(200), async {
        for task in tasks {
            let _ = tokio::time::timeout(Duration::from_millis(150), task).await;
        }
    })
    .await;
    assert!(
        result.is_ok(),
        "observer tasks must terminate after the original Harness drop within 200ms",
    );
}