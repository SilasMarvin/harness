//! The id a program gives a message stays with it, in the history and the journal.

mod common;

use std::sync::Arc;

use async_trait::async_trait;
use common::looping;
use common::policy;
use common::provider;
use futures::FutureExt;
use futures::TryStreamExt;
use harness_core::middleware::Middleware;
use harness_core::middleware::ModelCall;
use harness_core::middleware::ModelCallReq;
use harness_core::middleware::Next;
use harness_core::*;
use harness_testing::MemoryJournal;
use harness_testing::Step;

fn ids(messages: &[Arc<Message>]) -> Vec<Option<&str>> {
    messages.iter().map(|message| message.id.as_deref()).collect()
}

/// Gives each reply an id.
struct Names;

#[async_trait]
impl Middleware<ModelCall> for Names {
    async fn handle(&self, req: ModelCallReq, next: Next<ModelCall>) -> Result<Outcome> {
        let mut outcome = next.run(req).await?;
        outcome.message = Arc::new((*outcome.message).clone().with_id("reply"));
        Ok(outcome)
    }
}

#[tokio::test]
async fn an_id_is_in_the_history_and_the_journal_and_is_there_after_a_resume() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let agent = looping([Step::text("done")]).layer_model(Arc::new(Names));
    let seed = [Message::user("a").with_id("one"), Message::user("b")];
    let handle = harness.spawn(agent).seed(seed.map(Arc::new).into()).execute().await.unwrap();
    handle.join().await.unwrap();
    assert_eq!(ids(&handle.snapshot().history), [Some("one"), None, Some("reply")]);

    // The second push is of input whose first one the program had lost track of.
    let again = policy(|session| {
        async move {
            for id in ["one", "two"] {
                let has = session.history().iter().any(|m| m.id.as_deref() == Some(id));
                if !has {
                    session.push(Message::user(id).with_id(id)).await?;
                }
            }
            let kept = vec![session.history().last().expect("it was pushed").clone()];
            session.checkpoint_context(kept).await?;
            Ok(Arc::new(Message::assistant("over")))
        }
        .boxed()
    });
    let agent = Agent::new(provider([]), again);
    let handle = harness.resume(handle.id(), agent).execute().await.unwrap();
    handle.join().await.unwrap();
    assert_eq!(ids(&handle.snapshot().history), [Some("two")]);
    let records: Vec<Record> = journal.load(handle.id()).try_collect().await.unwrap();
    let appended: Vec<_> = records
        .iter()
        .filter_map(|record| match &*record.event {
            Event::MessageAppended(appended) => Some(appended.message.id.as_deref()),
            _ => None,
        })
        .collect();
    assert_eq!(appended, [Some("one"), None, Some("reply"), Some("two")]);
    harness.shutdown().await;
}

#[test]
fn a_message_changed_with_other_content_keeps_its_id_and_role() {
    let thought =
        Thinking { text: "hmm".into(), signature: Some("s".into()), ..Default::default() };
    let content = vec![thought.into(), Block::text("so")];
    let message = Arc::new(Message::new(Role::Assistant, content).with_id("m"));
    let unbound = without_bound_thinking(&[message]);
    assert_eq!(*unbound[0], Message::assistant("so").with_id("m"));
}

#[test]
fn an_id_is_a_field_of_the_json_only_if_there_is_one() {
    let json = |message: &Message| serde_json::to_string(message).unwrap();
    let plain = r#"{"role":"user","content":[{"type":"text","text":"a"}]}"#;
    let named = r#"{"role":"user","content":[{"type":"text","text":"a"}],"id":"m"}"#;
    assert_eq!(json(&Message::user("a")), plain);
    assert_eq!(json(&Message::user("a").with_id("m")), named);
    assert_eq!(serde_json::from_str::<Message>(named).unwrap(), Message::user("a").with_id("m"));
}
