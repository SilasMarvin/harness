//! The event that says how the work a delivery brought ended, and tool calls parked across a
//! restart.

mod common;

use std::num::NonZeroU32;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;

use common::continuing;
use common::turns;
use harness_core::Agent;
use harness_core::AgentId;
use harness_core::Cx;
use harness_core::DeliveryId;
use harness_core::Error;
use harness_core::Event;
use harness_core::Events;
use harness_core::Harness;
use harness_core::Limit;
use harness_core::Policy;
use harness_core::Provider;
use harness_core::StopReason;
use harness_core::Tool;
use harness_core::ToolError;
use harness_core::text_content;
use harness_policies::Chat;
use harness_policies::Collaborative;
use harness_policies::ServeEnd;
use harness_policies::Served;
use harness_policies::Service;
use harness_policies::Turns;
use harness_testing::EchoTool;
use harness_testing::MemoryJournal;
use harness_testing::ScriptedProvider;
use harness_testing::Step;
use serde_json::json;
use tokio::sync::Semaphore;

fn service(turns: Turns) -> Arc<dyn Policy> {
    Arc::new(Service::new(Arc::new(Chat::new(turns))))
}

fn scripted(steps: impl IntoIterator<Item = Step>) -> Arc<dyn Provider> {
    Arc::new(ScriptedProvider::new(steps))
}

/// The end of the first serve in `events` that names `delivery`.
async fn end_of(events: &mut Events, delivery: DeliveryId) -> ServeEnd {
    loop {
        if let Event::Custom(custom) = &*events.recv().await.expect("an end for the delivery")
            && let Some(served) = custom.parse::<Served>()
            && let Served { deliveries, end } = served.unwrap()
            && deliveries.contains(&delivery)
        {
            return end;
        }
    }
}

fn all() -> NonZeroUsize {
    NonZeroUsize::new(4096).unwrap()
}

#[tokio::test]
async fn a_sender_learns_how_each_serve_ended() {
    let call = || Step::tool_use("c", "echo", json!({ "text": "x" }));
    let provider = scripted([
        Step::text("done"),
        Step::text("no").stop(StopReason::Refusal),
        Step::error("boom"),
        call(),
        Step::text("again"),
    ]);
    let limited = Turns { max_turns: NonZeroU32::new(1), ..turns() };
    let harness = Harness::builder(Arc::new(MemoryJournal::new())).build();
    let mut events = harness.subscribe(all());
    let agent = Agent::new(provider, service(limited)).tool(Arc::new(EchoTool));
    let handle = harness.spawn(agent).execute().await.unwrap();
    let main = harness.endpoint();
    let answered = ServeEnd::Answered { stop: Some(StopReason::EndTurn) };
    let refusal = Some(StopReason::Refusal);
    let failed = |error: &str, stop, limit| ServeEnd::Failed { error: error.into(), stop, limit };
    let ends = [
        answered.clone(),
        failed("unexpected stop reason: refusal", refusal, None),
        failed("provider error: Other: boom", None, None),
        failed(
            "budget exceeded: turns per loop limit is 1, spent 1",
            None,
            Some(Limit::TurnsPerLoop),
        ),
        answered,
    ];
    // All are queued before the first is served, and each end names its own.
    let sent: Vec<DeliveryId> =
        ends.iter().map(|_| main.send(handle.id(), text_content("x")).unwrap()).collect();
    for (delivery, end) in sent.into_iter().zip(ends) {
        assert_eq!(end_of(&mut events, delivery).await, end);
    }
    harness.shutdown().await;
}

#[tokio::test]
async fn an_interrupted_delivery_ends_interrupted_even_before_it_is_received() {
    for policy in [service(turns()), Arc::new(Collaborative::new(turns()))] {
        let harness = Harness::builder(Arc::new(MemoryJournal::new())).build();
        let mut events = harness.subscribe(all());
        let agent = Agent::new(scripted([Step::text("next")]), policy);
        let handle = harness.spawn(agent).execute().await.unwrap();
        let main = harness.endpoint();
        // Nothing ran in between, so the agent has yet to receive it.
        let first = main.send(handle.id(), text_content("first")).unwrap();
        handle.interrupt_delivery(first, None).unwrap();
        assert_eq!(end_of(&mut events, first).await, ServeEnd::Interrupted);
        let next = main.send(handle.id(), text_content("next")).unwrap();
        let stop = Some(StopReason::EndTurn);
        assert_eq!(end_of(&mut events, next).await, ServeEnd::Answered { stop });
        harness.shutdown().await;
    }
}

#[tokio::test]
async fn a_subscriber_that_lagged_finds_the_end_in_the_journal() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let mut events = harness.subscribe(NonZeroUsize::new(1).unwrap());
    let agent = Agent::new(scripted([Step::text("done"), Step::text("done")]), service(turns()));
    let handle = harness.spawn(agent).execute().await.unwrap();
    let main = harness.endpoint();
    let delivery = main.send(handle.id(), text_content("x")).unwrap();
    // Once this is answered, the end of the delivery before it has been pushed out of the queue.
    main.request(handle.id(), text_content("y"), Duration::MAX).await.unwrap();
    assert!(matches!(&*events.recv().await.unwrap(), Event::Lagged(_)));
    let ends = journal.records().iter().filter_map(|r| r.custom::<Served>()).flatten().collect();
    let ends: Vec<Served> = ends;
    assert_eq!(ends.iter().filter(|served| served.deliveries.contains(&delivery)).count(), 1);
    harness.shutdown().await;
}

/// Waits, parked, for a permit, then answers.
struct Approval(Arc<Semaphore>);

impl Tool for Approval {
    type Input = harness_testing::EchoInput;
    type Output = String;

    fn name(&self) -> &str {
        "approval"
    }

    fn description(&self) -> &str {
        "Act once approved."
    }

    async fn call(&self, _: Self::Input, cx: Cx) -> Result<String, ToolError> {
        cx.parked(async { self.0.acquire().await.unwrap().forget() }).await?;
        Ok("acted".into())
    }
}

/// An agent under `policy` whose call is parked when its harness shuts down, given `input`.
async fn stopped_while_parked(
    policy: Arc<dyn Policy>,
    as_request: bool,
) -> (Arc<MemoryJournal>, AgentId) {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let mut events = harness.subscribe(all());
    let call = Step::tool_use("c", "approval", json!({ "text": "x" }));
    let agent = Agent::new(scripted([call]), policy)
        .tool(Arc::new(Approval(Arc::new(Semaphore::new(0)))))
        .keep_parked_calls();
    let reservation = harness.reserve_inbox();
    let id = reservation.id();
    let spawn = harness.spawn(agent).inbox(&reservation);
    let spawn = if as_request { spawn } else { spawn.prompt("go") };
    spawn.execute().await.unwrap();
    let main = harness.endpoint();
    let parked = async {
        while !matches!(&*events.recv().await.unwrap(), Event::ToolCallParked(_)) {}
        harness.shutdown().await;
    };
    if as_request {
        let (reply, ()) = tokio::join!(main.request(id, text_content("go"), Duration::MAX), parked);
        assert!(matches!(reply, Err(Error::NoReply(_))), "{reply:?}");
    } else {
        parked.await;
    }
    (journal, id)
}

#[tokio::test]
async fn every_policy_goes_on_with_a_call_that_stayed_parked() {
    let policies: [fn() -> Arc<dyn Policy>; 3] = [
        || Arc::new(Chat::new(turns())),
        || service(turns()),
        || Arc::new(Collaborative::new(turns())),
    ];
    for policy in policies {
        let (journal, id) = stopped_while_parked(policy(), false).await;
        let harness = Harness::builder(journal).build();
        let agent = Agent::new(scripted([Step::text("done")]), policy())
            .tool(Arc::new(Approval(Arc::new(Semaphore::new(1)))))
            .keep_parked_calls();
        let handle = harness.resume(id, agent).execute().await.unwrap();
        handle.close_inbox();
        assert_eq!(handle.join().await.unwrap().text(), "done", "{}", policy().name());
        let history = &handle.snapshot().history;
        let results = history.iter().flat_map(|m| &m.content).filter_map(|b| b.as_tool_result());
        assert_eq!(results.map(|r| r.is_error).collect::<Vec<_>>(), [false]);
        harness.shutdown().await;
    }
}

#[tokio::test]
async fn a_restored_request_with_a_parked_call_is_skipped_and_the_service_goes_on() {
    let (journal, id) = stopped_while_parked(service(turns()), true).await;
    let harness = Harness::builder(journal.clone()).build();
    let agent = Agent::new(scripted([Step::text("fine")]), service(turns()))
        .tool(Arc::new(Approval(Arc::new(Semaphore::new(0)))))
        .keep_parked_calls();
    harness.resume(id, agent).execute().await.unwrap();
    let reply = harness.endpoint().request(id, text_content("next"), Duration::MAX).await;
    assert_eq!(reply.unwrap().text(), "fine");
    let ends: Vec<ServeEnd> = journal
        .records()
        .iter()
        .filter_map(|r| r.custom::<Served>())
        .map(|served| served.unwrap().end)
        .collect();
    let stop = Some(StopReason::EndTurn);
    assert_eq!(ends, [ServeEnd::Skipped, ServeEnd::Answered { stop }]);
    harness.shutdown().await;
}

#[tokio::test]
async fn a_send_that_failed_is_served_again_though_a_request_followed_it() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let mut events = harness.subscribe(all());
    let provider = scripted([Step::error("boom"), Step::text("never").stall_after(0)]);
    let handle = harness.spawn(Agent::new(provider, service(turns()))).execute().await.unwrap();
    let id = handle.id();
    let main = harness.endpoint();
    main.send(id, text_content("send")).unwrap();
    let stop = async {
        for _ in 0..2 {
            while !matches!(&*events.recv().await.unwrap(), Event::ModelCallStarted(_)) {}
        }
        harness.shutdown().await;
    };
    let _ = tokio::join!(main.request(id, text_content("request"), Duration::MAX), stop);

    let harness = Harness::builder(journal).build();
    let provider = Arc::new(ScriptedProvider::new([Step::text("served")]));
    let agent = Agent::new(provider.clone(), service(continuing(1)));
    let resumed = harness.resume(id, agent).execute().await.unwrap();
    resumed.close_inbox();
    assert_eq!(resumed.join().await.unwrap().text(), "served");
    assert_eq!(provider.calls(), 1);
    harness.shutdown().await;
}
