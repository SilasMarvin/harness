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

struct KeepUserTurn(Arc<ScriptedProvider>);
#[async_trait]
impl Policy for KeepUserTurn {
    async fn run(&self, mut s: Session) -> Result<Arc<Message>> {
        let current = s.history().last().unwrap().clone();
        let systems: Vec<_> =
            s.history().iter().filter(|m| m.role == Role::System).cloned().collect();
        for _ in 0..3 {
            let turn = s.cx().turn();
            let start = s.history().iter().rposition(|m| Arc::ptr_eq(m, &current)).unwrap();
            let suffix = s.history()[start..].to_vec();
            let request = s.build_request().await?;
            assert_eq!(s.cx().turn(), turn, "compaction does not reset lifetime turns");
            let start = request.messages.len() - suffix.len();
            assert!(request.messages[start..].iter().zip(&suffix).all(|(a, b)| Arc::ptr_eq(a, b)));
            assert!(systems.iter().all(|system| {
                request.messages.iter().any(|message| Arc::ptr_eq(message, system))
            }));
            harness_testing::check_tool_pairing(&request.messages).unwrap();
            let out = s.call(request).await?;
            if !out.tool_uses().is_empty() {
                assert!(matches!(s.build_request().await, Err(Error::UnansweredToolUses(_))));
                assert_eq!(self.0.calls(), 1, "no compaction while a tool cycle is open");
                s.dispatch().await?;
            }
        }
        let before = serde_json::to_value(s.history()).unwrap();
        s.build_request().await?;
        assert_eq!(serde_json::to_value(s.history()).unwrap(), before);
        assert_eq!(self.0.calls(), 1, "a retained long turn does not churn its summary");
        assert_eq!(s.cx().turn(), 4);
        Ok(s.last_assistant().unwrap())
    }
}

#[tokio::test]
async fn latest_user_retains_whole_tool_turn_and_native_images_until_next_request_then_resumes() {
    let summarizer = ScriptedProvider::new([
        Step::text("earlier request acknowledged"),
        Step::text("current request completed with three tool results"),
    ]);
    let provider = ScriptedProvider::new([
        Step::tool_calls([
            ("a", "echo", serde_json::json!({"text": "one"})),
            ("b", "echo", serde_json::json!({"text": "two"})),
        ]),
        Step::tool_call("c", "echo", serde_json::json!({"text": "three"})),
        Step::text("completed"),
    ]);
    let journal = MemoryJournal::new();
    let h = Harness::builder().journal(journal.clone()).build();
    let layer =
        Arc::new(Summarize::new(summarizer.clone(), 0).keep_recent_tokens(0).keep_latest_user());
    let current = Arc::new(Message::new(
        Role::User,
        vec![
            Box::new(Text { text: "CURRENT_REQUEST".into() }),
            Box::new(Image { media_type: "image/png".into(), data: "CURRENT_IMAGE".into() }),
        ],
    ));
    let mut handle = h
        .spawn(
            Agent::new(provider.clone(), Arc::new(KeepUserTurn(summarizer.clone())))
                .instructions("trusted")
                .tool(Arc::new(harness_testing::EchoTool))
                .layer_context(layer.clone()),
        )
        .history(vec![
            Arc::new(Message::user("old request")),
            Arc::new(Message::assistant("old acknowledgement")),
            Arc::new(Message::system("later system")),
            current,
        ])
        .execute()
        .await
        .unwrap();
    handle.join().await.unwrap();
    let id = handle.id();
    assert_eq!(provider.calls(), 3);
    assert_eq!(summarizer.calls(), 1);
    assert!(!summarizer.requests()[0].messages[1].text().contains("CURRENT_REQUEST"));
    assert_eq!(handle.snapshot().turn, 4);
    h.shutdown().await;

    let h = Harness::builder().journal(journal.clone()).build();
    let mut resumed = h
        .spawn(
            Agent::new(
                ScriptedProvider::new([Step::text("next answer")]),
                Arc::new(harness_policies::Chat),
            )
            .layer_context(layer.clone()),
        )
        .resume_from(id)
        .prompt("next request")
        .execute()
        .await
        .unwrap();
    assert_eq!(resumed.join().await.unwrap().text(), "next answer");
    assert_eq!(summarizer.calls(), 2);
    assert_eq!(resumed.snapshot().turn, 5);
    assert!(!resumed.snapshot().messages.iter().any(|m| m.text() == "CURRENT_REQUEST"));
    let source = summarizer.requests()[1].messages[1].text();
    assert!(source.contains("CURRENT_REQUEST"));
    assert!(source.contains("completed"));
    assert!(!source.contains("CURRENT_IMAGE"));
    assert!(!source.contains("next request"));
    let expected = serde_json::to_value(&resumed.snapshot().messages).unwrap();
    h.shutdown().await;

    let h = Harness::builder().journal(journal.clone()).build();
    let mut resumed = h
        .spawn(Agent::new(ScriptedProvider::new([]), Arc::new(InspectResume)).layer_context(layer))
        .resume_from(id)
        .execute()
        .await
        .unwrap();
    resumed.join().await.unwrap();
    assert_eq!(serde_json::to_value(&resumed.snapshot().messages).unwrap(), expected);
    assert_eq!(resumed.snapshot().turn, 5);
    assert_eq!(summarizer.calls(), 2);
    assert_eq!(
        journal
            .records()
            .iter()
            .filter(|r| {
                r.event.agent() == Some(id) && r.event.as_any().is::<ContextCheckpoint>()
            })
            .count(),
        2
    );
    h.shutdown().await;
}

struct PrepareOnly;
#[async_trait]
impl Policy for PrepareOnly {
    async fn run(&self, mut s: Session) -> Result<Arc<Message>> {
        s.build_request().await?;
        Ok(Arc::new(Message::assistant("checked")))
    }
}

#[tokio::test]
async fn latest_user_does_not_shorten_token_suffix_and_no_user_uses_token_suffix() {
    for has_user in [true, false] {
        let summarizer = ScriptedProvider::new([Step::text("summary")]);
        let h = Harness::builder().build();
        let seed: Vec<_> = if has_user {
            history()
        } else {
            vec![Arc::new(Message::assistant("old")), Arc::new(Message::assistant("recent"))]
        };
        let mut handle = h
            .spawn(
                Agent::new(ScriptedProvider::new([]), Arc::new(PrepareOnly)).layer_context(
                    Arc::new(
                        Summarize::new(summarizer.clone(), 0)
                            .keep_recent_tokens(if has_user { usize::MAX } else { 0 })
                            .keep_latest_user(),
                    ),
                ),
            )
            .history(seed.clone())
            .execute()
            .await
            .unwrap();
        handle.join().await.unwrap();
        assert_eq!(summarizer.calls(), usize::from(!has_user));
        if has_user {
            assert!(handle.snapshot().messages.iter().zip(&seed).all(|(a, b)| Arc::ptr_eq(a, b)));
        } else {
            assert_eq!(handle.snapshot().messages.last().unwrap().text(), "recent");
        }
        h.shutdown().await;
    }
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
