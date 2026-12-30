//! `Session::last_reply` and when its usage measures the history.

use std::num::NonZeroUsize;
use std::sync::Arc;

use async_trait::async_trait;
use harness_core::NoopJournal;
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
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "Measure".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        assert!(session.last_reply().is_none());

        // The history as built.
        let request = session.build_request().await?;
        session.step(request, NonZeroUsize::new(16).unwrap()).await?;
        assert!(measures(session));
        assert_eq!(session.last_reply().unwrap().outcome.usage, usage(100));

        // Extra messages around the history still measure it.
        session.push(Message::user("second")).await?;
        let mut request = session.build_request().await?;
        request.messages.insert(0, Arc::new(Message::system("injected prompt")));
        request.messages.push(Arc::new(Message::user("retrieved context")));
        session.call(request).await?;
        assert!(measures(session));

        // A request missing part of the history does not.
        session.push(Message::user("third")).await?;
        let mut request = session.build_request().await?;
        request.messages.remove(0);
        session.call(request).await?;
        assert!(!measures(session));

        // Zero usage, as from a cache hit, measures nothing.
        session.push(Message::user("seventh")).await?;
        let request = session.build_request().await?;
        session.call(request).await?;
        assert!(!measures(session));

        // Messages after the reply leave it the latest reply, still measuring.
        session.push(Message::user("eighth")).await?;
        let request = session.build_request().await?;
        session.call(request).await?;
        session.push(Message::user("ninth")).await?;
        assert!(measures(session));
        let reply = session.last_reply().unwrap().outcome.message.clone();
        assert!(!Arc::ptr_eq(session.history().last().unwrap(), &reply));

        // A checkpoint ending in the reply ends the measurement but keeps the reply.
        session.push(Message::user("tenth")).await?;
        let request = session.build_request().await?;
        session.call(request).await?;
        assert!(measures(session));
        let reply = session.last_reply().unwrap().outcome.message.clone();
        let replacement = session.history()[session.history().len() - 2..].to_vec();
        session.checkpoint_context(replacement).await?;
        assert!(!measures(session));
        assert!(Arc::ptr_eq(&session.last_reply().unwrap().outcome.message, &reply));

        // A checkpoint not ending in it clears it, as a resume from that checkpoint would.
        session.push(Message::user("eleventh")).await?;
        let replacement = session.history()[session.history().len() - 2..].to_vec();
        session.checkpoint_context(replacement).await?;
        assert!(session.last_reply().is_none());
        Ok(reply)
    }
}

#[tokio::test]
async fn usage_measures_the_history_only_when_the_request_held_it() {
    let provider = Arc::new(ScriptedProvider::new([
        Step::text("one").usage(usage(100)),
        Step::text("two").usage(usage(200)),
        Step::text("three").usage(usage(300)),
        Step::text("six").usage(Usage::default()),
        Step::text("seven").usage(usage(700)),
        Step::text("nine").usage(usage(900)),
    ]));
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let handle = harness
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
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "Inspect".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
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
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "Answer".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        let request = session.build_request().await?;
        Ok(session.step(request, NonZeroUsize::new(16).unwrap()).await?.message)
    }
}

struct AnswerAndCheckpoint;
#[async_trait]
impl Policy for AnswerAndCheckpoint {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "AnswerAndCheckpoint".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        let request = session.build_request().await?;
        let outcome = session.step(request, NonZeroUsize::new(16).unwrap()).await?;
        let replacement = vec![Arc::new(Message::user("summary")), outcome.message.clone()];
        session.checkpoint_context(replacement).await?;
        Ok(outcome.message)
    }
}

#[tokio::test]
async fn resume_restores_the_last_reply_without_its_measurement() {
    let policies: [Arc<dyn Policy>; 2] = [Arc::new(Answer), Arc::new(AnswerAndCheckpoint)];
    for policy in policies {
        let journal = Arc::new(MemoryJournal::new());
        let harness = Harness::builder(journal.clone()).build();
        let provider = Arc::new(ScriptedProvider::new([Step::text("answer").usage(usage(100))]));
        let handle =
            harness.spawn(Agent::new(provider, policy)).prompt("question").execute().await.unwrap();
        handle.join().await.unwrap();
        let id = handle.id();
        harness.shutdown().await;

        let harness = Harness::builder(journal).build();
        let agent = Agent::new(
            Arc::new(ScriptedProvider::new([])),
            Arc::new(Inspect(Some(StopReason::EndTurn))),
        );
        let handle = harness.resume(id, agent).execute().await.unwrap();
        handle.join().await.unwrap();
        harness.shutdown().await;
    }
}

struct SampleFromNothing;
#[async_trait]
impl Policy for SampleFromNothing {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "SampleFromNothing".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        assert!(session.history().is_empty());
        let request = ModelRequest {
            messages: vec![Arc::new(Message::user("not in the history"))],
            ..session.build_request().await?
        };
        let outcome = session.call(request).await?;
        assert!(!measures(session), "an empty history is not measured by a request around it");
        Ok(outcome.message)
    }
}

#[tokio::test]
async fn a_request_does_not_measure_an_empty_history() {
    let provider = Arc::new(ScriptedProvider::new([Step::text("answer").usage(usage(100))]));
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let handle =
        harness.spawn(Agent::new(provider, Arc::new(SampleFromNothing))).execute().await.unwrap();
    handle.join().await.unwrap();
    harness.shutdown().await;
}

/// Appends a sample of the whole history.
struct KeepsASample;

#[async_trait]
impl Policy for KeepsASample {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "KeepsASample".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        let request = session.build_request().await?;
        let kept = session.sample(request).await?;
        session.append_reply(kept).await?;
        assert_eq!(session.last_reply().unwrap().outcome.usage, usage(100));
        assert!(!measures(session));
        Ok(session.last_reply().unwrap().outcome.message.clone())
    }
}

#[tokio::test]
async fn an_appended_sample_never_measures_the_history() {
    let provider = Arc::new(ScriptedProvider::new([Step::text("one").usage(usage(100))]));
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let agent = Agent::new(provider, Arc::new(KeepsASample));
    let handle = harness.spawn(agent).prompt("first").execute().await.unwrap();
    handle.join().await.unwrap();
    harness.shutdown().await;
}
