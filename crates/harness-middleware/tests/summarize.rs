use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use async_trait::async_trait;
use harness_core::Event;
use harness_core::NoopJournal;
use harness_core::middleware::*;
use harness_core::*;
use harness_middleware::SUMMARY_INSTRUCTIONS;
use harness_middleware::Summarize;
use harness_middleware::SummarizeOptions;
use harness_policies::Collaborative;
use harness_policies::OnMaxTokens;
use harness_policies::OnRefused;
use harness_policies::Turns;
use harness_testing::MemoryJournal;
use harness_testing::ScriptedProvider;
use harness_testing::Step;
use harness_testing::transcript;

fn history() -> Vec<Arc<Message>> {
    vec![
        Message::user("SOURCE_ONLY: request A pending"),
        Message::assistant("A acknowledged, not done"),
        Message::user("current B"),
    ]
    .into_iter()
    .map(Arc::new)
    .collect()
}
struct Clock(Arc<AtomicUsize>);
#[async_trait]
impl Middleware<ModelCall> for Clock {
    async fn handle(&self, mut input: ModelCallReq, next: Next<ModelCall>) -> Result<Outcome> {
        let time = self.0.fetch_add(1, Ordering::SeqCst);
        input
            .request
            .messages
            .insert(0, Arc::new(Message::system(format!("Current time: {time}"))));
        next.run(input).await
    }
}
struct Rolling;
#[async_trait]
impl Policy for Rolling {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "Rolling".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        session.build_request().await?;
        let saved = serde_json::to_value(session.history()).unwrap();
        session.build_request().await?;
        assert_eq!(serde_json::to_value(session.history()).unwrap(), saved);
        assert!(session.history()[1].text().contains("A pending"));
        session.push(Message::assistant("B fulfilled; A still pending")).await?;
        session.push(Message::user("A cancelled. New request C")).await?;
        session.build_request().await?;
        assert!(session.history()[1].text().contains("B fulfilled"));
        session.push(Message::assistant("A cancellation acknowledged")).await?;
        session.push(Message::user("current D")).await?;
        session.build_request().await?;
        assert!(session.history()[1].text().contains("A cancelled"));
        assert_eq!(session.history()[0].role, Role::System);
        assert_eq!(session.history()[1].role, Role::User);
        assert!(session.history()[1].text().contains("may be incomplete"));
        Ok(Arc::new(Message::assistant("done")))
    }
}
struct InspectResume;
#[async_trait]
impl Policy for InspectResume {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "InspectResume".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        let before = serde_json::to_value(session.history()).unwrap();
        session.build_request().await?;
        assert_eq!(serde_json::to_value(session.history()).unwrap(), before);
        Ok(Arc::new(Message::assistant("resumed")))
    }
}
#[tokio::test]
async fn rolling_summary_preserves_requests_provenance_clock_resume_and_parent_only_projection() {
    let provider = Arc::new(ScriptedProvider::new([
        Step::text("A pending"),
        Step::text("A pending; B fulfilled"),
        Step::text("A cancelled; B fulfilled; C pending"),
    ]));
    let journal = Arc::new(MemoryJournal::new());
    let count = Arc::new(AtomicUsize::new(0));
    let h = Harness::builder(journal.clone())
        .layer_model(Arc::new(Clock(count.clone())))
        .layer_context(Arc::new(Summarize::new(config(provider.clone(), 0))))
        .build();
    let parent = h
        .spawn(
            Agent::new(Arc::new(ScriptedProvider::new([])), Arc::new(Rolling))
                .instructions("trusted"),
        )
        .seed(history())
        .execute()
        .await
        .unwrap();
    parent.join().await.unwrap();
    let id = parent.id();
    let expected = serde_json::to_value(&parent.snapshot().history).unwrap();
    let resumed = h
        .resume(id, Agent::new(Arc::new(ScriptedProvider::new([])), Arc::new(InspectResume)))
        .execute()
        .await
        .unwrap();
    resumed.join().await.unwrap();
    assert_eq!(serde_json::to_value(&resumed.snapshot().history).unwrap(), expected);
    assert_eq!(count.load(Ordering::SeqCst), 3);
    assert_eq!(provider.calls(), 3, "runtime context layer must not recurse or churn");
    let requests = provider.requests();
    for (i, request) in requests.iter().enumerate() {
        assert!(request.tools.is_empty());
        assert!(matches!(request.params.tool_choice, ToolChoice::None));
        assert_eq!(request.messages[0].text(), format!("Current time: {i}"));
    }
    assert!(requests[1].messages.last().unwrap().text().contains("A pending"));
    assert!(requests[1].messages.last().unwrap().text().contains("B fulfilled"));
    assert!(requests[2].messages.last().unwrap().text().contains("A cancelled"));
    let records = journal.records();
    let children: Vec<_> = records
        .iter()
        .filter_map(|r| match &*r.event {
            Event::AgentSpawned(e) => Some(e),
            _ => None,
        })
        .filter(|s| s.agent != id)
        .collect();
    assert_eq!(children.len(), 3);
    for child in children {
        assert_eq!(child.lineage.parent(), Some(id));
        let projection = transcript(
            journal.records().into_iter().filter(|r| r.event.agent() == Some(child.agent)),
        );
        assert!(!projection.iter().any(|m| m.text().contains("SOURCE_ONLY")));
    }
    assert_eq!(
        records
            .iter()
            .filter(
                |r| r.event.agent() == Some(id) && matches!(*r.event, Event::ContextCheckpoint(_))
            )
            .count(),
        3
    );
    h.shutdown().await;
}
struct Failure;
#[async_trait]
impl Policy for Failure {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "Failure".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        let original = serde_json::to_value(session.history()).unwrap();
        assert!(session.build_request().await.is_err());
        assert_eq!(serde_json::to_value(session.history()).unwrap(), original);
        session.push(Message::user("still usable")).await?;
        Ok(Arc::new(Message::assistant("safe")))
    }
}
#[tokio::test]
async fn failures_leave_context_unchanged_without_trim_fallback() {
    for step in [
        Step::error("offline failure"),
        Step::text(""),
        Step::text("too long".repeat(100)),
        Step::text("partial").stop(StopReason::MaxTokens),
        Step::tool_use("x", "must never execute", serde_json::json!({})),
    ] {
        let journal = Arc::new(MemoryJournal::new());
        let h = Harness::builder(journal.clone()).build();
        let handle = h
            .spawn(
                Agent::new(Arc::new(ScriptedProvider::new([])), Arc::new(Failure)).layer_context(
                    Arc::new(Summarize::new(SummarizeOptions {
                        max_summary_bytes: 100,
                        ..config(Arc::new(ScriptedProvider::new([step])), 0)
                    })),
                ),
            )
            .seed(history())
            .execute()
            .await
            .unwrap();
        handle.join().await.unwrap();
        assert!(!journal.records().iter().any(|r| matches!(*r.event, Event::ContextCheckpoint(_))));
        assert!(!journal.records().iter().any(|r| matches!(*r.event, Event::ToolCallStarted(_))));
        h.shutdown().await;
    }
}
#[tokio::test]
async fn a_bound_with_no_room_for_a_source_fails_before_model_call() {
    let provider = Arc::new(ScriptedProvider::new([]));
    let h = Harness::builder(Arc::new(NoopJournal)).build();
    let handle = h
        .spawn(Agent::new(Arc::new(ScriptedProvider::new([])), Arc::new(Failure)).layer_context(
            Arc::new(Summarize::new(SummarizeOptions {
                max_input_bytes: Some(10),
                ..config(provider.clone(), 0)
            })),
        ))
        .seed(history())
        .execute()
        .await
        .unwrap();
    handle.join().await.unwrap();
    assert_eq!(provider.calls(), 0);
    h.shutdown().await;
}

/// A history longer than one request of the summarizer takes is summarized in parts, and each
/// request holds the summary so far.
#[tokio::test]
async fn a_source_over_the_bound_is_summarized_in_parts() {
    const MOST: usize = 4000;
    let long = "x".repeat(2 * MOST);
    let mut seed: Vec<_> = (0..40).map(|i| format!("message {i:02} {}", "y".repeat(200))).collect();
    seed.insert(20, format!("giant {long}"));
    let mut seed: Vec<_> = seed.into_iter().map(|text| Arc::new(Message::user(text))).collect();
    seed.push(Arc::new(Message::assistant("seen")));
    seed.push(Arc::new(Message::user("current")));
    let summarizer =
        Arc::new(ScriptedProvider::new((0..40).map(|i| Step::text(format!("summary {i:02}")))));
    let model = Arc::new(ScriptedProvider::new([Step::text("done")]));
    let h = Harness::builder(Arc::new(NoopJournal)).build();
    let agent = Agent::new(model.clone(), Arc::new(harness_policies::Chat::new(turns())))
        .layer_context(Arc::new(Summarize::new(SummarizeOptions {
            max_input_bytes: Some(MOST),
            instructions: "Summarize tersely.".into(),
            ..config(summarizer.clone(), 0)
        })));
    let handle = h.spawn(agent).seed(seed).execute().await.unwrap();
    handle.join().await.unwrap();
    h.shutdown().await;

    let requests = summarizer.requests();
    let sources: Vec<String> = requests.iter().map(|r| r.messages[1].text()).collect();
    for i in 0..40 {
        let name = format!("message {i:02} ");
        assert_eq!(sources.iter().filter(|s| s.contains(&name)).count(), 1, "{name}");
    }
    assert!(sources.iter().all(|s| !s.contains("giant")));
    assert_eq!(sources.iter().filter(|s| s.contains("omitted from summary source")).count(), 1);
    for (i, pair) in requests.windows(2).enumerate() {
        assert!(pair[1].messages[1].text().contains(&format!("summary {i:02}")), "{i}");
        let bytes = serde_json::to_vec(&pair[0].messages).unwrap().len();
        assert!(bytes <= MOST, "part {i} is too long: {bytes}");
        // A part also ends before a message that is too long by itself.
        let before_marker = pair[1].messages[1].text().contains("omitted from summary source");
        assert!(before_marker || bytes >= MOST - 600, "part {i} is not full: {bytes}");
    }
    let asked: Vec<_> = model.requests()[0].messages.iter().map(|m| m.text()).collect();
    assert_eq!(asked.len(), 2);
    assert!(asked[0].ends_with(&format!("summary {:02}", requests.len() - 1)), "{asked:?}");
    assert_eq!(asked[1], "current");
}
struct Blocking {
    started: Arc<tokio::sync::Notify>,
    dropped: Arc<AtomicUsize>,
}
struct Dropped(Arc<AtomicUsize>);
impl Drop for Dropped {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}
#[async_trait]
impl Middleware<ModelCall> for Blocking {
    async fn handle(&self, _input: ModelCallReq, _next: Next<ModelCall>) -> Result<Outcome> {
        let _guard = Dropped(self.dropped.clone());
        self.started.notify_one();
        std::future::pending().await
    }
}
struct DropPreparation {
    started: Arc<tokio::sync::Notify>,
    abandoned: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}
#[async_trait]
impl Policy for DropPreparation {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "DropPreparation".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        let mut pending = Box::pin(session.build_request());
        tokio::select! { r = &mut pending => panic!("unexpected finish: {}", r.is_ok()), _ = self.started.notified() => {} }
        drop(pending);
        session.push(Message::user("still usable")).await?;
        self.abandoned.notify_one();
        self.release.notified().await;
        Ok(Arc::new(Message::assistant("dropped")))
    }
}
#[tokio::test]
async fn timed_out_or_dropped_preparation_cancels_child_without_poisoning_parent() {
    for drop_preparation in [false, true] {
        let started = Arc::new(tokio::sync::Notify::new());
        let dropped = Arc::new(AtomicUsize::new(0));
        let abandoned = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let layer = Summarize::new(SummarizeOptions {
            timeout: if drop_preparation {
                Duration::from_secs(3600)
            } else {
                Duration::from_millis(10)
            },
            ..config(Arc::new(ScriptedProvider::new([])), 0)
        })
        .layer_model(Arc::new(Blocking { started: started.clone(), dropped: dropped.clone() }));
        let policy: Arc<dyn Policy> = if drop_preparation {
            Arc::new(DropPreparation {
                started,
                abandoned: abandoned.clone(),
                release: release.clone(),
            })
        } else {
            Arc::new(Failure)
        };
        let h = Harness::builder(Arc::new(NoopJournal)).build();
        let handle = h
            .spawn(
                Agent::new(Arc::new(ScriptedProvider::new([])), policy)
                    .layer_context(Arc::new(layer)),
            )
            .seed(history())
            .execute()
            .await
            .unwrap();
        if drop_preparation {
            tokio::time::timeout(Duration::from_secs(60), abandoned.notified()).await.unwrap();
            // The parent is still parked, the runtime is live, and the sample timeout is an hour.
            // Only the preparation's cancel-on-drop guard can stop the child within this bound.
            tokio::time::timeout(Duration::from_secs(60), async {
                while dropped.load(Ordering::SeqCst) == 0 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("abandoning preparation must stop the child while its parent stays alive");
            release.notify_one();
        }
        handle.join().await.unwrap();
        tokio::time::timeout(Duration::from_secs(60), h.shutdown()).await.unwrap();
        assert_eq!(dropped.load(Ordering::SeqCst), 1);
    }
}

struct RetainSuffix;
#[async_trait]
impl Policy for RetainSuffix {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "RetainSuffix".into()
    }

    async fn run(&self, s: &mut Session) -> Result<Arc<Message>> {
        let before = s.history().to_vec();
        let request = s.build_request().await?;
        assert!(
            request.messages[request.messages.len() - 3..]
                .iter()
                .zip(&before[before.len() - 3..])
                .all(|(a, b)| Arc::ptr_eq(a, b))
        );
        assert_eq!(
            request
                .messages
                .iter()
                .filter(|m| m.role == Role::System)
                .map(|m| m.text())
                .collect::<Vec<_>>(),
            ["trusted", "later system"]
        );
        harness_testing::check_tool_pairing(&request.messages).unwrap();
        Ok(Arc::new(Message::assistant("retained")))
    }
}
#[tokio::test]
async fn recent_suffix_extends_over_parallel_tool_results_and_preserves_all_systems() {
    let h = Harness::builder(Arc::new(NoopJournal)).build();
    let mut seed = history();
    seed.insert(2, Arc::new(Message::system("later system")));
    seed.extend([
        Arc::new(Message::new(
            Role::Assistant,
            vec![
                Block::ToolUse(ToolUse {
                    id: "a".into(),
                    name: "tool".into(),
                    input: serde_json::json!({}),
                }),
                Block::ToolUse(ToolUse {
                    id: "b".into(),
                    name: "tool".into(),
                    input: serde_json::json!({}),
                }),
            ],
        )),
        Arc::new(Message::tool_results(vec![ToolResult {
            id: "a".into(),
            content: text_content("one"),
            is_error: false,
            error_kind: None,
        }])),
        Arc::new(Message::tool_results(vec![ToolResult {
            id: "b".into(),
            content: text_content("two"),
            is_error: false,
            error_kind: None,
        }])),
    ]);
    let handle = h
        .spawn(
            Agent::new(Arc::new(ScriptedProvider::new([])), Arc::new(RetainSuffix))
                .instructions("trusted")
                .layer_context(Arc::new(Summarize::new(config(
                    Arc::new(ScriptedProvider::new([Step::text("older summary")])),
                    0,
                )))),
        )
        .seed(seed)
        .execute()
        .await
        .unwrap();
    handle.join().await.unwrap();
    h.shutdown().await;
}
struct Enrich;
#[async_trait]
impl Middleware<ModelCall> for Enrich {
    async fn handle(&self, mut input: ModelCallReq, next: Next<ModelCall>) -> Result<Outcome> {
        input
            .request
            .messages
            .insert(0, Arc::new(Message::system("large enrichment".repeat(1000))));
        next.run(input).await
    }
}
#[tokio::test]
async fn bound_is_checked_after_runtime_request_enrichment() {
    let provider = Arc::new(ScriptedProvider::new([]));
    let h = Harness::builder(Arc::new(NoopJournal)).layer_model(Arc::new(Enrich)).build();
    let handle = h
        .spawn(Agent::new(Arc::new(ScriptedProvider::new([])), Arc::new(Failure)).layer_context(
            Arc::new(Summarize::new(SummarizeOptions {
                keep_recent_tokens: 5,
                max_input_bytes: Some(5000),
                ..config(provider.clone(), 0)
            })),
        ))
        .seed(history())
        .execute()
        .await
        .unwrap();
    handle.join().await.unwrap();
    assert_eq!(provider.calls(), 0);
    h.shutdown().await;
}
#[tokio::test]
async fn attached_summary_is_cancelled_by_parent_cancel_or_runtime_shutdown() {
    for shutdown in [false, true] {
        let started = Arc::new(tokio::sync::Notify::new());
        let dropped = Arc::new(AtomicUsize::new(0));
        let layer = Summarize::new(config(Arc::new(ScriptedProvider::new([])), 0))
            .layer_model(Arc::new(Blocking { started: started.clone(), dropped: dropped.clone() }));
        let h = Harness::builder(Arc::new(NoopJournal)).build();
        let handle = h
            .spawn(
                Agent::new(Arc::new(ScriptedProvider::new([])), Arc::new(Failure))
                    .layer_context(Arc::new(layer)),
            )
            .seed(history())
            .execute()
            .await
            .unwrap();
        started.notified().await;
        if shutdown {
            tokio::time::timeout(Duration::from_secs(60), h.shutdown()).await.unwrap();
        } else {
            handle.cancel();
        }
        handle.join().await.unwrap();
        if !shutdown {
            h.shutdown().await;
        }
        assert_eq!(dropped.load(Ordering::SeqCst), 1);
    }
}

/// Prepares one request and returns its error's text.
struct PrepareFails;
#[async_trait]
impl Policy for PrepareFails {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "PrepareFails".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        let error = session.build_request().await.expect_err("the preparation is stopped");
        Ok(Arc::new(Message::assistant(error.to_string())))
    }
}

#[tokio::test]
async fn an_interrupt_cancels_the_summary_and_keeps_the_history() {
    let started = Arc::new(tokio::sync::Notify::new());
    let dropped = Arc::new(AtomicUsize::new(0));
    let layer = Summarize::new(config(Arc::new(ScriptedProvider::new([])), 0))
        .layer_model(Arc::new(Blocking { started: started.clone(), dropped: dropped.clone() }));
    let h = Harness::builder(Arc::new(NoopJournal)).build();
    let handle = h
        .spawn(
            Agent::new(Arc::new(ScriptedProvider::new([])), Arc::new(PrepareFails))
                .layer_context(Arc::new(layer)),
        )
        .seed(history())
        .execute()
        .await
        .unwrap();
    started.notified().await;
    handle.interrupt(None);
    assert_eq!(handle.join().await.unwrap().text(), Error::Interrupted.to_string());
    assert_eq!(dropped.load(Ordering::SeqCst), 1);
    let kept = serde_json::to_value(&handle.snapshot().history).unwrap();
    assert_eq!(kept, serde_json::to_value(history()).unwrap());
    h.shutdown().await;
}

#[tokio::test]
async fn a_single_aged_out_original_message_is_summarized() {
    struct PrepareOnce;
    #[async_trait]
    impl Policy for PrepareOnce {
        fn name(&self) -> std::borrow::Cow<'static, str> {
            "PrepareOnce".into()
        }

        async fn run(&self, s: &mut Session) -> Result<Arc<Message>> {
            s.build_request().await?;
            s.build_request().await?;
            Ok(Arc::new(Message::assistant("ready")))
        }
    }
    let provider = Arc::new(ScriptedProvider::new([Step::text("older request remains pending")]));
    let h = Harness::builder(Arc::new(NoopJournal)).build();
    let handle = h
        .spawn(
            Agent::new(Arc::new(ScriptedProvider::new([])), Arc::new(PrepareOnce))
                .layer_context(Arc::new(Summarize::new(config(provider.clone(), 0)))),
        )
        .seed(vec![
            Arc::new(Message::user("older request")),
            Arc::new(Message::assistant("noted")),
            Arc::new(Message::user("current request")),
        ])
        .execute()
        .await
        .unwrap();
    handle.join().await.unwrap();
    assert!(handle.snapshot().history[0].text().contains("Summary of the earlier conversation"));
    assert_eq!(provider.calls(), 1);
    h.shutdown().await;
}

#[tokio::test]
async fn a_summarys_tokens_are_in_the_journals_usage() {
    struct PrepareOnce;
    #[async_trait]
    impl Policy for PrepareOnce {
        fn name(&self) -> std::borrow::Cow<'static, str> {
            "PrepareOnce".into()
        }

        async fn run(&self, s: &mut Session) -> Result<Arc<Message>> {
            s.build_request().await?;
            Ok(Arc::new(Message::assistant("ready")))
        }
    }
    let used = Usage { input_tokens: 900, output_tokens: 40, ..Usage::default() };
    let provider = Arc::new(ScriptedProvider::new([Step::text("older request").usage(used)]));
    let journal = Arc::new(MemoryJournal::new());
    let h = Harness::builder(journal.clone()).build();
    let handle = h
        .spawn(
            Agent::new(Arc::new(ScriptedProvider::new([])), Arc::new(PrepareOnce))
                .layer_context(Arc::new(Summarize::new(config(provider.clone(), 0)))),
        )
        .seed(vec![
            Arc::new(Message::user("older request")),
            Arc::new(Message::assistant("noted")),
            Arc::new(Message::user("current request")),
        ])
        .execute()
        .await
        .unwrap();
    handle.join().await.unwrap();
    h.shutdown().await;
    assert_eq!(provider.calls(), 1);
    assert_eq!(
        harness_core::usage(journal.records()),
        AgentUsage { model_calls: 1, tokens: used, partial_attempts: 0 }
    );
}

struct TriggerCheck {
    changed: bool,
}
#[async_trait]
impl Policy for TriggerCheck {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "TriggerCheck".into()
    }

    async fn run(&self, s: &mut Session) -> Result<Arc<Message>> {
        let before = serde_json::to_value(s.history()).unwrap();
        s.build_request().await?;
        assert_eq!(serde_json::to_value(s.history()).unwrap() != before, self.changed);
        Ok(Arc::new(Message::assistant("checked")))
    }
}
#[tokio::test]
async fn estimated_trigger_is_exactly_below_at_or_above_shared_estimate() {
    let seed = history();
    let estimate = harness_middleware::estimate_tokens(&seed);
    let expected: u64 = seed.iter().map(|m| (m.text().chars().count() as u64).div_ceil(4)).sum();
    assert_eq!(estimate, expected);
    for (threshold, changed) in [(estimate + 1, false), (estimate, true), (estimate - 1, true)] {
        let provider = Arc::new(ScriptedProvider::new([Step::text("old request pending")]));
        let h = Harness::builder(Arc::new(NoopJournal)).build();
        let handle = h
            .spawn(
                Agent::new(Arc::new(ScriptedProvider::new([])), Arc::new(TriggerCheck { changed }))
                    .layer_context(Arc::new(Summarize::new(config(provider.clone(), threshold)))),
            )
            .seed(seed.clone())
            .execute()
            .await
            .unwrap();
        handle.join().await.unwrap();
        assert_eq!(provider.calls(), usize::from(changed));
        h.shutdown().await;
    }
}
#[tokio::test]
async fn crossed_trigger_with_no_eligible_prefix_keeps_history_and_skips_model() {
    let provider = Arc::new(ScriptedProvider::new([]));
    let h = Harness::builder(Arc::new(NoopJournal)).build();
    let handle = h
        .spawn(
            Agent::new(
                Arc::new(ScriptedProvider::new([])),
                Arc::new(TriggerCheck { changed: false }),
            )
            .instructions("trusted")
            .layer_context(Arc::new(Summarize::new(config(provider.clone(), 0)))),
        )
        .prompt("current user unit".repeat(1000))
        .execute()
        .await
        .unwrap();
    handle.join().await.unwrap();
    assert_eq!(provider.calls(), 0);
    h.shutdown().await;
}
struct PreserveImages;
#[async_trait]
impl Policy for PreserveImages {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "PreserveImages".into()
    }

    async fn run(&self, s: &mut Session) -> Result<Arc<Message>> {
        let before = s.history().to_vec();
        let request = s.build_request().await?;
        assert!(
            request.messages[request.messages.len() - 2..]
                .iter()
                .zip(&before[before.len() - 2..])
                .all(|(a, b)| Arc::ptr_eq(a, b))
        );
        assert_eq!(request.messages[0].text(), "trusted");
        assert!(request.messages.iter().any(|m| m.text() == "later system"));
        let latest = &request.messages[request.messages.len() - 2];
        let image = &latest.content[1].as_image().unwrap().source;
        assert!(matches!(image, Source::Inline { data, .. } if data == "RECENT_NATIVE_PAYLOAD"));
        Ok(Arc::new(Message::assistant("preserved")))
    }
}
#[tokio::test]
async fn a_summary_is_told_which_documents_and_images_kept_elsewhere_it_was_not_given() {
    let lease = Document::new(Source::inline("application/pdf", b"PAYLOAD")).with_title("Lease");
    let content = vec![
        lease.into(),
        Document::new(Source::reference("PAYLOAD")).into(),
        Image::new(Source::url("https://example.com/PAYLOAD")).into(),
    ];
    let seed = vec![
        Arc::new(Message::new(Role::User, content)),
        Arc::new(Message::assistant("read")),
        Arc::new(Message::user("and now?")),
    ];
    let estimate = harness_middleware::estimate_tokens(&seed);
    assert!((3 * 1_200..3 * 1_200 + 100).contains(&estimate), "{estimate}");
    let summarizer = Arc::new(ScriptedProvider::new([Step::text("A lease was read.")]));
    let h = Harness::builder(Arc::new(NoopJournal)).build();
    let summarize =
        Summarize::new(SummarizeOptions { keep_recent_tokens: 1, ..config(summarizer.clone(), 0) });
    let agent = Agent::new(
        Arc::new(ScriptedProvider::new([Step::text("done")])),
        Arc::new(Collaborative::new(turns())),
    )
    .layer_context(Arc::new(summarize));
    h.spawn(agent).seed(seed).execute().await.unwrap().join().await.unwrap();
    let source = summarizer.requests()[0].messages.last().unwrap().text();
    let encoded = Source::inline("", b"PAYLOAD");
    let Source::Inline { data, .. } = encoded else { unreachable!() };
    assert!(!source.contains("PAYLOAD") && !source.contains(&data), "{source}");
    for marker in [
        r#"[Document \"Lease\" omitted from summary source at message[0].content[0];"#,
        "[Document omitted from summary source at message[0].content[1];",
        "[Image omitted from summary source at message[0].content[2];",
    ] {
        assert!(source.contains(marker), "{marker}: {source}");
    }
    h.shutdown().await;
}

#[tokio::test]
async fn aged_images_and_nested_tool_images_are_omitted_but_recent_native_images_are_verbatim() {
    let image = || {
        Block::Image(Image::new(Source::Inline {
            media_type: "image/png".into(),
            data: "OLD_NATIVE_PAYLOAD".repeat(10000),
        }))
    };
    let seed = vec![
        Arc::new(Message::new(
            Role::User,
            vec![Block::text("captured at 2026-10-02T12:00:00Z; compare this later"), image()],
        )),
        Arc::new(Message::new(
            Role::Assistant,
            vec![Block::ToolUse(ToolUse {
                id: "a".into(),
                name: "image source".into(),
                input: serde_json::json!({}),
            })],
        )),
        Arc::new(Message::tool_results(vec![ToolResult {
            id: "a".into(),
            is_error: false,
            content: vec![
                image(),
                Block::ToolResult(ToolResult {
                    id: "nested".into(),
                    is_error: false,
                    content: vec![image()],
                    error_kind: None,
                }),
            ],
            error_kind: None,
        }])),
        Arc::new(Message::system("later system")),
        Arc::new(Message::new(
            Role::User,
            vec![
                Block::text("current picture"),
                Block::Image(Image::new(Source::Inline {
                    media_type: "image/png".into(),
                    data: "RECENT_NATIVE_PAYLOAD".into(),
                })),
            ],
        )),
        Arc::new(Message::assistant("current answer")),
    ];
    let estimate = harness_middleware::estimate_tokens(&seed);
    assert!(
        (4 * 1_200..4 * 1_200 + 100).contains(&estimate),
        "each image counts 1,200 tokens whatever its payload size: {estimate}"
    );
    let provider = Arc::new(ScriptedProvider::new([Step::text(
        "Earlier images were omitted; no visual content inferred. Comparison request pending.",
    )]));
    let h = Harness::builder(Arc::new(NoopJournal)).build();
    let handle = h
        .spawn(
            Agent::new(Arc::new(ScriptedProvider::new([])), Arc::new(PreserveImages))
                .instructions("trusted")
                .layer_context(Arc::new(Summarize::new(SummarizeOptions {
                    keep_recent_tokens: 5,
                    max_input_bytes: Some(5000),
                    ..config(provider.clone(), 0)
                }))),
        )
        .seed(seed)
        .execute()
        .await
        .unwrap();
    handle.join().await.unwrap();
    let requests = provider.requests();
    let source = requests[0].messages.last().unwrap().text();
    assert!(!source.contains("OLD_NATIVE_PAYLOAD"));
    assert!(!source.contains("RECENT_NATIVE_PAYLOAD"));
    assert_eq!(source.matches("Image payload omitted").count(), 3);
    assert_eq!(source.matches("not visually interpreted").count(), 3);
    assert!(source.contains("message[2].content[0].content[1].content[0]"));
    assert!(source.contains("2026-10-02T12:00:00Z"));
    assert!(source.contains(&format!("encoded_bytes={}", "OLD_NATIVE_PAYLOAD".len() * 10000)));
    h.shutdown().await;
}

#[tokio::test]
async fn a_long_single_request_turn_is_summarized_including_the_request() {
    let summarizer = Arc::new(ScriptedProvider::new(
        (0..20).map(|i| Step::text(format!("request: do it; {i} tool calls so far"))),
    ));
    let mut steps: Vec<Step> = (0..20)
        .map(|i| Step::tool_use(format!("t{i}"), "echo", serde_json::json!({"text": "x"})))
        .collect();
    steps.push(Step::text("done"));
    let provider = Arc::new(ScriptedProvider::new(steps));
    let h = Harness::builder(Arc::new(NoopJournal)).build();
    let agent = Agent::new(provider.clone(), Arc::new(harness_policies::Chat::new(turns())))
        .instructions("trusted")
        .tool(Arc::new(harness_testing::EchoTool))
        .layer_context(Arc::new(Summarize::new(SummarizeOptions {
            keep_recent_tokens: 8,
            instructions: "Summarize tersely.".into(),
            ..config(summarizer.clone(), 0)
        })));
    let handle = h.spawn(agent).prompt("do it").execute().await.unwrap();
    handle.join().await.unwrap();

    let last = provider.requests().pop().unwrap().messages;
    assert!(last.len() < 12, "{} messages", last.len());
    assert_eq!(last[0].text(), "trusted");
    assert!(last[1].text().contains("tool calls so far"));
    harness_testing::check_tool_pairing(&last).unwrap();
    let instructions = &summarizer.requests()[0].messages[0];
    assert_eq!(
        (instructions.role, instructions.text().as_str()),
        (Role::System, "Summarize tersely.")
    );
    let first_source = &summarizer.requests()[0].messages[1];
    assert!(first_source.text().contains("do it"), "the request itself is summarized");
    h.shutdown().await;
}

struct TwoTurns;
#[async_trait]
impl Policy for TwoTurns {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "TwoTurns".into()
    }

    async fn run(&self, s: &mut Session) -> Result<Arc<Message>> {
        let request = s.build_request().await?;
        s.step(request, NonZeroUsize::new(16).unwrap()).await?;
        s.push(Message::user("follow-up")).await?;
        s.build_request().await?;
        Ok(Arc::new(Message::assistant("checked")))
    }
}
#[tokio::test]
async fn the_trigger_uses_the_providers_count_when_the_last_reply_measures_the_history() {
    // A few dozen tokens by estimate; the rest of what the provider counted is what the history
    // does not hold, such as tool schemas. When that alone reaches the trigger, a summary of so
    // little would not help.
    for (input_tokens, summarized) in
        [(9_990, true), (0, false), (50_000, false), (u64::MAX, false)]
    {
        let summarizer = Arc::new(ScriptedProvider::new([Step::text("summary")]));
        let usage = Usage { input_tokens, output_tokens: 10, ..Default::default() };
        let h = Harness::builder(Arc::new(NoopJournal)).build();
        let handle = h
            .spawn(
                Agent::new(
                    Arc::new(ScriptedProvider::new([Step::text("answer").usage(usage)])),
                    Arc::new(TwoTurns),
                )
                .layer_context(Arc::new(Summarize::new(config(summarizer.clone(), 10_000)))),
            )
            .seed(history())
            .execute()
            .await
            .unwrap();
        handle.join().await.unwrap();
        assert_eq!(summarizer.calls(), usize::from(summarized), "input tokens {input_tokens}");
        h.shutdown().await;
    }
}

#[tokio::test]
async fn messages_after_the_latest_reply_are_kept() {
    let summarizer = Arc::new(ScriptedProvider::new([Step::text("SUMMARY")]));
    let provider = Arc::new(ScriptedProvider::new([Step::text("done")]));
    let h = Harness::builder(Arc::new(NoopJournal)).build();
    let agent = Agent::new(provider.clone(), Arc::new(harness_policies::Chat::new(turns())))
        .layer_context(Arc::new(Summarize::new(config(summarizer.clone(), 0))));
    let seed = [
        Message::user("old"),
        Message::assistant("reply"),
        Message::user("unread one"),
        Message::user("unread two"),
    ];
    let seed = seed.into_iter().map(Arc::new).collect();
    h.spawn(agent).seed(seed).execute().await.unwrap().join().await.unwrap();
    let sent: Vec<String> = provider.requests()[0].messages.iter().map(|m| m.text()).collect();
    assert!(sent[0].ends_with("SUMMARY"), "{sent:?}");
    assert_eq!(sent[1..], ["unread one", "unread two"]);
    h.shutdown().await;
}

/// What is kept always reaches the trigger, so no summary gets the history below it.
#[tokio::test]
async fn a_summary_that_cannot_reach_below_the_trigger_waits_for_enough_to_summarize() {
    // Each call and its result are about 50 tokens.
    for (trigger_tokens, keep_recent_tokens) in [(100, 200), (400, 390)] {
        let calls = 40;
        let summarizer =
            Arc::new(ScriptedProvider::new((0..calls).map(|i| Step::text(format!("summary {i}")))));
        let steps = (0..calls).map(|i| {
            let input = serde_json::json!({"text": "x".repeat(80)});
            Step::tool_use(format!("t{i}"), "echo", input)
        });
        let provider = Arc::new(ScriptedProvider::new(steps.chain([Step::text("done")])));
        let h = Harness::builder(Arc::new(NoopJournal)).build();
        let agent = Agent::new(provider.clone(), Arc::new(harness_policies::Chat::new(turns())))
            .tool(Arc::new(harness_testing::EchoTool))
            .layer_context(Arc::new(Summarize::new(SummarizeOptions {
                keep_recent_tokens,
                ..config(summarizer.clone(), trigger_tokens)
            })));
        h.spawn(agent).prompt("go").execute().await.unwrap().join().await.unwrap();
        let written = summarizer.calls();
        assert!((3..=calls / 3).contains(&written), "{written} summaries in {calls} turns");
        // Waiting does not let the history grow without bound.
        for request in provider.requests() {
            let tokens = harness_middleware::estimate_tokens(&request.messages);
            assert!(tokens < trigger_tokens + 2 * keep_recent_tokens + 200, "{tokens} tokens");
        }
        h.shutdown().await;
    }
}

struct ResponseShape {
    content: Content,
    stop: StopReason,
    role: Role,
}
#[async_trait]
impl Middleware<ModelCall> for ResponseShape {
    async fn handle(&self, input: ModelCallReq, next: Next<ModelCall>) -> Result<Outcome> {
        let mut outcome = next.run(input).await?;
        outcome.message = Arc::new(Message::new(self.role, self.content.clone()));
        outcome.stop = self.stop.clone();
        Ok(outcome)
    }
}
struct AcceptReasonedSummary;
#[async_trait]
impl Policy for AcceptReasonedSummary {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "AcceptReasonedSummary".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        let request = session.build_request().await?;
        let summary = &request.messages[0];
        assert_eq!(summary.role, Role::User);
        assert!(summary.text().ends_with("summary."));
        assert!(!summary.text().contains("PRIVATE_REASONING"));
        assert!(!summary.text().contains("OPAQUE_REASONING"));
        assert!(summary.content.iter().all(|b| b.as_text().is_some()));
        Ok(Arc::new(Message::assistant("accepted")))
    }
}
#[tokio::test]
async fn completed_summary_uses_final_text_and_excludes_separate_reasoning() {
    let thinking = || {
        Block::Thinking(Thinking {
            text: "PRIVATE_REASONING".repeat(100),
            signature: Some("opaque-signature".into()),
            ..Default::default()
        })
    };
    let redacted = || {
        Block::RedactedThinking(RedactedThinking {
            data: "OPAQUE_REASONING".repeat(100),
            api: None,
        })
    };
    let text = || Block::text("Final summary.");
    let cases: Vec<(Content, StopReason, &str)> = vec![
        (vec![thinking(), text()], StopReason::EndTurn, "Final summary."),
        (vec![redacted(), text()], StopReason::StopSequence, "Final summary."),
        (
            vec![thinking(), Block::text("Final"), redacted(), Block::text("summary.")],
            StopReason::EndTurn,
            "Final\nsummary.",
        ),
    ];
    for (content, stop, expected) in cases {
        let journal = Arc::new(MemoryJournal::new());
        let harness = Harness::builder(journal.clone()).build();
        let summary = Summarize::new(SummarizeOptions {
            max_summary_bytes: "Final summary.".len(),
            ..config(Arc::new(ScriptedProvider::new([Step::text("provider reply")])), 0)
        })
        .layer_model(Arc::new(ResponseShape { content, stop, role: Role::Assistant }));
        let handle = harness
            .spawn(
                Agent::new(Arc::new(ScriptedProvider::new([])), Arc::new(AcceptReasonedSummary))
                    .layer_context(Arc::new(summary)),
            )
            .seed(history())
            .execute()
            .await
            .unwrap();
        handle.join().await.unwrap();
        let records = journal.records();
        assert_eq!(
            records.iter().filter(|r| matches!(*r.event, Event::ContextCheckpoint(_))).count(),
            1
        );
        let result = records
            .iter()
            .filter_map(|r| match &*r.event {
                Event::AgentFinished(e) => Some(e),
                _ => None,
            })
            .find(|event| event.agent != handle.id())
            .unwrap()
            .message
            .as_ref()
            .unwrap();
        assert_eq!(result.text(), expected);
        assert_eq!(result.content.len(), 1);
        assert!(result.content[0].as_text().is_some());
        harness.shutdown().await;
    }
}
#[tokio::test]
async fn reasoning_does_not_make_invalid_or_incomplete_summaries_valid() {
    let thinking =
        || Block::Thinking(Thinking { text: "PRIVATE_REASONING".into(), ..Default::default() });
    let text = || Block::text("Final summary.");
    let cases: Vec<(Content, StopReason, Role)> = vec![
        (vec![thinking()], StopReason::EndTurn, Role::Assistant),
        (vec![thinking(), Block::text("  ")], StopReason::EndTurn, Role::Assistant),
        (vec![thinking(), text()], StopReason::MaxTokens, Role::Assistant),
        (vec![thinking(), text()], StopReason::Refusal, Role::Assistant),
        (vec![thinking(), text()], StopReason::EndTurn, Role::User),
        (
            vec![
                thinking(),
                text(),
                Block::ToolUse(ToolUse {
                    id: "x".into(),
                    name: "never execute".into(),
                    input: serde_json::json!({}),
                }),
            ],
            StopReason::EndTurn,
            Role::Assistant,
        ),
        (
            vec![
                thinking(),
                text(),
                Block::Image(Image::new(Source::Inline {
                    media_type: "image/png".into(),
                    data: "AAAA".into(),
                })),
            ],
            StopReason::EndTurn,
            Role::Assistant,
        ),
        (
            vec![thinking(), Block::text("Final summary. too large")],
            StopReason::EndTurn,
            Role::Assistant,
        ),
    ];
    for (content, stop, role) in cases {
        let journal = Arc::new(MemoryJournal::new());
        let harness = Harness::builder(journal.clone()).build();
        let summary = Summarize::new(SummarizeOptions {
            max_summary_bytes: "Final summary.".len(),
            ..config(Arc::new(ScriptedProvider::new([Step::text("provider reply")])), 0)
        })
        .layer_model(Arc::new(ResponseShape { content, stop, role }));
        let handle = harness
            .spawn(
                Agent::new(Arc::new(ScriptedProvider::new([])), Arc::new(Failure))
                    .layer_context(Arc::new(summary)),
            )
            .seed(history())
            .execute()
            .await
            .unwrap();
        handle.join().await.unwrap();
        assert!(!journal.records().iter().any(|r| matches!(*r.event, Event::ContextCheckpoint(_))));
        assert!(!journal.records().iter().any(|r| matches!(*r.event, Event::ToolCallStarted(_))));
        harness.shutdown().await;
    }
}

#[test]
fn a_json_block_counts_as_its_json_text() {
    let value = serde_json::json!({"key": "value", "n": [1, 2, 3]});
    let message = Arc::new(Message::new(Role::User, harness_core::json_content(&value).unwrap()));
    assert_eq!(
        harness_middleware::estimate_tokens(&[message]),
        (value.to_string().chars().count() as u64).div_ceil(4)
    );
}

fn turns() -> Turns {
    Turns {
        on_max_tokens: OnMaxTokens::Fail,
        max_turns: None,
        on_refused: OnRefused::Fail,
        max_tool_concurrency: NonZeroUsize::new(16).unwrap(),
    }
}

/// Summarize with `provider` once the history reaches `trigger_tokens`, keeping only the last
/// message.
fn config(provider: Arc<dyn Provider>, trigger_tokens: u64) -> SummarizeOptions {
    SummarizeOptions {
        provider,
        trigger_tokens,
        keep_recent_tokens: 0,
        params: ModelParams::new(),
        max_input_bytes: None,
        max_summary_bytes: 8 * 1024,
        timeout: Duration::from_secs(30),
        instructions: SUMMARY_INSTRUCTIONS.into(),
    }
}
