//! Single-turn lifecycle: final content and the emitted event sequence.

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::ToolLoop;
use harness_core::Agent;
use harness_core::Harness;
use harness_testing::ScriptedProvider;
use harness_testing::Step;

#[tokio::test(flavor = "multi_thread")]
async fn single_turn_no_tools() {
    let provider = Arc::new(ScriptedProvider::new(vec![Step::text("hello world").streamed()]));

    let harness = Harness::builder().build();
    let agent = Agent::new(provider, Arc::new(ToolLoop));
    let mut handle = harness.spawn(agent).prompt("hi").execute().await.unwrap();
    let msg = handle.join().await.unwrap();

    let texts: Vec<String> = msg
        .content
        .iter()
        .filter_map(|b| b.as_any().downcast_ref::<harness_core::Text>())
        .map(|t| t.text.clone())
        .collect();
    assert_eq!(texts, vec!["hello world".to_string()]);
}

#[tokio::test(flavor = "multi_thread")]
async fn chat_emits_expected_event_sequence() {
    let provider = Arc::new(ScriptedProvider::new(vec![Step::text("ok").streamed()]));

    let harness = Harness::builder().build();
    let rx = harness.subscribe();

    let agent = Agent::new(provider, Arc::new(ToolLoop));
    let mut handle = harness.spawn(agent).prompt("go").execute().await.unwrap();

    let events = harness_testing::drain_bus(rx, 1, Duration::from_secs(3)).await;
    let kinds: Vec<&str> = events.iter().map(|e| common::event_kind(&**e)).collect();
    let _ = handle.join().await.unwrap();

    for needed in [
        "agent_spawned",
        "model_call_started",
        "message_appended",
        "model_call_completed",
        "agent_finished",
    ] {
        assert!(kinds.contains(&needed), "missing {needed} in {kinds:?}");
    }
}

#[tokio::test]
async fn argument_progress_is_consumed_without_becoming_content_or_a_completed_reply() {
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;

    use futures::StreamExt;
    use futures::stream::BoxStream;
    use harness_core::Provider;
    use harness_core::ProviderEvent;
    use harness_core::ProviderProgress;
    use harness_core::Request;
    use harness_core::StopReason;
    use harness_core::Usage;

    struct ProgressOnly {
        completed: bool,
        consumed: Arc<AtomicUsize>,
    }
    impl Provider for ProgressOnly {
        fn complete(&self, _: Request) -> BoxStream<'static, ProviderEvent> {
            let mut events = vec![ProviderEvent::Progress(ProviderProgress::ToolArguments)];
            if self.completed {
                events.push(ProviderEvent::Done {
                    content: harness_core::text_content("finished"),
                    stop: StopReason::EndTurn,
                    usage: Usage::default(),
                });
            }
            let consumed = self.consumed.clone();
            futures::stream::iter(events)
                .inspect(move |event| {
                    if matches!(event, ProviderEvent::Progress(_)) {
                        consumed.fetch_add(1, Ordering::SeqCst);
                    }
                })
                .boxed()
        }
    }
    for completed in [true, false] {
        let consumed = Arc::new(AtomicUsize::new(0));
        let journal = Arc::new(harness_testing::MemoryJournal::new());
        let harness = Harness::builder().journal(journal.clone()).build();
        let provider = Arc::new(ProgressOnly { completed, consumed: consumed.clone() });
        let mut handle = harness
            .spawn(Agent::new(provider, Arc::new(ToolLoop)))
            .prompt("request")
            .execute()
            .await
            .unwrap();
        let result = handle.join().await;
        assert_eq!(consumed.load(Ordering::SeqCst), 1);
        if completed {
            let message = result.unwrap();
            assert_eq!(message.text(), "finished");
            assert_eq!(message.content.len(), 1);
        } else {
            assert!(matches!(result, Err(harness_core::Error::Provider(_))));
        }
        assert_eq!(handle.snapshot().messages.len(), if completed { 2 } else { 1 });
        assert!(
            !journal.records().iter().any(|r| r.event.as_any().is::<harness_core::TextDelta>())
        );
        harness.shutdown().await;
    }
}
