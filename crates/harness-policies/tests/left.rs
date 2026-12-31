//! What a policy does with the records earlier runs left, one state at a time.

mod common;

use std::sync::Arc;

use common::Model;
use common::continuing;
use common::says;
use harness_core::Agent;
use harness_core::AgentId;
use harness_core::DeliveryId;
use harness_core::Error;
use harness_core::Event;
use harness_core::Harness;
use harness_core::Journal;
use harness_core::Lineage;
use harness_core::Message;
use harness_core::Policy;
use harness_core::Result;
use harness_core::StopReason;
use harness_core::Usage;
use harness_core::event::AgentInterrupted;
use harness_core::event::AgentSpawned;
use harness_core::event::Custom;
use harness_core::event::CustomEvent;
use harness_core::event::MessageAppended;
use harness_core::event::ModelCallCompleted;
use harness_policies::CONTINUE_PROMPT;
use harness_policies::Chat;
use harness_policies::ServeEnd;
use harness_policies::Served;
use harness_policies::Service;
use harness_policies::Serving;
use harness_testing::MemoryJournal;
use serde_json::json;

/// Something an earlier run journaled.
#[derive(Clone)]
enum Left {
    Spawned,
    User(&'static str),
    Reply(StopReason),
    Interrupted,
    Began(u64, bool),
    Ended(u64, ServeEnd),
}

/// The delivery with `number`.
fn delivery(number: u64) -> DeliveryId {
    let inbox = "018f0000-0000-7000-8000-000000000000";
    serde_json::from_value(json!({ "inbox": inbox, "number": number })).unwrap()
}

fn custom<E: CustomEvent>(agent: AgentId, event: &E) -> Event {
    let data = serde_json::to_value(event).unwrap();
    Custom { agent, kind: E::KIND.into(), data, durable: true }.into()
}

fn appended(agent: AgentId, message: Message, stop: Option<StopReason>) -> Event {
    MessageAppended { agent, message: Arc::new(message), usage: None, stop, counted: false }.into()
}

/// The events of `left`, whose first is the agent's first.
fn events(agent: AgentId, left: &[Left]) -> Vec<Event> {
    let mut events = Vec::new();
    for item in left.iter().cloned() {
        match item {
            Left::Spawned => {
                let (lineage, resumed) = (Lineage::root(), !events.is_empty());
                let policy = "Service".into();
                let (name, after, tool_use, lifetime) = (None, None, None, None);
                events.push(
                    AgentSpawned {
                        agent,
                        lineage,
                        policy,
                        name,
                        resumed,
                        after,
                        tool_use,
                        lifetime,
                    }
                    .into(),
                );
            }
            Left::User(text) => events.push(appended(agent, Message::user(text), None)),
            Left::Reply(stop) => {
                events.push(appended(agent, Message::assistant("par"), Some(stop.clone())));
                let usage = Usage::default();
                let (attempt, model) = (None, None);
                events.push(
                    ModelCallCompleted {
                        agent,
                        call: 1,
                        turn: Some(1),
                        attempt,
                        model,
                        stop,
                        usage,
                    }
                    .into(),
                );
            }
            Left::Interrupted => events.push(AgentInterrupted { agent, note: false }.into()),
            Left::Began(number, requests_only) => {
                let deliveries = vec![delivery(number)];
                events.push(custom(agent, &Serving { deliveries, requests_only, at_start: false }));
            }
            Left::Ended(number, end) => {
                let deliveries = if number == 0 { vec![] } else { vec![delivery(number)] };
                events.push(custom(agent, &Served { deliveries, end }));
            }
        }
    }
    events
}

/// Resumes an agent that left `left`. Returns its result, how often it called the model, and the
/// ends it recorded.
async fn resume(
    left: &[Left],
    policy: Arc<dyn Policy>,
    model: Arc<Model>,
) -> (Result<String>, usize, Vec<Served>) {
    let (agent, journal) = (AgentId::new(), Arc::new(MemoryJournal::new()));
    for event in events(agent, left) {
        journal.append(&[Arc::new(event)]).await.unwrap();
    }
    let before = journal.records().len();
    let harness = Harness::builder(journal.clone()).build();
    let handle = harness.resume(agent, Agent::new(model.clone(), policy)).execute().await.unwrap();
    handle.close_inbox();
    let result = handle.join().await.map(|answer| answer.text());
    harness.shutdown().await;
    let records = journal.records();
    let ends = records[before..].iter().filter_map(|r| r.custom::<Served>());
    (result, model.calls(), ends.map(|served| served.unwrap()).collect())
}

#[tokio::test]
async fn a_resumed_service_serves_what_is_owed_and_ends_what_is_open() {
    use Left::*;
    let failed = || ServeEnd::Failed { error: "boom".into(), stop: None, limit: None };
    let done = || ServeEnd::Answered { stop: Some(StopReason::EndTurn) };
    let served = |number, end| {
        let deliveries = if number == 0 { vec![] } else { vec![delivery(number)] };
        Served { deliveries, end }
    };
    let request_failed = [Spawned, Began(1, true), User("request"), Ended(1, failed())];
    let after_request = |more: &[Left]| -> Vec<Left> { [&request_failed[..], more].concat() };
    let cases = [
        (
            "an interrupted serve whose end was not recorded",
            vec![Spawned, Began(1, false), User("send"), Interrupted],
            0,
            vec![served(1, ServeEnd::Interrupted)],
        ),
        (
            "a cut-off reply whose serve ended",
            vec![
                Spawned,
                Began(1, false),
                User("send"),
                Reply(StopReason::MaxTokens),
                Ended(1, failed()),
            ],
            0,
            vec![],
        ),
        (
            "a send lost before its message, after a request that failed",
            after_request(&[Began(2, false)]),
            0,
            vec![served(0, ServeEnd::Skipped)],
        ),
        (
            "the same, once a run has skipped the request",
            after_request(&[Began(2, false), Spawned, Ended(0, ServeEnd::Skipped)]),
            0,
            vec![served(0, ServeEnd::Skipped)],
        ),
        (
            "a prompt of a run that stopped at once, after a request that failed",
            after_request(&[Spawned, User("prompt")]),
            1,
            vec![served(0, done())],
        ),
        (
            "a send whose serve did not end",
            after_request(&[Began(2, false), User("send")]),
            1,
            vec![served(2, done())],
        ),
    ];
    for (case, left, calls, ends) in cases {
        let model = Model::new(|_| says("answer", StopReason::EndTurn));
        let service = Service::new(Arc::new(Chat::new(continuing(1))));
        let (result, called, ended) = resume(&left, Arc::new(service), model).await;
        result.expect(case);
        assert_eq!((called, ended), (calls, ends), "{case}");
    }
}

#[tokio::test]
async fn replies_cut_off_before_a_crash_count_toward_the_bound() {
    use Left::*;
    let cut = || Reply(StopReason::MaxTokens);
    let chat = || Arc::new(Chat::new(continuing(1)));
    let is_cut_off = |result: &Result<String>| {
        matches!(result, Err(Error::UnexpectedStop(StopReason::MaxTokens)))
    };

    let twice = [Spawned, User("go"), cut(), User(CONTINUE_PROMPT), cut()];
    let (result, calls, _) = resume(&twice, chat(), Model::new(|_| unreachable!())).await;
    assert!(is_cut_off(&result) && calls == 0, "{result:?}, {calls} calls");

    let model = Model::new(|_| says("par", StopReason::MaxTokens));
    let (result, calls, _) = resume(&twice[..4], chat(), model).await;
    assert!(is_cut_off(&result) && calls == 1, "{result:?}, {calls} calls");

    // A finished reply that the user answers with the same words is not one of them.
    let asked = [Spawned, User("go"), Reply(StopReason::EndTurn), User(CONTINUE_PROMPT)];
    let model = Model::new(|request| match request.messages.len() {
        3 => says("par", StopReason::MaxTokens),
        _ => says("tial", StopReason::EndTurn),
    });
    let (result, calls, _) = resume(&asked, chat(), model).await;
    assert_eq!((result.unwrap().as_str(), calls), ("tial", 2));
}
