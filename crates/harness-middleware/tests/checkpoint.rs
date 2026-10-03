use std::sync::Arc;

use async_trait::async_trait;
use harness_core::*;
use harness_middleware::Compact;
use harness_testing::MemoryJournal;
use harness_testing::ScriptedProvider;

struct Truncate;
#[async_trait]
impl Policy for Truncate {
    async fn run(&self, mut session: Session) -> Result<Arc<Message>> {
        assert!(!Compact::new(99).checkpoint(&mut session).await?);
        let turn = session.cx().turn();
        assert!(Compact::new(2).checkpoint(&mut session).await?);
        assert_eq!(session.cx().turn(), turn);
        assert_eq!(session.history()[0].text(), "trusted");
        assert_eq!(session.history()[session.history().len() - 2].text(), "current question");
        assert_eq!(session.history().last().unwrap().text(), "current answer");
        assert!(session.history().iter().any(|m| m.text().contains("earlier messages omitted")));
        Ok(session.last_assistant().unwrap())
    }
}
#[tokio::test]
async fn explicit_checkpoint_truncates_durably_without_calling_model() {
    let journal = MemoryJournal::new();
    let harness = Harness::builder().journal(journal.clone()).build();
    let provider = ScriptedProvider::new(vec![]);
    let seed = vec![
        Message::user("task"),
        Message::assistant("old"),
        Message::user("middle"),
        Message::assistant("middle answer"),
        Message::user("current question"),
        Message::assistant("current answer"),
    ];
    let mut handle = harness
        .spawn(Agent::new(provider.clone(), Arc::new(Truncate)).instructions("trusted"))
        .history(seed.into_iter().map(Arc::new).collect())
        .execute()
        .await
        .unwrap();
    handle.join().await.unwrap();
    assert_eq!(provider.calls(), 0);
    assert_eq!(
        journal.records().iter().filter(|r| r.event.as_any().is::<ContextCheckpoint>()).count(),
        1
    );
    harness.shutdown().await;
}

struct Layered;
#[async_trait]
impl Policy for Layered {
    async fn run(&self, mut session: Session) -> Result<Arc<Message>> {
        let original = session.history().to_vec();
        let turn = session.cx().turn();
        let request = session.prepare_request().await?;
        assert_eq!(session.cx().turn(), turn);
        let systems: Vec<_> =
            request.messages.iter().filter(|m| m.role == Role::System).map(|m| m.text()).collect();
        assert_eq!(systems, ["trusted", "later instruction"]);
        assert_eq!(request.messages.last().unwrap().text(), "current answer");
        assert!(request.messages.iter().any(|m| m.text() == "current question"));
        assert!(request.messages.iter().any(|m| m.text().contains("omitted")));
        assert!(request.messages.len() <= original.len());
        let bytes = serde_json::to_vec(&request.messages).unwrap();
        assert_eq!(serde_json::to_vec(&session.prepare_request().await?.messages).unwrap(), bytes);
        Ok(session.last_assistant().unwrap())
    }
}
#[tokio::test]
async fn declarative_compaction_preserves_systems_and_resumes_without_repeated_writes() {
    let journal = MemoryJournal::new();
    let harness = Harness::builder().journal(journal.clone()).build();
    let mut seed = vec![
        Message::user("task"),
        Message::assistant("old"),
        Message::user("middle"),
        Message::assistant("middle answer"),
        Message::system("later instruction"),
        Message::user("current question"),
        Message::assistant("current answer"),
    ];
    seed[1] = Message::assistant("old".repeat(10000));
    let agent = || {
        Agent::new(ScriptedProvider::new(vec![]), Arc::new(Layered))
            .instructions("trusted")
            .layer_context(Arc::new(Compact::new(2)))
    };
    let mut handle = harness
        .spawn(agent())
        .history(seed.into_iter().map(Arc::new).collect())
        .execute()
        .await
        .unwrap();
    handle.join().await.unwrap();
    let id = handle.id();
    let expected = serde_json::to_vec(&handle.snapshot().messages).unwrap();
    assert!(expected.len() < 10000);
    let mut resumed = harness.spawn(agent()).resume_from(id).execute().await.unwrap();
    resumed.join().await.unwrap();
    assert_eq!(serde_json::to_vec(&resumed.snapshot().messages).unwrap(), expected);
    assert_eq!(
        journal.records().iter().filter(|r| r.event.as_any().is::<ContextCheckpoint>()).count(),
        1
    );
    harness.shutdown().await;
}

struct ByteTarget {
    target: usize,
    oversized_latest: bool,
}
#[async_trait]
impl Policy for ByteTarget {
    async fn run(&self, mut session: Session) -> Result<Arc<Message>> {
        let before = session.history().to_vec();
        let request = session.prepare_request().await?;
        let bytes = serde_json::to_vec(&request.messages).unwrap();
        assert!(!request.messages.iter().any(|m| m.text().starts_with("discard")));
        assert_eq!(request.messages.last().unwrap().text(), before.last().unwrap().text());
        assert_eq!(bytes.len() > self.target, self.oversized_latest);
        Ok(Arc::new(Message::assistant("checked")))
    }
}
#[tokio::test]
async fn byte_target_triggers_below_message_budget_and_keeps_indispensable_oversize_unit() {
    for oversized_latest in [false, true] {
        let harness = Harness::builder().build();
        let latest = if oversized_latest { "latest".repeat(1000) } else { "latest".into() };
        let mut handle = harness
            .spawn(
                Agent::new(
                    ScriptedProvider::new(vec![]),
                    Arc::new(ByteTarget { target: 600, oversized_latest }),
                )
                .instructions("trusted")
                .layer_context(Arc::new(Compact::new(100).max_bytes(600))),
            )
            .history(vec![
                Arc::new(Message::user("task")),
                Arc::new(Message::assistant("discard".repeat(1000))),
                Arc::new(Message::user(latest)),
            ])
            .execute()
            .await
            .unwrap();
        handle.join().await.unwrap();
        harness.shutdown().await;
    }
}

struct CountPreparation(Arc<std::sync::atomic::AtomicUsize>);
#[async_trait]
impl Middleware<ContextUpdate> for CountPreparation {
    async fn handle(
        &self,
        input: ContextUpdateReq,
        next: Next<ContextUpdate>,
    ) -> Result<Vec<Arc<Message>>> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        next.run(input).await
    }
}
#[tokio::test]
async fn every_reference_policy_prepares_context_before_sampling() {
    let policies: Vec<Arc<dyn Policy>> = vec![
        Arc::new(harness_policies::Chat),
        Arc::new(harness_policies::Service::new()),
        Arc::new(harness_policies::Collaborative::new()),
        Arc::new(harness_policies::StructuredOutput::<serde_json::Value>::new()),
    ];
    for policy in policies {
        let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let harness = Harness::builder().build();
        let provider = ScriptedProvider::new([harness_testing::Step::text("{}")]);
        let mut handle = harness
            .spawn(
                Agent::new(provider.clone(), policy)
                    .layer_context(Arc::new(CountPreparation(count.clone()))),
            )
            .prompt("question")
            .execute()
            .await
            .unwrap();
        handle.close();
        handle.join().await.unwrap();
        assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(provider.calls(), 1);
        harness.shutdown().await;
    }
}

#[tokio::test]
async fn durable_compaction_bounds_a_single_prompt_tool_loop() {
    let journal = MemoryJournal::new();
    let harness = Harness::builder().journal(journal.clone()).build();
    let mut steps: Vec<harness_testing::Step> = (0..20)
        .map(|i| {
            harness_testing::Step::tool_call(
                format!("t{i}"),
                "echo",
                serde_json::json!({"text": "x"}),
            )
        })
        .collect();
    steps.push(harness_testing::Step::text("done"));
    let provider = ScriptedProvider::new(steps);
    let agent = Agent::new(provider.clone(), Arc::new(harness_policies::Chat))
        .instructions("trusted")
        .tool(Arc::new(harness_testing::EchoTool))
        .layer_context(Arc::new(Compact::new(6)));
    let mut handle = harness.spawn(agent).prompt("task").execute().await.unwrap();
    handle.join().await.unwrap();

    let last = provider.requests().pop().unwrap().messages;
    assert!(last.len() <= 8, "{} messages", last.len());
    assert_eq!((last[0].text(), last[1].text()), ("trusted".into(), "task".into()));
    // Every compaction folds the previous marker's count into its own.
    assert_eq!(
        last[2].text(),
        format!("[{} earlier messages omitted]", 2 + 2 * 20 - (last.len() - 1))
    );
    harness_testing::check_tool_pairing(&last).unwrap();
    assert!(journal.records().iter().any(|r| r.event.as_any().is::<ContextCheckpoint>()));
    harness.shutdown().await;
}
