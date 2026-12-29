//! A user-defined content block survives the journal and comes back as its own type on resume.

use std::any::Any;
use std::sync::Arc;
use std::sync::Mutex;

use async_trait::async_trait;
use harness_core::Agent;
use harness_core::Block;
use harness_core::Harness;
use harness_core::Journal;
use harness_core::Message;
use harness_core::Policy;
use harness_core::Result;
use harness_core::Role;
use harness_core::Session;
use harness_journal_jsonl::JsonlJournal;
use harness_testing::ScriptedProvider;
use serde::Deserialize;
use serde::Serialize;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Pin {
    lat: f64,
    lon: f64,
}

#[typetag::serde(name = "custom_block_test_pin")]
impl Block for Pin {
    fn as_any(&self) -> &dyn Any {
        self
    }
    fn clone_box(&self) -> Box<dyn Block> {
        Box::new(self.clone())
    }
}

/// Stores the history it starts with, then finishes.
struct Capture(Arc<Mutex<Vec<Arc<Message>>>>);

#[async_trait]
impl Policy for Capture {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "Capture".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        *self.0.lock().unwrap() = session.history().to_vec();
        Ok(Arc::new(Message::assistant("")))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_custom_block_is_resumed_as_its_own_type() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.jsonl");
    let pin = Pin { lat: 51.5, lon: -0.1 };
    let first = Harness::builder(Arc::new(JsonlJournal::open(&path).await.unwrap())).build();
    let message = Message { role: Role::User, content: vec![Box::new(pin.clone())] };
    let agent = Agent::new(
        Arc::new(ScriptedProvider::new(Vec::new())),
        Arc::new(Capture(Default::default())),
    );
    let handle = first.spawn(agent).seed(vec![Arc::new(message)]).execute().await.unwrap();
    let id = handle.id();
    handle.join().await.unwrap();
    first.shutdown().await;

    let restarted = Harness::builder(Arc::new(JsonlJournal::open(&path).await.unwrap())).build();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let agent =
        Agent::new(Arc::new(ScriptedProvider::new(Vec::new())), Arc::new(Capture(seen.clone())));
    restarted.resume(id, agent).execute().await.unwrap().join().await.unwrap();
    restarted.shutdown().await;

    let history = seen.lock().unwrap().clone();
    let resumed = history[0].content[0].as_any().downcast_ref::<Pin>();
    assert_eq!(resumed, Some(&pin), "history: {history:?}");
}

#[tokio::test]
async fn a_block_that_would_not_load_again_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let journal = JsonlJournal::open(dir.path().join("journal.jsonl")).await.unwrap();
    // JSON has no NaN: it is written as `null`, which is not an `f64`.
    let pin = Pin { lat: f64::NAN, lon: 0.0 };
    let message = Arc::new(Message { role: Role::User, content: vec![Box::new(pin)] });
    let agent = harness_core::AgentId::new();
    let event = harness_core::event::MessageAppended { agent, message, usage: None, stop: None };
    let error = journal.append(&[Arc::new(event.into())]).await.unwrap_err().to_string();
    assert!(error.contains("would not load again"), "got: {error}");
}

#[tokio::test(flavor = "multi_thread")]
async fn dropping_the_harness_releases_the_journal_once_its_agents_stop() {
    /// Runs until cancelled.
    struct Idle;
    #[async_trait::async_trait]
    impl Policy for Idle {
        fn name(&self) -> std::borrow::Cow<'static, str> {
            "Idle".into()
        }

        async fn run(&self, session: &mut Session) -> harness_core::Result<Arc<Message>> {
            session.cx().cancel_token().cancelled().await;
            Err(harness_core::Error::Cancelled)
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.jsonl");
    let harness = Harness::builder(Arc::new(JsonlJournal::open(&path).await.unwrap())).build();
    let agent = Agent::new(Arc::new(ScriptedProvider::new(Vec::new())), Arc::new(Idle));
    let _running = harness.spawn(agent).execute().await.unwrap();
    drop(harness);
    let reopened = async {
        loop {
            if let Ok(journal) = JsonlJournal::open(&path).await {
                return journal;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(3), reopened).await.unwrap();
}
