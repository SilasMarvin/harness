//! What a session shows of its agent's history: it changes only as an operation returns.

mod common;

use std::ops::RangeInclusive;
use std::pin::pin;
use std::sync::Arc;

use common::FaultyJournal;
use common::Gate;
use common::ONE;
use common::brief;
use common::brief_history;
use common::check_settled;
use common::drop_after;
use common::policy;
use common::provider;
use futures::FutureExt;
use futures::future::BoxFuture;
use futures::poll;
use harness_core::Agent;
use harness_core::AgentHandle;
use harness_core::Error;
use harness_core::Harness;
use harness_core::Message;
use harness_core::ModelRequest;
use harness_core::Result;
use harness_core::Role;
use harness_core::Session;
use harness_core::ToolValue;
use harness_core::text_content;
use harness_testing::MemoryJournal;
use harness_testing::Step;
use serde_json::json;
use tokio::sync::watch;

/// The append that is held, and the agent it is of.
struct Held {
    gate: Arc<Gate>,
    agent: AgentHandle,
}

impl Held {
    /// Let the append through, and wait until the agent's history has `messages` messages.
    async fn land(&self, messages: usize) {
        self.gate.open();
        while self.agent.snapshot().history.len() != messages {
            tokio::task::yield_now().await;
        }
    }
}

type Run = dyn for<'a> Fn(&'a mut Session, Held) -> BoxFuture<'a, Result<()>> + Send + Sync;

/// Run a policy that does what `run` does over `steps`, its agent's appends number `held` each
/// waiting for the gate before they store anything. Returns what the agent journaled.
async fn holding(held: RangeInclusive<usize>, steps: Vec<Step>, run: Box<Run>) -> Vec<String> {
    let journal = Arc::new(MemoryJournal::default());
    let gate = Gate::new();
    let hold = gate.clone();
    let (tell, told) = watch::channel(None);
    let faulty = FaultyJournal::new(&journal, move |append, _| {
        held.contains(&append).then(|| common::Fault::Hold(hold.clone()))
    });
    let harness = Harness::builder(faulty).build();
    let run = Arc::new(run);
    let policy = policy(move |session| {
        let (run, gate, mut told) = (run.clone(), gate.clone(), told.clone());
        async move {
            let agent = told.wait_for(Option::is_some).await.unwrap().clone().unwrap();
            run(session, Held { gate, agent }).await?;
            Ok(Arc::new(Message::assistant("done")))
        }
        .boxed()
    });
    let agent = Agent::new(provider(steps), policy).tool(common::ok_tool());
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    tell.send(Some(handle.clone())).unwrap();
    handle.join().await.unwrap();
    check_settled(&harness, &journal).await;
    brief(&journal.events_of(handle.id()))
}

fn shown(session: &Session) -> Vec<String> {
    brief_history(session.history())
}

fn summary() -> Vec<Arc<Message>> {
    vec![Arc::new(Message::user("summary"))]
}

async fn request(session: &mut Session) -> ModelRequest {
    session.build_request().await.unwrap()
}

#[tokio::test]
async fn a_checkpoint_made_without_seeing_a_dropped_push_is_refused() {
    let journaled = holding(
        2..=2,
        Vec::new(),
        Box::new(|session, held| {
            async move {
                assert!(drop_after(3, session.push(Message::user("late"))).await.is_none());
                held.land(2).await;
                assert_eq!(shown(session), [r#"user "go""#], "nothing has returned since");
                let made = session.checkpoint_context(summary()).await;
                assert!(matches!(made, Err(Error::StaleCheckpoint)), "{made:?}");
                assert_eq!(shown(session), [r#"user "go""#, r#"user "late""#]);
                session.checkpoint_context(summary()).await?;
                assert_eq!(shown(session), [r#"user "summary""#]);
                Ok(())
            }
            .boxed()
        }),
    )
    .await;
    assert_eq!(
        journaled,
        ["agent_spawned", r#"user "go""#, r#"user "late""#, "context_checkpoint", "finished"]
    );
}

#[tokio::test]
async fn a_checkpoint_is_judged_once_a_dropped_call_has_settled() {
    let journaled = holding(
        2..=2,
        vec![Step::text("late")],
        Box::new(|session, held| {
            async move {
                let request = request(session).await;
                assert!(drop_after(8, session.call(request)).await.is_none());
                // The reply is still being written when the checkpoint is asked for.
                let open = async {
                    tokio::task::yield_now().await;
                    held.gate.open();
                };
                let made = futures::join!(session.checkpoint_context(summary()), open).0;
                assert!(matches!(made, Err(Error::StaleCheckpoint)), "{made:?}");
                assert_eq!(shown(session), [r#"user "go""#, r#"assistant "late""#]);
                assert_eq!(session.last_reply().unwrap().outcome.message.text(), "late");
                Ok(())
            }
            .boxed()
        }),
    )
    .await;
    assert!(journaled.contains(&r#"assistant "late""#.to_string()), "{journaled:?}");
    assert!(!journaled.contains(&"context_checkpoint".to_string()), "{journaled:?}");
}

#[tokio::test]
async fn a_checkpoint_after_a_dropped_push_that_appended_nothing_is_made() {
    let journaled = holding(
        0..=0,
        Vec::new(),
        Box::new(|session, _| {
            async move {
                assert!(drop_after(0, session.push(Message::user("never"))).await.is_none());
                session.checkpoint_context(summary()).await
            }
            .boxed()
        }),
    )
    .await;
    assert_eq!(journaled, ["agent_spawned", r#"user "go""#, "context_checkpoint", "finished"]);
}

#[tokio::test]
async fn the_results_of_a_reply_stay_while_a_dropped_checkpoint_takes_effect() {
    holding(
        4..=4,
        vec![common::calls("ok", &["a"])],
        Box::new(|session, held| {
            async move {
                let request = request(session).await;
                let outcome = session.step(request, ONE).await?;
                let replacement = vec![
                    Arc::new(Message::user("summary")),
                    Arc::new(Message::assistant("it worked")),
                ];
                let dropped = drop_after(6, session.checkpoint_context(replacement)).await;
                assert!(dropped.is_none());
                assert_eq!(session.tool_results(&outcome).len(), 1);
                held.land(2).await;
                assert_eq!(session.tool_results(&outcome).len(), 1);
                assert_eq!(session.history().len(), 3);
                assert!(session.last_reply().is_some());
                session.push(Message::user("next")).await?;
                assert!(session.tool_results(&outcome).is_empty());
                assert_eq!(session.history().len(), 3);
                assert!(session.last_reply().is_none());
                Ok(())
            }
            .boxed()
        }),
    )
    .await;
}

#[tokio::test]
async fn a_dropped_step_shows_its_reply_once_an_operation_returns() {
    holding(
        2..=2,
        vec![common::calls("ok", &["a"])],
        Box::new(|session, held| {
            async move {
                let request = request(session).await;
                assert!(drop_after(8, session.step(request, ONE)).await.is_none());
                held.land(3).await;
                assert_eq!(session.history().len(), 1);
                assert!(session.last_reply().is_none());
                assert!(session.unanswered_tool_uses().is_empty());
                session.dispatch(ONE).await?;
                assert_eq!(
                    shown(session),
                    [r#"user "go""#, "assistant calls a", r#"tool a="cancelled""#]
                );
                Ok(())
            }
            .boxed()
        }),
    )
    .await;
}

#[tokio::test]
async fn a_push_that_nests_too_deep_does_not_wait_for_a_dropped_one() {
    let journaled = holding(
        2..=2,
        Vec::new(),
        Box::new(|session, held| {
            async move {
                assert!(drop_after(3, session.push(Message::user("late"))).await.is_none());
                let nested = (0..200).fold(json!(0), |inside, _| json!([inside]));
                let deep = Message::new(Role::User, ToolValue::Json(nested).into_content());
                let refused = session.push(deep).now_or_never().expect("it waits for nothing");
                assert!(matches!(refused, Err(Error::Failed(_))), "{refused:?}");
                assert_eq!(shown(session), [r#"user "go""#]);
                held.gate.open();
                session.push(Message::user("next")).await?;
                assert_eq!(shown(session), [r#"user "go""#, r#"user "late""#, r#"user "next""#]);
                Ok(())
            }
            .boxed()
        }),
    )
    .await;
    assert_eq!(
        journaled,
        ["agent_spawned", r#"user "go""#, r#"user "late""#, r#"user "next""#, "finished"]
    );
}

#[tokio::test]
async fn a_recv_does_not_wait_for_what_a_dropped_push_appends() {
    holding(
        2..=2,
        Vec::new(),
        Box::new(|session, held| {
            async move {
                assert!(drop_after(3, session.push(Message::user("late"))).await.is_none());
                let cx = session.cx().clone();
                cx.send(cx.agent_id(), text_content("news"))?;
                let received = session.recv().now_or_never().expect("the delivery is queued")?;
                assert_eq!(received.text(), "news");
                assert_eq!(shown(session), [r#"user "go""#]);
                cx.close_inbox(cx.agent_id())?;
                let closed = session.recv().now_or_never().expect("nothing more comes");
                assert!(matches!(closed, Err(Error::Closed)), "{closed:?}");
                assert_eq!(shown(session), [r#"user "go""#]);
                let open = async {
                    tokio::task::yield_now().await;
                    held.gate.open();
                };
                let made = futures::join!(session.checkpoint_context(summary()), open).0;
                assert!(matches!(made, Err(Error::StaleCheckpoint)), "{made:?}");
                assert_eq!(shown(session), [r#"user "go""#, r#"user "late""#]);
                Ok(())
            }
            .boxed()
        }),
    )
    .await;
}

#[tokio::test]
async fn a_sample_shows_what_a_dropped_push_appended() {
    holding(
        2..=2,
        vec![Step::text("drawn")],
        Box::new(|session, held| {
            async move {
                let request = request(session).await;
                assert!(drop_after(3, session.push(Message::user("late"))).await.is_none());
                let open = async {
                    tokio::task::yield_now().await;
                    held.gate.open();
                };
                futures::join!(session.sample(request), open).0?;
                assert_eq!(shown(session), [r#"user "go""#, r#"user "late""#]);
                Ok(())
            }
            .boxed()
        }),
    )
    .await;
}

#[tokio::test]
async fn an_interrupted_sample_shows_the_note() {
    holding(
        0..=0,
        vec![Step::text("never").stall_after(0)],
        Box::new(|session, held| {
            async move {
                let request = request(session).await;
                let before = session.history();
                let interrupt = async {
                    tokio::task::yield_now().await;
                    held.agent.interrupt(Some(text_content("stop"))).unwrap();
                };
                let sampled = futures::join!(session.sample(request), interrupt).0;
                assert!(matches!(sampled, Err(Error::Interrupted)));
                assert_eq!(brief_history(before), [r#"user "go""#]);
                assert_eq!(shown(session), [r#"user "go""#, r#"user "stop""#]);
                assert!(session.is_interrupted());
                Ok(())
            }
            .boxed()
        }),
    )
    .await;
}

#[tokio::test]
async fn a_checkpoint_does_not_lose_a_note_that_a_wait_elsewhere_reports() {
    let journaled = holding(
        2..=4,
        Vec::new(),
        Box::new(|session, held| {
            async move {
                let cx = session.cx().clone();
                held.agent.close_inbox();
                // The checkpoint waits for the report of an interrupt that leaves the history as
                // it is, and is not polled between that and the report of one that has a note.
                held.agent.interrupt(None)?;
                let mut first = pin!(cx.wait_for_delivery());
                assert!(poll!(first.as_mut()).is_pending());
                let mut made = session.checkpoint_context(summary()).boxed();
                assert!(poll!(&mut made).is_pending());
                held.gate.open();
                assert!(matches!(first.await, Err(Error::Interrupted)));
                held.agent.interrupt(Some(text_content("note")))?;
                let mut second = pin!(cx.wait_for_delivery());
                assert!(poll!(second.as_mut()).is_pending());
                assert!(poll!(&mut made).is_pending());
                held.gate.open();
                assert!(matches!(second.await, Err(Error::Interrupted)));
                held.gate.open();
                let made = made.await;
                assert!(matches!(made, Err(Error::StaleCheckpoint)), "{made:?}");
                assert_eq!(shown(session), [r#"user "go""#, r#"user "note""#]);
                Ok(())
            }
            .boxed()
        }),
    )
    .await;
    assert!(!journaled.contains(&"context_checkpoint".to_string()), "{journaled:?}");
}
