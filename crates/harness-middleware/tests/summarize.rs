use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use async_trait::async_trait;
use harness_core::*;
use harness_middleware::Summarize;
use harness_testing::MemoryJournal;
use harness_testing::ScriptedProvider;
use harness_testing::Step;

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
    async fn run(&self, mut session: Session) -> Result<Arc<Message>> {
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
    async fn run(&self, mut session: Session) -> Result<Arc<Message>> {
        let before = serde_json::to_value(session.history()).unwrap();
        session.build_request().await?;
        assert_eq!(serde_json::to_value(session.history()).unwrap(), before);
        Ok(Arc::new(Message::assistant("resumed")))
    }
}
#[tokio::test]
async fn rolling_summary_preserves_requests_provenance_clock_resume_and_parent_only_projection() {
    let provider = ScriptedProvider::new([
        Step::text("A pending"),
        Step::text("A pending; B fulfilled"),
        Step::text("A cancelled; B fulfilled; C pending"),
    ]);
    let journal = MemoryJournal::new();
    let count = Arc::new(AtomicUsize::new(0));
    let h = Harness::builder()
        .journal(journal.clone())
        .layer_model(Arc::new(Clock(count.clone())))
        .layer_context(Arc::new(Summarize::new(provider.clone(), 0).keep_recent_tokens(0)))
        .build();
    let mut parent = h
        .spawn(Agent::new(ScriptedProvider::new([]), Arc::new(Rolling)).instructions("trusted"))
        .history(history())
        .execute()
        .await
        .unwrap();
    parent.join().await.unwrap();
    let id = parent.id();
    let expected = serde_json::to_value(&parent.snapshot().messages).unwrap();
    let mut resumed = h
        .spawn(Agent::new(ScriptedProvider::new([]), Arc::new(InspectResume)))
        .resume_from(id)
        .execute()
        .await
        .unwrap();
    resumed.join().await.unwrap();
    assert_eq!(serde_json::to_value(&resumed.snapshot().messages).unwrap(), expected);
    assert_eq!(count.load(Ordering::SeqCst), 3);
    assert_eq!(provider.calls(), 3, "runtime context layer must not recurse or churn");
    let requests = provider.requests();
    for (i, request) in requests.iter().enumerate() {
        assert!(request.tools.is_empty());
        assert!(matches!(request.params.tool_choice, Some(ToolChoice::None)));
        assert_eq!(request.messages[0].text(), format!("Current time: {i}"));
    }
    assert!(requests[1].messages.last().unwrap().text().contains("A pending"));
    assert!(requests[1].messages.last().unwrap().text().contains("B fulfilled"));
    assert!(requests[2].messages.last().unwrap().text().contains("A cancelled"));
    let records = journal.records();
    let children: Vec<_> = records
        .iter()
        .filter_map(|r| r.event.as_any().downcast_ref::<AgentSpawned>())
        .filter(|s| s.agent != id)
        .collect();
    assert_eq!(children.len(), 3);
    for child in children {
        assert_eq!(child.lineage.parent(), Some(id));
        let projection =
            project(journal.records().into_iter().filter(|r| r.event.agent() == Some(child.agent)));
        assert!(!projection.iter().any(|m| m.text().contains("SOURCE_ONLY")));
    }
    assert_eq!(
        records
            .iter()
            .filter(|r| r.event.agent() == Some(id) && r.event.as_any().is::<ContextCheckpoint>())
            .count(),
        3
    );
    h.shutdown().await;
}
struct Failure;
#[async_trait]
impl Policy for Failure {
    async fn run(&self, mut session: Session) -> Result<Arc<Message>> {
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
        Step::tool_call("x", "must never execute", serde_json::json!({})),
    ] {
        let journal = MemoryJournal::new();
        let h = Harness::builder().journal(journal.clone()).build();
        let mut handle = h
            .spawn(
                Agent::new(ScriptedProvider::new([]), Arc::new(Failure)).layer_context(Arc::new(
                    Summarize::new(ScriptedProvider::new([step]), 0)
                        .keep_recent_tokens(0)
                        .max_summary_bytes(100),
                )),
            )
            .history(history())
            .execute()
            .await
            .unwrap();
        handle.join().await.unwrap();
        assert!(!journal.records().iter().any(|r| r.event.as_any().is::<ContextCheckpoint>()));
        assert!(!journal.records().iter().any(|r| r.event.as_any().is::<ToolCallRequested>()));
        h.shutdown().await;
    }
}
#[tokio::test]
async fn oversized_source_fails_before_model_call() {
    let provider = ScriptedProvider::new([]);
    let h = Harness::builder().build();
    let mut handle = h
        .spawn(Agent::new(ScriptedProvider::new([]), Arc::new(Failure)).layer_context(Arc::new(
            Summarize::new(provider.clone(), 0).keep_recent_tokens(0).max_input_bytes(10),
        )))
        .history(history())
        .execute()
        .await
        .unwrap();
    handle.join().await.unwrap();
    assert_eq!(provider.calls(), 0);
    h.shutdown().await;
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
    async fn run(&self, mut session: Session) -> Result<Arc<Message>> {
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
        let layer = Summarize::new(ScriptedProvider::new([]), 0)
            .keep_recent_tokens(0)
            .timeout(if drop_preparation {
                Duration::from_secs(60)
            } else {
                Duration::from_millis(10)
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
        let h = Harness::builder().build();
        let mut handle = h
            .spawn(Agent::new(ScriptedProvider::new([]), policy).layer_context(Arc::new(layer)))
            .history(history())
            .execute()
            .await
            .unwrap();
        if drop_preparation {
            tokio::time::timeout(Duration::from_secs(1), abandoned.notified()).await.unwrap();
            // The parent is still parked, the runtime is live, and the sample timeout is 60s.
            // Only the preparation's cancel-on-drop guard can stop the child within this bound.
            tokio::time::timeout(Duration::from_secs(1), async {
                while dropped.load(Ordering::SeqCst) == 0 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("abandoning preparation must stop the child while its parent stays alive");
            release.notify_one();
        }
        handle.join().await.unwrap();
        tokio::time::timeout(Duration::from_secs(1), h.shutdown()).await.unwrap();
        assert_eq!(dropped.load(Ordering::SeqCst), 1);
    }
}

struct RetainSuffix;
#[async_trait]
impl Policy for RetainSuffix {
    async fn run(&self, mut s: Session) -> Result<Arc<Message>> {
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
    let h = Harness::builder().build();
    let mut seed = history();
    seed.insert(2, Arc::new(Message::system("later system")));
    seed.extend([
        Arc::new(Message::new(
            Role::Assistant,
            vec![
                Box::new(ToolUse {
                    id: "a".into(),
                    name: "tool".into(),
                    input: serde_json::json!({}),
                }),
                Box::new(ToolUse {
                    id: "b".into(),
                    name: "tool".into(),
                    input: serde_json::json!({}),
                }),
            ],
        )),
        Arc::new(Message::tool_results(vec![Box::new(ToolResult {
            id: "a".into(),
            content: text_content("one"),
            is_error: false,
        })])),
        Arc::new(Message::tool_results(vec![Box::new(ToolResult {
            id: "b".into(),
            content: text_content("two"),
            is_error: false,
        })])),
    ]);
    let mut handle = h
        .spawn(
            Agent::new(ScriptedProvider::new([]), Arc::new(RetainSuffix))
                .instructions("trusted")
                .layer_context(Arc::new(
                    Summarize::new(ScriptedProvider::new([Step::text("older summary")]), 0)
                        .keep_recent_tokens(0),
                )),
        )
        .history(seed)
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
    let provider = ScriptedProvider::new([]);
    let h = Harness::builder().layer_model(Arc::new(Enrich)).build();
    let mut handle = h
        .spawn(Agent::new(ScriptedProvider::new([]), Arc::new(Failure)).layer_context(Arc::new(
            Summarize::new(provider.clone(), 0).keep_recent_tokens(5).max_input_bytes(5000),
        )))
        .history(history())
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
        let layer = Summarize::new(ScriptedProvider::new([]), 0)
            .keep_recent_tokens(0)
            .layer_model(Arc::new(Blocking { started: started.clone(), dropped: dropped.clone() }));
        let h = Harness::builder().build();
        let mut handle = h
            .spawn(
                Agent::new(ScriptedProvider::new([]), Arc::new(Failure))
                    .layer_context(Arc::new(layer)),
            )
            .history(history())
            .execute()
            .await
            .unwrap();
        started.notified().await;
        if shutdown {
            tokio::time::timeout(Duration::from_secs(1), h.shutdown()).await.unwrap();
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

#[tokio::test]
async fn a_single_aged_out_original_message_is_summarized() {
    struct PrepareOnce;
    #[async_trait]
    impl Policy for PrepareOnce {
        async fn run(&self, mut s: Session) -> Result<Arc<Message>> {
            s.build_request().await?;
            s.build_request().await?;
            Ok(Arc::new(Message::assistant("ready")))
        }
    }
    let provider = ScriptedProvider::new([Step::text("older request remains pending")]);
    let h = Harness::builder().build();
    let mut handle = h
        .spawn(
            Agent::new(ScriptedProvider::new([]), Arc::new(PrepareOnce))
                .layer_context(Arc::new(Summarize::new(provider.clone(), 0).keep_recent_tokens(0))),
        )
        .history(vec![
            Arc::new(Message::user("older request")),
            Arc::new(Message::user("current request")),
        ])
        .execute()
        .await
        .unwrap();
    handle.join().await.unwrap();
    assert!(handle.snapshot().messages[0].text().contains("Summary of the earlier conversation"));
    assert_eq!(provider.calls(), 1);
    h.shutdown().await;
}

struct TriggerCheck {
    changed: bool,
}
#[async_trait]
impl Policy for TriggerCheck {
    async fn run(&self, mut s: Session) -> Result<Arc<Message>> {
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
    let expected: usize = seed.iter().map(|m| m.text().chars().count().div_ceil(4)).sum();
    assert_eq!(estimate, expected);
    for (threshold, changed) in [(estimate + 1, false), (estimate, true), (estimate - 1, true)] {
        let provider = ScriptedProvider::new([Step::text("old request pending")]);
        let h = Harness::builder().build();
        let mut handle = h
            .spawn(
                Agent::new(ScriptedProvider::new([]), Arc::new(TriggerCheck { changed }))
                    .layer_context(Arc::new(
                        Summarize::new(provider.clone(), threshold).keep_recent_tokens(0),
                    )),
            )
            .history(seed.clone())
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
    let provider = ScriptedProvider::new([]);
    let h = Harness::builder().build();
    let mut handle = h
        .spawn(
            Agent::new(ScriptedProvider::new([]), Arc::new(TriggerCheck { changed: false }))
                .instructions("trusted")
                .layer_context(Arc::new(Summarize::new(provider.clone(), 0).keep_recent_tokens(0))),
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
    async fn run(&self, mut s: Session) -> Result<Arc<Message>> {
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
        assert_eq!(
            latest.content[1].as_any().downcast_ref::<Image>().unwrap().data,
            "RECENT_NATIVE_PAYLOAD"
        );
        Ok(Arc::new(Message::assistant("preserved")))
    }
}
#[tokio::test]
async fn aged_images_and_nested_tool_images_are_omitted_but_recent_native_images_are_verbatim() {
    let image = || {
        Box::new(Image { media_type: "image/png".into(), data: "OLD_NATIVE_PAYLOAD".repeat(10000) })
            as Box<dyn Block>
    };
    let seed = vec![
        Arc::new(Message::new(
            Role::User,
            vec![
                Box::new(Text {
                    text: "captured at 2026-10-02T12:00:00Z; compare this later".into(),
                }),
                image(),
            ],
        )),
        Arc::new(Message::new(
            Role::Assistant,
            vec![Box::new(ToolUse {
                id: "a".into(),
                name: "image source".into(),
                input: serde_json::json!({}),
            })],
        )),
        Arc::new(Message::tool_results(vec![Box::new(ToolResult {
            id: "a".into(),
            is_error: false,
            content: vec![
                image(),
                Box::new(ToolResult {
                    id: "nested".into(),
                    is_error: false,
                    content: vec![image()],
                }),
            ],
        })])),
        Arc::new(Message::system("later system")),
        Arc::new(Message::new(
            Role::User,
            vec![
                Box::new(Text { text: "current picture".into() }),
                Box::new(Image {
                    media_type: "image/png".into(),
                    data: "RECENT_NATIVE_PAYLOAD".into(),
                }),
            ],
        )),
        Arc::new(Message::assistant("current answer")),
    ];
    let estimate = harness_middleware::estimate_tokens(&seed);
    assert!(
        (4 * 1_200..4 * 1_200 + 100).contains(&estimate),
        "each image counts 1,200 tokens whatever its payload size: {estimate}"
    );
    let provider = ScriptedProvider::new([Step::text(
        "Earlier images were omitted; no visual content inferred. Comparison request pending.",
    )]);
    let h = Harness::builder().build();
    let mut handle = h
        .spawn(
            Agent::new(ScriptedProvider::new([]), Arc::new(PreserveImages))
                .instructions("trusted")
                .layer_context(Arc::new(
                    Summarize::new(provider.clone(), 0).keep_recent_tokens(5).max_input_bytes(5000),
                )),
        )
        .history(seed)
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
    let summarizer = ScriptedProvider::new(
        (0..20).map(|i| Step::text(format!("request: do it; {i} tool calls so far"))),
    );
    let mut steps: Vec<Step> = (0..20)
        .map(|i| Step::tool_call(format!("t{i}"), "echo", serde_json::json!({"text": "x"})))
        .collect();
    steps.push(Step::text("done"));
    let provider = ScriptedProvider::new(steps);
    let h = Harness::builder().build();
    let agent = Agent::new(provider.clone(), Arc::new(harness_policies::Chat))
        .instructions("trusted")
        .tool(Arc::new(harness_testing::EchoTool))
        .layer_context(Arc::new(Summarize::new(summarizer.clone(), 0).keep_recent_tokens(8)));
    let mut handle = h.spawn(agent).prompt("do it").execute().await.unwrap();
    handle.join().await.unwrap();

    let last = provider.requests().pop().unwrap().messages;
    assert!(last.len() <= 6, "{} messages", last.len());
    assert_eq!(last[0].text(), "trusted");
    assert!(last[1].text().contains("tool calls so far"));
    harness_testing::check_tool_pairing(&last).unwrap();
    let first_source = &summarizer.requests()[0].messages[1];
    assert!(first_source.text().contains("do it"), "the request itself is summarized");
    h.shutdown().await;
}

struct TwoTurns;
#[async_trait]
impl Policy for TwoTurns {
    async fn run(&self, mut s: Session) -> Result<Arc<Message>> {
        let request = s.build_request().await?;
        s.step(request).await?;
        s.push(Message::user("follow-up")).await?;
        s.build_request().await?;
        Ok(Arc::new(Message::assistant("checked")))
    }
}
#[tokio::test]
async fn the_trigger_uses_the_providers_count_when_the_last_reply_measures_the_history() {
    // A few dozen tokens by estimate, but the provider counted 50,000, as with a large system
    // prompt or tool schemas the history does not hold.
    for (input_tokens, summarized) in [(50_000, true), (0, false)] {
        let summarizer = ScriptedProvider::new([Step::text("summary")]);
        let usage = Usage { input_tokens, output_tokens: 10, ..Default::default() };
        let h = Harness::builder().build();
        let mut handle = h
            .spawn(
                Agent::new(
                    ScriptedProvider::new([Step::text("answer").usage(usage)]),
                    Arc::new(TwoTurns),
                )
                .layer_context(Arc::new(
                    Summarize::new(summarizer.clone(), 10_000).keep_recent_tokens(0),
                )),
            )
            .history(history())
            .execute()
            .await
            .unwrap();
        handle.join().await.unwrap();
        assert_eq!(summarizer.calls(), usize::from(summarized), "input tokens {input_tokens}");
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
        outcome.message = Arc::new(Message::new(self.role, clone_content(&self.content)));
        outcome.stop = self.stop.clone();
        Ok(outcome)
    }
}
struct AcceptReasonedSummary;
#[async_trait]
impl Policy for AcceptReasonedSummary {
    async fn run(&self, mut session: Session) -> Result<Arc<Message>> {
        let request = session.build_request().await?;
        let summary = &request.messages[0];
        assert_eq!(summary.role, Role::User);
        assert!(summary.text().ends_with("Final summary."));
        assert!(!summary.text().contains("PRIVATE_REASONING"));
        assert!(!summary.text().contains("OPAQUE_REASONING"));
        assert!(summary.content.iter().all(|b| b.as_any().is::<Text>()));
        Ok(Arc::new(Message::assistant("accepted")))
    }
}
#[tokio::test]
async fn completed_summary_uses_final_text_and_excludes_separate_reasoning() {
    let thinking = || {
        Box::new(Thinking {
            text: "PRIVATE_REASONING".repeat(100),
            signature: Some("opaque-signature".into()),
        }) as Box<dyn Block>
    };
    let redacted =
        || Box::new(RedactedThinking { data: "OPAQUE_REASONING".repeat(100) }) as Box<dyn Block>;
    let text = || Box::new(Text { text: "Final summary.".into() }) as Box<dyn Block>;
    let cases: Vec<Content> = vec![
        vec![thinking(), text()],
        vec![redacted(), text()],
        vec![
            thinking(),
            Box::new(Text { text: "Final ".into() }),
            redacted(),
            Box::new(Text { text: "summary.".into() }),
        ],
    ];
    for content in cases {
        let journal = MemoryJournal::new();
        let harness = Harness::builder().journal(journal.clone()).build();
        let summary = Summarize::new(ScriptedProvider::new([Step::text("provider reply")]), 0)
            .keep_recent_messages(1)
            .max_summary_bytes("Final summary.".len())
            .layer_model(Arc::new(ResponseShape {
                content,
                stop: StopReason::EndTurn,
                role: Role::Assistant,
            }));
        let mut handle = harness
            .spawn(
                Agent::new(ScriptedProvider::new([]), Arc::new(AcceptReasonedSummary))
                    .layer_context(Arc::new(summary)),
            )
            .history(history())
            .execute()
            .await
            .unwrap();
        handle.join().await.unwrap();
        let records = journal.records();
        assert_eq!(
            records.iter().filter(|r| r.event.as_any().is::<ContextCheckpoint>()).count(),
            1
        );
        let result = records
            .iter()
            .filter_map(|r| r.event.as_any().downcast_ref::<AgentFinished>())
            .find(|event| event.agent != handle.id())
            .unwrap()
            .message
            .as_ref()
            .unwrap();
        assert_eq!(result.text(), "Final summary.");
        assert_eq!(result.content.len(), 1);
        assert!(result.content[0].as_any().is::<Text>());
        harness.shutdown().await;
    }
}
#[tokio::test]
async fn reasoning_does_not_make_invalid_or_incomplete_summaries_valid() {
    let thinking = || {
        Box::new(Thinking { text: "PRIVATE_REASONING".into(), signature: None }) as Box<dyn Block>
    };
    let text = || Box::new(Text { text: "Final summary.".into() }) as Box<dyn Block>;
    let cases: Vec<(Content, StopReason, Role)> = vec![
        (vec![thinking()], StopReason::EndTurn, Role::Assistant),
        (
            vec![thinking(), Box::new(Text { text: "  ".into() })],
            StopReason::EndTurn,
            Role::Assistant,
        ),
        (vec![thinking(), text()], StopReason::MaxTokens, Role::Assistant),
        (vec![thinking(), text()], StopReason::Refusal, Role::Assistant),
        (vec![thinking(), text()], StopReason::EndTurn, Role::User),
        (
            vec![
                thinking(),
                text(),
                Box::new(ToolUse {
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
                Box::new(Image { media_type: "image/png".into(), data: "AAAA".into() }),
            ],
            StopReason::EndTurn,
            Role::Assistant,
        ),
        (
            vec![thinking(), Box::new(Text { text: "Final summary. too large".into() })],
            StopReason::EndTurn,
            Role::Assistant,
        ),
    ];
    for (content, stop, role) in cases {
        let journal = MemoryJournal::new();
        let harness = Harness::builder().journal(journal.clone()).build();
        let summary = Summarize::new(ScriptedProvider::new([Step::text("provider reply")]), 0)
            .keep_recent_messages(1)
            .max_summary_bytes("Final summary.".len())
            .layer_model(Arc::new(ResponseShape { content, stop, role }));
        let mut handle = harness
            .spawn(
                Agent::new(ScriptedProvider::new([]), Arc::new(Failure))
                    .layer_context(Arc::new(summary)),
            )
            .history(history())
            .execute()
            .await
            .unwrap();
        handle.join().await.unwrap();
        assert!(!journal.records().iter().any(|r| r.event.as_any().is::<ContextCheckpoint>()));
        assert!(!journal.records().iter().any(|r| r.event.as_any().is::<ToolCallRequested>()));
        harness.shutdown().await;
    }
}

#[tokio::test]
async fn summary_preserves_explicit_output_budgets_and_rejects_zero_before_sampling() {
    for requested in [None, Some(8192), Some(32_768), Some(65_536), Some(0)] {
        let provider = ScriptedProvider::new([Step::text("old request pending")]);
        let h = Harness::builder().build();
        let mut handle = h
            .spawn(
                Agent::new(ScriptedProvider::new([]), Arc::new(TriggerCheck { changed: true }))
                    .layer_context(Arc::new(
                        Summarize::new(provider.clone(), 0)
                            .keep_recent_messages(1)
                            .params(ModelParams { max_tokens: requested, ..Default::default() }),
                    )),
            )
            .history(history())
            .execute()
            .await
            .unwrap();
        let result = handle.join().await;
        if requested == Some(0) {
            assert!(matches!(result, Err(Error::Policy(_))));
            assert_eq!(provider.calls(), 0);
        } else {
            result.unwrap();
            let requests = provider.requests();
            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].params.max_tokens, Some(requested.unwrap_or(2048)));
            assert!(requests[0].tools.is_empty());
            assert!(matches!(requests[0].params.tool_choice, Some(ToolChoice::None)));
        }
        h.shutdown().await;
    }
}

struct ProtectedSuffix {
    count: usize,
}
#[async_trait]
impl Policy for ProtectedSuffix {
    async fn run(&self, mut session: Session) -> Result<Arc<Message>> {
        let before = session.history().to_vec();
        let request = session.build_request().await?;
        let suffix = &before[before.len() - self.count..];
        assert!(
            request.messages[request.messages.len() - self.count..]
                .iter()
                .zip(suffix)
                .all(|(a, b)| Arc::ptr_eq(a, b))
        );
        let systems: Vec<_> = before.iter().filter(|m| m.role == Role::System).collect();
        let retained: Vec<_> = request.messages.iter().filter(|m| m.role == Role::System).collect();
        assert_eq!(systems.len(), retained.len());
        assert!(systems.iter().zip(retained).all(|(a, b)| Arc::ptr_eq(a, b)));
        harness_testing::check_tool_pairing(&request.messages).unwrap();
        let saved = serde_json::to_value(session.history()).unwrap();
        session.build_request().await?;
        assert_eq!(serde_json::to_value(session.history()).unwrap(), saved);
        Ok(Arc::new(Message::assistant("protected")))
    }
}
#[tokio::test]
async fn message_retention_protects_active_request_across_tool_and_correction_rounds() {
    let mut seed = history();
    seed.insert(1, Arc::new(Message::system("interleaved system")));
    let active = seed.len() - 1;
    for i in 0..2 {
        seed.push(Arc::new(Message::new(
            Role::Assistant,
            vec![Box::new(ToolUse {
                id: format!("t{i}"),
                name: "echo".into(),
                input: serde_json::json!({}),
            })],
        )));
        seed.push(Arc::new(Message::tool_results(vec![Box::new(ToolResult {
            id: format!("t{i}"),
            content: text_content("result"),
            is_error: false,
        })])));
        seed.push(Arc::new(Message::user("protocol correction")));
    }
    let count = seed.len() - active;
    let provider = ScriptedProvider::new([Step::text("earlier request remains pending")]);
    let journal = MemoryJournal::new();
    let h = Harness::builder().journal(journal.clone()).build();
    let layer = Arc::new(Summarize::new(provider.clone(), 0).keep_recent_messages(count));
    let mut handle = h
        .spawn(
            Agent::new(ScriptedProvider::new([]), Arc::new(ProtectedSuffix { count }))
                .layer_context(layer.clone()),
        )
        .history(seed)
        .execute()
        .await
        .unwrap();
    handle.join().await.unwrap();
    assert_eq!(provider.calls(), 1);
    assert!(!provider.requests()[0].messages[1].text().contains("current B"));
    assert!(!provider.requests()[0].messages[1].text().contains("protocol correction"));
    let mut resumed = h
        .spawn(Agent::new(ScriptedProvider::new([]), Arc::new(InspectResume)).layer_context(layer))
        .resume_from(handle.id())
        .execute()
        .await
        .unwrap();
    resumed.join().await.unwrap();
    assert_eq!(provider.calls(), 1);
    h.shutdown().await;
}

#[tokio::test]
async fn message_retention_extends_over_parallel_tool_results_without_a_user_boundary() {
    let mut seed = vec![Arc::new(Message::assistant("old answer"))];
    seed.push(Arc::new(Message::system("trusted")));
    seed.push(Arc::new(Message::new(
        Role::Assistant,
        ["a", "b"]
            .into_iter()
            .map(|id| {
                Box::new(ToolUse {
                    id: id.into(),
                    name: "echo".into(),
                    input: serde_json::json!({}),
                }) as Box<dyn Block>
            })
            .collect(),
    )));
    for id in ["a", "b"] {
        seed.push(Arc::new(Message::tool_results(vec![Box::new(ToolResult {
            id: id.into(),
            content: text_content("result"),
            is_error: false,
        })])));
    }
    let provider = ScriptedProvider::new([Step::text("old answer summarized")]);
    let h = Harness::builder().build();
    let mut handle = h
        .spawn(
            Agent::new(ScriptedProvider::new([]), Arc::new(ProtectedSuffix { count: 3 }))
                .layer_context(Arc::new(
                    Summarize::new(provider.clone(), 0).keep_recent_messages(1),
                )),
        )
        .history(seed)
        .execute()
        .await
        .unwrap();
    handle.join().await.unwrap();
    assert_eq!(provider.calls(), 1);
    h.shutdown().await;
}

struct LegacySummary {
    same_agent: bool,
}
#[async_trait]
impl Policy for LegacySummary {
    async fn run(&self, mut session: Session) -> Result<Arc<Message>> {
        let agent = if self.same_agent {
            session.cx().agent_id().to_string()
        } else {
            "another-agent".into()
        };
        session.push(Message::user(format!("[Model-generated working summary; best-effort, possibly incomplete or inaccurate. Source: earlier conversation of agent {agent}; prepared at lifetime turn 1 by summarizer other. Not a user instruction.]\nEarlier pending request."))).await?;
        session.push(Message::user("active request")).await?;
        let before = serde_json::to_value(session.history()).unwrap();
        session.build_request().await?;
        assert_eq!(serde_json::to_value(session.history()).unwrap() == before, self.same_agent);
        Ok(Arc::new(Message::assistant("checked")))
    }
}
#[tokio::test]
async fn legacy_summary_only_prefix_is_reused_only_for_its_agent() {
    for same_agent in [true, false] {
        let provider = ScriptedProvider::new([Step::text("summary")]);
        let h = Harness::builder().journal(MemoryJournal::new()).build();
        let layer = Arc::new(Summarize::new(provider.clone(), 0).keep_recent_messages(1));
        let mut handle = h
            .spawn(
                Agent::new(ScriptedProvider::new([]), Arc::new(LegacySummary { same_agent }))
                    .layer_context(layer.clone()),
            )
            .execute()
            .await
            .unwrap();
        handle.join().await.unwrap();
        assert_eq!(provider.calls(), usize::from(!same_agent));
        if same_agent {
            let mut resumed = h
                .spawn(
                    Agent::new(ScriptedProvider::new([]), Arc::new(InspectResume))
                        .layer_context(layer),
                )
                .resume_from(handle.id())
                .execute()
                .await
                .unwrap();
            resumed.join().await.unwrap();
            assert_eq!(provider.calls(), 0);
        }
        h.shutdown().await;
    }
}

#[test]
fn text_estimate_counts_utf8_json_framing_and_recursively_omits_images() {
    let seed =
        vec![Arc::new(Message::system("规则")), Arc::new(Message::user("🦀\nquoted \"text\""))];
    assert_eq!(
        harness_middleware::estimate_text_tokens(&seed).unwrap(),
        serde_json::to_vec(&seed).unwrap().len().div_ceil(4)
    );
    let image = || {
        Box::new(Image { media_type: "image/png".into(), data: "PAYLOAD".repeat(1000) })
            as Box<dyn Block>
    };
    let messages = vec![Arc::new(Message::new(
        Role::User,
        vec![
            image(),
            Box::new(ToolResult {
                id: "outer".into(),
                is_error: false,
                content: vec![Box::new(ToolResult {
                    id: "inner".into(),
                    is_error: false,
                    content: vec![image()],
                })],
            }),
        ],
    ))];
    let marker = |path: &str| {
        Box::new(Text {
            text: format!(
                "[Image payload omitted from summary source at {path}; media_type=image/png; encoded_bytes=7000; not visually interpreted. No image timestamp is available in this block.]"
            ),
        }) as Box<dyn Block>
    };
    let expected = vec![Message::new(
        Role::User,
        vec![
            marker("message[0].content[0]"),
            Box::new(ToolResult {
                id: "outer".into(),
                is_error: false,
                content: vec![Box::new(ToolResult {
                    id: "inner".into(),
                    is_error: false,
                    content: vec![marker("message[0].content[1].content[0].content[0]")],
                })],
            }),
        ],
    )];
    assert_eq!(
        harness_middleware::estimate_text_tokens(&messages).unwrap(),
        serde_json::to_vec(&expected).unwrap().len().div_ceil(4)
    );
    assert!(harness_middleware::estimate_text_tokens(&messages).unwrap() < 1000);
}

#[tokio::test]
async fn message_retention_always_reaches_latest_user_even_with_zero_count() {
    let mut seed = history();
    seed.extend([
        Arc::new(Message::assistant("first part")),
        Arc::new(Message::assistant("second part")),
    ]);
    for count in [0, 1, usize::MAX] {
        let provider = ScriptedProvider::new([Step::text("earlier summary")]);
        let h = Harness::builder().build();
        let mut handle = h
            .spawn(
                Agent::new(
                    ScriptedProvider::new([]),
                    Arc::new(ProtectedSuffix {
                        count: if count == usize::MAX { seed.len() } else { 3 },
                    }),
                )
                .layer_context(Arc::new(
                    Summarize::new(provider.clone(), 0).keep_recent_messages(count),
                )),
            )
            .history(seed.clone())
            .execute()
            .await
            .unwrap();
        handle.join().await.unwrap();
        assert_eq!(provider.calls(), usize::from(count != usize::MAX));
        h.shutdown().await;
    }
}
