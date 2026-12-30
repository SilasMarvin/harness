//! Promises the third review of core found broken.

mod common;

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering::SeqCst;

use async_trait::async_trait;
use common::Fault;
use common::FaultyJournal;
use common::Gate;
use common::ONE;
use common::brief_history;
use common::calls;
use common::check_settled;
use common::policy;
use common::provider;
use common::tool;
use common::yields;
use futures::FutureExt;
use futures::TryStreamExt;
use futures::stream::BoxStream;
use harness_core::Agent;
use harness_core::AgentId;
use harness_core::Cx;
use harness_core::Error;
use harness_core::Event;
use harness_core::Harness;
use harness_core::Journal;
use harness_core::Message;
use harness_core::Outcome;
use harness_core::Record;
use harness_core::StopReason;
use harness_core::ToolValue;
use harness_core::Usage;
use harness_core::event::CustomEvent;
use harness_core::text_content;
use harness_testing::MemoryJournal;
use harness_testing::Step;

#[derive(serde::Serialize, serde::Deserialize)]
struct Mark;

impl CustomEvent for Mark {
    const KIND: &'static str = "third_review.mark";
}

fn done() -> harness_core::Result<Arc<Message>> {
    Ok(Arc::new(Message::assistant("done")))
}

fn faulty(
    faults: impl Fn(usize, &[Arc<Event>]) -> Option<Fault> + Send + Sync + 'static,
) -> (Harness, Arc<MemoryJournal>) {
    let memory = Arc::new(MemoryJournal::new());
    (Harness::builder(FaultyJournal::new(&memory, faults)).build(), memory)
}

fn is_mark(events: &[Arc<Event>]) -> bool {
    matches!(&*events[0], Event::Custom(_))
}

/// `Session::call`: an interrupted call appends "the text it had streamed", and "Any future of
/// core's may be dropped at any await. A journal write already asked for still completes and takes
/// effect". The report waits behind another write as the call is dropped.
#[tokio::test]
async fn an_interrupted_call_dropped_before_its_report_is_written_keeps_its_text() {
    let gate = Gate::new();
    let hold = gate.clone();
    let (harness, journal) =
        faulty(move |_, events| is_mark(events).then(|| Fault::Hold(hold.clone())));
    let policy = policy(move |session| {
        let gate = gate.clone();
        async move {
            let request = session.build_request().await?;
            let cx = session.cx().clone();
            let recorder = cx.clone();
            let mut events = Box::pin(async move { recorder.record(&Mark).await });
            {
                let mut call = Box::pin(session.call(request));
                // It streams "partial" and stalls, while the record is being written.
                for _ in 0..20 {
                    assert!(futures::poll!(call.as_mut()).is_pending());
                    let _ = futures::poll!(events.as_mut());
                    tokio::task::yield_now().await;
                }
                gate.reached().await;
                cx.interrupt(cx.agent_id(), None)?;
                for _ in 0..5 {
                    assert!(
                        futures::poll!(call.as_mut()).is_pending(),
                        "its report is not written"
                    );
                    tokio::task::yield_now().await;
                }
                // As a timeout around the call does.
            }
            gate.open();
            events.await?;
            session.push(Message::user("next")).await?;
            done()
        }
        .boxed()
    });
    let steps = [Step::text("partial and more").stall_after("partial".len())];
    let handle =
        harness.spawn(Agent::new(provider(steps), policy)).prompt("go").execute().await.unwrap();
    handle.join().await.unwrap();
    let history = brief_history(&handle.snapshot().history);
    assert_eq!(history, [r#"user "go""#, r#"assistant "partial""#, r#"user "next""#]);
    check_settled(&harness, &journal).await;
}

/// `AgentHandle::interrupt`: "The session call that was running then fails with
/// `Error::Interrupted`". The interrupt comes as `step` writes its reply, while the policy also
/// waits for a delivery.
#[tokio::test]
async fn an_interrupt_as_a_step_writes_its_reply_fails_the_step_though_the_policy_also_waits() {
    let gate = Gate::new();
    let hold = gate.clone();
    let (harness, journal) = faulty(move |_, events| {
        let reply = matches!(&*events[0], Event::MessageAppended(m) if m.stop.is_some());
        reply.then(|| Fault::Hold(hold.clone()))
    });
    let ran = Arc::new(AtomicBool::new(false));
    let runs = ran.clone();
    let act = tool("act", move |_, _| {
        runs.store(true, SeqCst);
        async { Ok(ToolValue::text("acted")) }.boxed()
    });
    let stepped = Arc::new(Mutex::new(None));
    let result = stepped.clone();
    let policy = policy(move |session| {
        let result = result.clone();
        async move {
            let request = session.build_request().await?;
            let cx = session.cx().clone();
            let step = tokio::select! {
                biased;
                step = session.step(request, ONE) => step.map(drop),
                _ = cx.wait_for_delivery() => panic!("nothing is delivered"),
            };
            *result.lock().unwrap() = Some(step);
            done()
        }
        .boxed()
    });
    let agent = Agent::new(provider([calls("act", &["a"])]), policy).tool(act);
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    gate.reached().await;
    handle.interrupt(None).unwrap();
    gate.open();
    handle.join().await.unwrap();
    let stepped = stepped.lock().unwrap().take().unwrap();
    assert!(matches!(stepped, Err(Error::Interrupted)), "{stepped:?}");
    assert!(!ran.load(SeqCst), "the interrupted step ran its tool");
    check_settled(&harness, &journal).await;
}

/// `AgentHandle::interrupt_delivery` interrupts "the work that serves `delivery`": the step that
/// answers it is running a tool. The policy also waits for the next delivery, from after the step
/// began, so that the agent does not rest between taking `delivery` and serving it.
#[tokio::test]
async fn an_interrupt_of_a_delivery_reaches_the_step_that_serves_it_though_the_policy_also_waits() {
    let (harness, journal) = faulty(|_, _| None);
    let running = Gate::new();
    let runs = running.clone();
    let act = tool("act", move |_, _| {
        let runs = runs.clone();
        async move {
            runs.hold().await;
            Ok(ToolValue::text("acted"))
        }
        .boxed()
    });
    let policy = policy(move |session| {
        async move {
            session.recv().await?;
            let request = session.build_request().await?;
            let cx = session.cx().clone();
            let step = tokio::select! {
                biased;
                step = session.step(request, ONE) => step.map(drop),
                _ = cx.wait_for_delivery() => panic!("nothing else is delivered"),
            };
            assert!(matches!(step, Err(Error::Interrupted)), "{step:?}");
            done()
        }
        .boxed()
    });
    let agent = Agent::new(provider([calls("act", &["a"])]), policy).tool(act);
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    let delivery = harness.endpoint().send(handle.id(), text_content("work")).unwrap();
    running.reached().await;
    handle.interrupt_delivery(delivery, None).unwrap();
    yields().await;
    running.open();
    let joined = handle.join().await;
    assert!(joined.is_ok(), "{joined:?}");
    check_settled(&harness, &journal).await;
}

/// `usage` counts what `AgentHandle::usage` does, "and for a reply journaled without one (by
/// `Session::append_reply`...) the usage on its `MessageAppended`".
#[tokio::test]
async fn the_usage_of_an_appended_reply_counts_though_a_sample_follows_it() {
    let (harness, journal) = faulty(|_, _| None);
    let used = |input_tokens| Usage { input_tokens, ..Usage::default() };
    let policy = policy(move |session| {
        async move {
            let request = session.build_request().await?;
            let reply = Arc::new(Message::assistant("made elsewhere"));
            session.append_reply(Outcome::new(reply, StopReason::EndTurn, used(100))).await?;
            session.sample(request).await?;
            done()
        }
        .boxed()
    });
    let agent = Agent::new(provider([Step::text("sampled").usage(used(1))]), policy);
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    handle.join().await.unwrap();
    let records: Vec<Record> = journal.load(handle.id()).try_collect().await.unwrap();
    assert_eq!(harness_core::usage(records), handle.usage());
}

/// Fails the write of a [`Mark`] once it is let go.
struct FailsMarks {
    memory: Arc<MemoryJournal>,
    gate: Arc<Gate>,
}

#[async_trait]
impl Journal for FailsMarks {
    async fn append(&self, events: &[Arc<Event>]) -> harness_core::Result<()> {
        if is_mark(events) {
            self.gate.hold().await;
            return Err(Error::Journal("the disk is full".into()));
        }
        self.memory.append(events).await
    }

    fn load(&self, agent: AgentId) -> BoxStream<'static, harness_core::Result<Record>> {
        self.memory.load(agent)
    }

    fn agents(&self) -> BoxStream<'static, harness_core::Result<AgentId>> {
        self.memory.agents()
    }
}

/// `Router::retire`: "whatever happens next under the id is published after" an agent's end, so
/// its own events come before. The write of a dropped sample's reply is never made, as the one
/// before it fails.
#[tokio::test]
async fn nothing_of_an_agent_is_published_after_its_finish() {
    let (memory, gate) = (Arc::new(MemoryJournal::new()), Gate::new());
    let journal = FailsMarks { memory: memory.clone(), gate: gate.clone() };
    let harness = Harness::builder(Arc::new(journal)).build();
    let mut events = harness.subscribe(common::cap(100));
    let policy = policy(move |session| {
        let gate = gate.clone();
        async move {
            let request = session.build_request().await?;
            let cx = session.cx().clone();
            let record = tokio::spawn(async move { cx.record(&Mark).await });
            gate.reached().await;
            assert!(common::drop_after(20, session.sample(request)).await.is_none());
            gate.open();
            assert!(record.await.unwrap().is_err());
            done()
        }
        .boxed()
    });
    let agent = Agent::new(provider([Step::text("sampled")]), policy);
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    assert!(matches!(handle.join().await, Err(Error::Journal(_))));
    harness.shutdown().await;
    let mut seen = Vec::new();
    while let Ok(event) = events.recv().await {
        seen.push(event.tag().to_string());
    }
    assert_eq!(seen.last().unwrap(), "agent_finished", "{seen:?}");
}

/// docs/spec.md: "A journal write already asked for still completes and takes effect" though the
/// future that asked for it is dropped. Here the last `Cx` of a `Cx::for_test` agent goes with it,
/// while the write waits for the one before.
#[tokio::test]
async fn a_record_asked_for_by_a_test_agent_is_written_though_its_cx_is_dropped() {
    let gate = Gate::new();
    let hold = gate.clone();
    let (harness, journal) =
        faulty(move |append, _| (append == 1).then(|| Fault::Hold(hold.clone())));
    let cx = Cx::for_test(&harness);
    let id = cx.agent_id();
    let [mut first, mut second] =
        [cx.clone(), cx].map(|cx| async move { cx.record(&Mark).await }.boxed());
    assert!(futures::poll!(first.as_mut()).is_pending());
    assert!(futures::poll!(second.as_mut()).is_pending());
    gate.reached().await;
    drop((first, second));
    yields().await;
    gate.open();
    harness.shutdown().await;
    let records: Vec<Record> = journal.load(id).try_collect().await.unwrap();
    assert_eq!(records.len(), 2);
}
