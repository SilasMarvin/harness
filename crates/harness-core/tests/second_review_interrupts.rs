//! Interrupts that arrive while something else of the agent's is still being settled.

mod common;

use std::sync::Arc;
use std::sync::Mutex;

use common::Fault;
use common::FaultyJournal;
use common::Gate;
use common::SOON;
use common::calls;
use common::policy;
use common::provider;
use futures::FutureExt;
use harness_core::Agent;
use harness_core::Error;
use harness_core::Event;
use harness_core::Harness;
use harness_core::Message;
use harness_core::Session;
use harness_core::text_content;
use harness_testing::MemoryJournal;
use harness_testing::Step;

fn is_push(events: &[Arc<Event>], text: &str) -> bool {
    matches!(&*events[0], Event::MessageAppended(m) if m.message.text() == text)
}

fn interrupts(memory: &MemoryJournal) -> usize {
    let records = memory.records();
    records.iter().filter(|r| matches!(&*r.event, Event::AgentInterrupted(_))).count()
}

/// `Session::recv`: "While the inbox is closed, an interrupt before it fails this with
/// `Error::Interrupted`, once the interrupt is journaled, without taking a delivery."
#[tokio::test]
async fn a_wait_on_a_closed_inbox_reports_an_interrupt_made_while_a_dropped_push_settles() {
    let memory = Arc::new(MemoryJournal::new());
    let gate = Gate::new();
    let held = gate.clone();
    let journal = FaultyJournal::new(&memory, move |_, events| {
        is_push(events, "given up").then(|| Fault::Hold(held.clone()))
    });
    let harness = Harness::builder(journal).build();
    let received: Arc<Mutex<Option<Result<String, Error>>>> = Arc::default();
    let (saw, writing) = (received.clone(), gate.clone());
    let runs = policy(move |session: &mut Session| {
        let (saw, writing) = (saw.clone(), writing.clone());
        async move {
            // As under a timeout.
            tokio::select! {
                biased;
                pushed = session.push(Message::user("given up")) => pushed?,
                () = writing.reached() => {}
            }
            let me = session.cx().agent_id();
            session.cx().close_inbox(me)?;
            session.cx().interrupt(me, Some(text_content("stop")))?;
            // The write ends once the wait has begun.
            let release = async {
                tokio::task::yield_now().await;
                writing.open();
            };
            let (result, ()) = tokio::join!(session.recv(), release);
            *saw.lock().unwrap() = Some(result.map(|delivery| delivery.text()));
            Ok(Arc::new(Message::assistant("done")))
        }
        .boxed()
    });
    let reservation = harness.reserve_inbox();
    harness.endpoint().send(reservation.id(), text_content("queued")).unwrap();
    let agent = Agent::new(provider([]), runs);
    let handle = harness.spawn(agent).inbox(&reservation).execute().await.unwrap();
    tokio::time::timeout(SOON, handle.join()).await.unwrap().unwrap();
    let received = received.lock().unwrap().take().unwrap();
    assert!(matches!(received, Err(Error::Interrupted)), "the wait returned {received:?}");
    assert_eq!(interrupts(&memory), 1);
}

/// `AgentHandle::interrupt`: "Once the work is interrupted, a further interrupt does nothing, so
/// the first note stays." The work ends when "a session call last failed with
/// `Error::Interrupted`", which none has while the interrupt is still being journaled.
#[tokio::test]
async fn a_second_interrupt_made_before_the_first_is_reported_does_nothing() {
    let memory = Arc::new(MemoryJournal::new());
    let gate = Gate::new();
    let held = gate.clone();
    let journal = FaultyJournal::new(&memory, move |_, events| {
        let interrupts = events.iter().any(|e| matches!(&**e, Event::AgentInterrupted(_)));
        interrupts.then(|| Fault::Hold(held.clone()))
    });
    let harness = Harness::builder(journal).build();
    let started = Gate::new();
    let calling = started.clone();
    let hang = common::tool("hang", move |_, _| {
        let calling = calling.clone();
        async move {
            calling.hold().await;
            unreachable!("it is interrupted")
        }
        .boxed()
    });
    // Answers the note of an interrupt with a new model call.
    let runs = policy(|session: &mut Session| {
        async move {
            let request = session.build_request().await?;
            let stepped = session.step(request, common::ONE).await;
            assert!(matches!(stepped, Err(Error::Interrupted)));
            let request = session.build_request().await?;
            Ok(session.call(request).await?.message)
        }
        .boxed()
    });
    let steps = [calls("hang", &["c1"]), Step::text("answer to the note")];
    let agent = Agent::new(provider(steps), runs).tool(hang);
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    started.reached().await;
    handle.interrupt(Some(text_content("first"))).unwrap();
    gate.reached().await;
    // The user presses stop again: no session call has reported the first yet.
    handle.interrupt(Some(text_content("second"))).unwrap();
    gate.open();
    gate.open();
    let joined = tokio::time::timeout(SOON, handle.join()).await.unwrap();
    let history = common::brief_history(&handle.snapshot().history);
    assert_eq!(joined.map(|m| m.text()).ok().as_deref(), Some("answer to the note"), "{history:?}");
}

/// `AgentHandle::interrupt_delivery`: "If the work that served it has ended, or was interrupted
/// already, this does nothing, so it never reaches work for a later delivery."
#[tokio::test]
async fn interrupting_a_delivery_again_does_not_reach_the_work_for_a_later_one() {
    let harness = Harness::builder(Arc::new(MemoryJournal::new())).build();
    let second_taken = Gate::new();
    let taken = second_taken.clone();
    let runs = policy(move |session: &mut Session| {
        let taken = taken.clone();
        async move {
            let first = session.recv().await?;
            session.push(Message::user(first.text())).await?;
            let me = session.cx().agent_id();
            session.cx().interrupt_delivery(me, first.id(), None)?;
            assert!(matches!(session.build_request().await, Err(Error::Interrupted)));
            // The work for the first delivery was interrupted. New work serves the second.
            let second = session.try_recv()?.expect("it is queued");
            session.push(Message::user(second.text())).await?;
            taken.hold().await;
            let request = session.build_request().await?;
            Ok(session.call(request).await?.message)
        }
        .boxed()
    });
    let agent = Agent::new(provider([Step::text("answer to the second")]), runs);
    let handle = harness.spawn(agent).execute().await.unwrap();
    let me = harness.endpoint();
    let first = me.send(handle.id(), text_content("first")).unwrap();
    me.send(handle.id(), text_content("second")).unwrap();
    second_taken.reached().await;
    handle.interrupt_delivery(first, None).unwrap();
    second_taken.open();
    let joined = tokio::time::timeout(SOON, handle.join()).await.unwrap();
    assert_eq!(
        joined.map(|m| m.text()).map_err(|e| e.to_string()),
        Ok("answer to the second".into())
    );
}

/// `AgentHandle::interrupt`: "if none was [running], the next `Session::call` [...] does [fail]",
/// and it "does nothing while the agent waits for input with its inbox open". This agent waits for
/// nothing: its inbox is closed and drained, and it is at work on its last reply.
#[tokio::test]
async fn an_interrupt_after_the_inbox_was_drained_fails_the_next_call() {
    let harness = Harness::builder(Arc::new(MemoryJournal::new())).build();
    let working = Gate::new();
    let works = working.clone();
    let runs = policy(move |session: &mut Session| {
        let works = works.clone();
        async move {
            assert!(matches!(session.recv().await, Err(Error::Closed)));
            works.hold().await;
            let request = session.build_request().await?;
            Ok(session.call(request).await?.message)
        }
        .boxed()
    });
    let agent = Agent::new(provider([Step::text("a last summary")]), runs);
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    handle.close_inbox();
    working.reached().await;
    assert!(!harness.live_agents()[0].waiting_for_input);
    handle.interrupt(None).unwrap();
    working.open();
    let joined = tokio::time::timeout(SOON, handle.join()).await.unwrap();
    let joined = joined.map(|m| m.text());
    assert!(matches!(joined, Err(Error::Interrupted)), "the agent finished with {joined:?}");
}
