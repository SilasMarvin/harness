//! `Session::last_reply` and when its usage measures the history.

use std::sync::Arc;

use async_trait::async_trait;
use harness_core::*;
use harness_testing::MemoryJournal;
use harness_testing::ScriptedProvider;
use harness_testing::Step;

fn usage(input_tokens: u64) -> Usage {
    Usage { input_tokens, output_tokens: 5, ..Default::default() }
}

fn measures(session: &Session) -> bool {
    session.last_reply().is_some_and(|r| r.measures_context)
}

struct Measure;
#[async_trait]
impl Policy for Measure {
    async fn run(&self, mut session: Session) -> Result<Arc<Message>> {
        assert!(session.last_reply().is_none());

        // The history as built.
        let request = session.build_request().await?;
        session.step(request).await?;
        assert!(measures(&session));
        assert_eq!(session.last_reply().unwrap().outcome.usage, usage(100));

        // Extra messages around the history still measure it.
        session.push(Message::user("second")).await?;
        let mut request = session.build_request().await?;
        request.messages.insert(0, Arc::new(Message::system("injected prompt")));
        request.messages.push(Arc::new(Message::user("retrieved context")));
        session.call(request).await?;
        assert!(measures(&session));

        // A request missing part of the history does not.
        session.push(Message::user("third")).await?;
        let mut request = session.build_request().await?;
        request.messages.remove(0);
        session.call(request).await?;
        assert!(!measures(&session));

        // A sample of the history, committed unchanged, measures it.
        session.push(Message::user("fourth")).await?;
        let request = session.build_request().await?;
        let outcome = session.sample(request).await?;
        session.commit(&outcome).await?;
        assert!(measures(&session));

        // A sample whose history grew before its commit does not.
        session.push(Message::user("fifth")).await?;
        let request = session.build_request().await?;
        let outcome = session.sample(request).await?;
        session.push(Message::user("sixth")).await?;
        session.commit(&outcome).await?;
        assert!(!measures(&session));

        // Zero usage, as from a cache hit, measures nothing.
        session.push(Message::user("seventh")).await?;
        let request = session.build_request().await?;
        session.call(request).await?;
        assert!(!measures(&session));

        // Messages after the reply leave it the latest reply, still measuring.
        session.push(Message::user("eighth")).await?;
        let request = session.build_request().await?;
        session.call(request).await?;
        session.push(Message::user("ninth")).await?;
        assert!(measures(&session));
        let reply = session.last_reply().unwrap().outcome.message.clone();
        assert!(!Arc::ptr_eq(session.history().last().unwrap(), &reply));

        // A checkpoint ends the measurement but keeps the reply.
        let replacement = session.history()[session.history().len() - 2..].to_vec();
        session.checkpoint_context(replacement).await?;
        assert!(!measures(&session));
        assert!(Arc::ptr_eq(&session.last_reply().unwrap().outcome.message, &reply));
        Ok(reply)
    }
}

#[tokio::test]
async fn usage_measures_the_history_only_when_the_request_held_it() {
    let provider = ScriptedProvider::new([
        Step::text("one").usage(usage(100)),
        Step::text("two").usage(usage(200)),
        Step::text("three").usage(usage(300)),
        Step::text("four").usage(usage(400)),
        Step::text("five").usage(usage(500)),
        Step::text("six").usage(Usage::default()),
        Step::text("seven").usage(usage(700)),
    ]);
    let harness = Harness::builder().build();
    let mut handle = harness
        .spawn(Agent::new(provider, Arc::new(Measure)))
        .prompt("first")
        .execute()
        .await
        .unwrap();
    handle.join().await.unwrap();
    harness.shutdown().await;
}

struct Inspect(Option<StopReason>);
#[async_trait]
impl Policy for Inspect {
    async fn run(&self, session: Session) -> Result<Arc<Message>> {
        let reply = session.last_reply().expect("restored");
        assert!(!reply.measures_context, "nothing records what request a journaled reply answered");
        assert_eq!(Some(reply.outcome.stop.clone()), self.0);
        assert_eq!(reply.outcome.usage, usage(100));
        assert!(Arc::ptr_eq(&reply.outcome.message, session.history().last().unwrap()));
        Ok(reply.outcome.message.clone())
    }
}

struct Answer;
#[async_trait]
impl Policy for Answer {
    async fn run(&self, mut session: Session) -> Result<Arc<Message>> {
        let request = session.build_request().await?;
        Ok(session.step(request).await?.message)
    }
}

struct AnswerAndCheckpoint;
#[async_trait]
impl Policy for AnswerAndCheckpoint {
    async fn run(&self, mut session: Session) -> Result<Arc<Message>> {
        let request = session.build_request().await?;
        let outcome = session.step(request).await?;
        let replacement = vec![Arc::new(Message::user("summary")), outcome.message.clone()];
        session.checkpoint_context(replacement).await?;
        Ok(outcome.message)
    }
}

#[tokio::test]
async fn resume_restores_the_last_reply_without_its_measurement() {
    let policies: [Arc<dyn Policy>; 2] = [Arc::new(Answer), Arc::new(AnswerAndCheckpoint)];
    for policy in policies {
        let journal = MemoryJournal::new();
        let harness = Harness::builder().journal(journal.clone()).build();
        let provider = ScriptedProvider::new([Step::text("answer").usage(usage(100))]);
        let mut handle =
            harness.spawn(Agent::new(provider, policy)).prompt("question").execute().await.unwrap();
        handle.join().await.unwrap();
        let id = handle.id();
        harness.shutdown().await;

        let harness = Harness::builder().journal(journal).build();
        let agent =
            Agent::new(ScriptedProvider::new([]), Arc::new(Inspect(Some(StopReason::EndTurn))));
        let mut handle = harness.spawn(agent).resume_from(id).execute().await.unwrap();
        handle.join().await.unwrap();
        harness.shutdown().await;
    }
}
