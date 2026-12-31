//! Policies resumed from what a crash kept of their run.

mod common;

use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::Duration;

use common::Model;
use common::compacted;
use common::continuing;
use common::journal_of;
use common::says;
use common::turns;
use common::uses;
use harness_core::Agent;
use harness_core::AgentId;
use harness_core::Block;
use harness_core::Content;
use harness_core::DeliveryId;
use harness_core::Event;
use harness_core::Harness;
use harness_core::ModelRequest;
use harness_core::Policy;
use harness_core::Record;
use harness_core::Result;
use harness_core::Role;
use harness_core::StopReason;
use harness_core::ToolUse;
use harness_core::text_content;
use harness_policies::CONTINUE_PROMPT;
use harness_policies::Chat;
use harness_policies::Collaborative;
use harness_policies::ServeEnd;
use harness_policies::Served;
use harness_policies::Service;
use harness_policies::StructuredOutput;
use harness_testing::EchoTool;
use harness_testing::MemoryJournal;
use serde_json::json;

/// Cut off once, then finished.
fn cut_off_once(request: &ModelRequest) -> (Content, StopReason) {
    match request.messages.iter().any(|m| m.role == Role::Assistant) {
        false => says("par", StopReason::MaxTokens),
        true => says("tial", StopReason::EndTurn),
    }
}

/// Calls `echo` once, then answers.
fn echo_once(request: &ModelRequest) -> (Content, StopReason) {
    match request.messages.iter().any(|m| m.role == Role::Assistant) {
        false => uses("c1", "echo"),
        true => says("one call too many", StopReason::EndTurn),
    }
}

/// Runs `policy` on `prompt`, and returns its agent and its records up to and including the first
/// that `last` holds for.
async fn kept(
    policy: Arc<dyn Policy>,
    model: Arc<Model>,
    last: impl Fn(&Event) -> bool,
) -> (AgentId, Vec<Record>) {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let agent = Agent::new(model, policy).tool(Arc::new(EchoTool));
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    handle.close_inbox();
    handle.join().await.unwrap();
    harness.shutdown().await;
    let records = journal.records();
    let end = records.iter().position(|r| last(&r.event)).expect("a record to end with");
    (handle.id(), records[..=end].to_vec())
}

/// Resumes `id` from `records` and returns what it finishes with once its inbox is closed.
async fn resumed(
    id: AgentId,
    records: &[Record],
    policy: Arc<dyn Policy>,
    model: Arc<Model>,
) -> Result<String> {
    let harness = Harness::builder(journal_of(records).await).build();
    let agent = Agent::new(model, policy).tool(Arc::new(EchoTool));
    let handle = harness.resume(id, agent).execute().await.unwrap();
    handle.close_inbox();
    let result = handle.join().await.map(|answer| answer.text());
    harness.shutdown().await;
    result
}

fn is_message(event: &Event, role: Role) -> bool {
    matches!(event, Event::MessageAppended(appended) if appended.message.role == role)
}

#[tokio::test]
async fn a_cut_off_reply_is_continued_after_a_crash() {
    let policies: [fn() -> Arc<dyn Policy>; 3] = [
        || Arc::new(Chat::new(continuing(1))),
        || Arc::new(Collaborative::new(continuing(1))),
        || Arc::new(Service::new(Arc::new(Chat::new(continuing(1))))),
    ];
    for policy in policies {
        let cut_off = |event: &Event| is_message(event, Role::Assistant);
        let (id, records) = kept(policy(), Model::new(cut_off_once), cut_off).await;
        let model = Model::new(cut_off_once);
        let result = resumed(id, &records, policy(), model.clone()).await;
        assert_eq!(result.unwrap(), "tial", "{}", policy().name());
        assert_eq!(model.calls(), 1);
    }
}

#[tokio::test]
async fn a_finish_tool_that_succeeded_finishes_after_a_crash() {
    let policy = || Arc::new(Collaborative::new(turns()).finish_on_tool("echo"));
    let succeeded = |event: &Event| is_message(event, Role::Tool);
    let (id, records) = kept(policy(), Model::new(echo_once), succeeded).await;
    let model = Model::new(echo_once);
    resumed(id, &records, policy(), model.clone()).await.unwrap();
    assert_eq!(model.calls(), 0);
}

#[tokio::test]
async fn a_pending_prompt_is_served_whatever_records_are_left() {
    // A service that answers a request is resumed with a prompt and stops before it serves it.
    let answer = |_: &harness_core::ModelRequest| says("answer", StopReason::EndTurn);
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let first = harness.spawn(Agent::new(Model::new(answer), service())).execute().await.unwrap();
    let request = harness.endpoint();
    request.request(first.id(), text_content("q"), Duration::MAX).await.unwrap();
    harness.shutdown().await;

    let id = first.id();
    let journal = journal_of(&journal.records()).await;
    // One more append: the resume, with its prompt.
    journal.fail_after(1);
    let harness = Harness::builder(journal.clone()).build();
    let agent = Agent::new(Model::new(answer), service());
    let stopped = harness.resume(id, agent).prompt("a prompt").execute().await.unwrap();
    stopped.join().await.unwrap_err();
    harness.shutdown().await;

    // Resumed again with other instructions, it stops there too: that wrote a checkpoint.
    let journal = journal_of(&journal.records()).await;
    journal.fail_after(1);
    let harness = Harness::builder(journal.clone()).build();
    let agent = Agent::new(Model::new(answer), service()).instructions("be brief");
    harness.resume(id, agent).execute().await.unwrap().join().await.unwrap_err();
    harness.shutdown().await;

    for records in [journal.records(), compacted(journal.records())] {
        let model = Model::new(answer);
        resumed(id, &records, service(), model.clone()).await.unwrap();
        assert_eq!(model.calls(), 1, "the prompt is served, of {} records", records.len());
    }
}

/// Answers the latest input by naming every user message since the reply before it.
fn answers_all(request: &ModelRequest) -> (Content, StopReason) {
    let unanswered = request.messages.iter().rev().take_while(|m| m.role != Role::Assistant);
    let mut asked: Vec<String> =
        unanswered.filter(|m| m.role == Role::User).map(|m| m.text()).collect();
    asked.reverse();
    match asked.iter().any(|text| text == "refuse") {
        true => says("no", StopReason::Refusal),
        false => says(&format!("answer to {}", asked.join("+")), StopReason::EndTurn),
    }
}

fn service() -> Arc<dyn Policy> {
    Arc::new(Service::new(Arc::new(Chat::new(turns()))))
}

/// What became of the deliveries and prompts of one agent, over all its runs.
#[derive(Default)]
struct Outcome {
    /// Every answer, in order.
    answers: Vec<String>,
    /// Every end recorded, with the deliveries it names.
    ends: Vec<(Vec<DeliveryId>, ServeEnd)>,
}

impl Outcome {
    fn of(records: &[Record]) -> Self {
        let mut outcome = Self::default();
        for record in records {
            if let Some(served) = record.custom::<Served>() {
                let served = served.unwrap();
                outcome.ends.push((served.deliveries, served.end));
            } else if let Event::MessageAppended(appended) = &*record.event
                && appended.stop.is_some()
            {
                outcome.answers.push(appended.message.text());
            }
        }
        outcome
    }

    fn ends_naming(&self, delivery: DeliveryId) -> Vec<&ServeEnd> {
        let named = self.ends.iter().filter(|(named, _)| named.contains(&delivery));
        named.map(|(_, end)| end).collect()
    }
}

/// One run of a service on `journal`: resumes `id`, or starts it with a prompt. Sends a message,
/// makes a request and sends one the model refuses, each once the one before is served, and stops
/// as soon as the journal fails. Returns the sent deliveries by their text.
async fn first_run(journal: Arc<MemoryJournal>, id: AgentId) -> Vec<(&'static str, DeliveryId)> {
    let harness = Harness::builder(journal).build();
    let reservation = harness.reserve_inbox_at(id).unwrap();
    let agent = Agent::new(Model::new(answers_all), service());
    let mut sent = Vec::new();
    let spawned = harness.spawn(agent).prompt("prompt").inbox(&reservation).execute().await;
    if let Ok(handle) = spawned {
        let main = harness.endpoint();
        let mut send = |text: &'static str| {
            sent.extend(main.send(id, text_content(text)).ok().map(|delivery| (text, delivery)));
        };
        send("send");
        let request = main.request(id, text_content("request"), Duration::MAX);
        let _ = request.await;
        send("refuse");
        handle.close_inbox();
        let _ = handle.join().await;
    }
    harness.shutdown().await;
    sent
}

/// Resumes `id` on `journal`, with `instructions` if given, and closes its inbox. Returns what it
/// asked the model.
async fn next_run(
    journal: Arc<MemoryJournal>,
    id: AgentId,
    instructions: Option<&str>,
) -> Vec<String> {
    let harness = Harness::builder(journal).build();
    let model = Model::new(answers_all);
    let mut agent = Agent::new(model.clone(), service());
    if let Some(instructions) = instructions {
        agent = agent.instructions(instructions);
    }
    if let Ok(handle) = harness.resume(id, agent).execute().await {
        handle.close_inbox();
        let _ = handle.join().await;
    }
    harness.shutdown().await;
    model.asked()
}

fn has_message(records: &[Record], text: &str) -> bool {
    let kept =
        |r: &Record| matches!(&*r.event, Event::MessageAppended(a) if a.message.text() == text);
    records.iter().any(kept)
}

/// Kills a service at every journal append, resumes it, kills that at every append too, and resumes
/// what is left, with the superseded records there and gone.
#[tokio::test]
async fn a_service_killed_at_any_append_ends_every_serve_once() {
    let mut first = 1;
    loop {
        let (journal, id) = (Arc::new(MemoryJournal::new()), AgentId::new());
        journal.fail_after(first);
        let sent = first_run(journal.clone(), id).await;
        let kept = journal.records();
        let whole = kept.iter().any(|r| matches!(&*r.event, Event::AgentFinished(_)));

        for instructions in [None, Some("be brief")] {
            let mut second = 1;
            loop {
                let journal = journal_of(&kept).await;
                journal.fail_after(second);
                let asked = next_run(journal.clone(), id, instructions).await;
                let middle = journal.records();
                let done = middle[kept.len()..]
                    .iter()
                    .any(|r| matches!(&*r.event, Event::AgentFinished(_)));
                for compact in [false, true] {
                    let case = format!(
                        "killed after {first} appends, then {second} with {instructions:?}, \
                         compacted: {compact}"
                    );
                    let start = if compact { compacted(middle.clone()) } else { middle.clone() };
                    let journal = journal_of(&start).await;
                    let mut asked = asked.clone();
                    asked.extend(next_run(journal.clone(), id, None).await);
                    check_serves(&case, &kept, &middle, &journal.records()[start.len()..], &sent);
                    // A run that wrote a checkpoint and stopped before its first event may have
                    // been given a prompt that the checkpoint hides, so what it left is served.
                    let in_doubt = instructions.is_some() && second == 1;
                    assert!(
                        in_doubt || !asked.iter().any(|text| text == "request"),
                        "{case}: a restored request is not served: {asked:?}"
                    );
                }
                if done {
                    break;
                }
                second += 1;
            }
        }
        if whole {
            break;
        }
        first += 1;
    }
    assert!(first > 10, "it was killed at {first} appends");
}

/// Checks a service's records: `kept` of its first run, `middle` that and its second, and `last`
/// of its third.
fn check_serves(
    case: &str,
    kept: &[Record],
    middle: &[Record],
    last: &[Record],
    sent: &[(&'static str, DeliveryId)],
) {
    let all: Vec<Record> = middle.iter().chain(last).cloned().collect();
    let outcome = Outcome::of(&all);
    let answered = |text: &str| outcome.answers.iter().filter(|a| *a == text).count();
    assert_eq!(answered("answer to prompt"), 1, "{case}: {:?}", outcome.answers);
    for (text, delivery) in sent {
        let ends = outcome.ends_naming(*delivery);
        if !has_message(kept, text) {
            assert!(ends.is_empty(), "{case}: {text} was lost with the inbox: {ends:?}");
            continue;
        }
        let [end] = ends[..] else { panic!("{case}: {text} ended as {ends:?}") };
        match *text {
            "refuse" => {
                let stop = Some(StopReason::Refusal);
                assert!(matches!(end, ServeEnd::Failed { stop: s, .. } if *s == stop), "{case}");
                assert_eq!(answered("no"), 1, "{case}");
            }
            _ => {
                assert_eq!(*end, ServeEnd::Answered { stop: Some(StopReason::EndTurn) }, "{case}");
                assert_eq!(answered("answer to send"), 1, "{case}: {:?}", outcome.answers);
            }
        }
    }
    assert!(answered("answer to request") <= 1, "{case}");
}

/// Calls `echo` until it succeeds, is cut off, and finishes once asked to go on.
fn works(request: &ModelRequest) -> (Content, StopReason) {
    let last = request.messages.last().unwrap();
    match last.content.first().and_then(Block::as_tool_result) {
        Some(result) if !result.is_error => says("par", StopReason::MaxTokens),
        Some(_) => uses("again", "echo"),
        None if last.text() == CONTINUE_PROMPT => says("tial", StopReason::EndTurn),
        None => uses("first", "echo"),
    }
}

/// Kills each policy at every journal append and resumes it: it ends as if it had not been killed,
/// and no reply it had is asked for again.
#[tokio::test]
async fn a_policy_killed_at_any_append_ends_as_it_would_have() {
    let chat = || Arc::new(Chat::new(continuing(1)));
    let finish_tool = || Collaborative::new(continuing(1)).finish_on_tool("echo");
    type Make<'a> = &'a dyn Fn() -> Arc<dyn Policy>;
    let policies: [(&str, Make<'_>, &str, usize); 4] = [
        ("Chat", &|| chat(), "tial", 0),
        ("Service", &|| Arc::new(Service::new(chat())), "tial", 1),
        ("Collaborative", &|| Arc::new(Collaborative::new(continuing(1))), "tial", 1),
        ("Collaborative, finish tool", &|| Arc::new(finish_tool()), "", 1),
    ];
    for (name, policy, answer, ends) in policies {
        for killed_after in 1.. {
            let case = format!("{name}, killed after {killed_after} appends");
            let journal = Arc::new(MemoryJournal::new());
            journal.fail_after(killed_after);
            let harness = Harness::builder(journal.clone()).build();
            let agent = Agent::new(Model::new(works), policy()).tool(Arc::new(EchoTool));
            let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
            handle.close_inbox();
            let whole = handle.join().await.is_ok();
            harness.shutdown().await;

            let kept = journal.records();
            let journal = journal_of(&kept).await;
            let harness = Harness::builder(journal.clone()).build();
            let model = Model::new(works);
            let agent = Agent::new(model.clone(), policy()).tool(Arc::new(EchoTool));
            let handle = harness.resume(handle.id(), agent).execute().await.unwrap();
            handle.close_inbox();
            assert_eq!(handle.join().await.expect(&case).text(), answer, "{case}");
            harness.shutdown().await;

            let records = journal.records();
            let new = Outcome::of(&records[kept.len()..]).answers;
            assert_eq!(model.calls(), new.len(), "{case}");
            let outcome = Outcome::of(&records);
            for text in ["par", "tial"] {
                let count = outcome.answers.iter().filter(|a| *a == text).count();
                assert_eq!(count, usize::from(!answer.is_empty()), "{case}: {text}");
            }
            assert_eq!(outcome.ends.len(), ends, "{case}: {:?}", outcome.ends);
            if whole {
                assert_eq!(model.calls(), 0, "{case}");
                break;
            }
        }
    }
}

/// Replies with no JSON until it is told that its reply was rejected.
fn wrong_then_right(request: &ModelRequest) -> (Content, StopReason) {
    match request.messages.iter().any(|m| m.text().contains("could not be used")) {
        false => says("Sure! The numbers are one and two.", StopReason::EndTurn),
        true => says("[1, 2]", StopReason::EndTurn),
    }
}

/// A service whose inner policy takes only a list of numbers, within `attempts`.
fn numbers(attempts: u32) -> Arc<dyn Policy> {
    let attempts = NonZeroU32::new(attempts).unwrap();
    Arc::new(Service::new(Arc::new(StructuredOutput::<Vec<u32>>::new(turns(), attempts))))
}

#[tokio::test]
async fn a_reply_the_inner_policy_rejects_is_no_answer_after_a_crash() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let agent = Agent::new(Model::new(wrong_then_right), numbers(3));
    let handle = harness.spawn(agent).execute().await.unwrap();
    let delivery = harness.endpoint().send(handle.id(), text_content("two numbers")).unwrap();
    handle.close_inbox();
    assert_eq!(handle.join().await.unwrap().text(), "[1, 2]");
    harness.shutdown().await;

    // The process stopped once the first reply was journaled.
    let records = journal.records();
    let end = records.iter().position(|r| is_message(&r.event, Role::Assistant)).unwrap();
    let journal = journal_of(&records[..=end]).await;
    let harness = Harness::builder(journal.clone()).build();
    let model = Model::new(wrong_then_right);
    let agent = Agent::new(model.clone(), numbers(3));
    let handle = harness.resume(handle.id(), agent).execute().await.unwrap();
    handle.close_inbox();
    let answer = handle.join().await.unwrap();
    harness.shutdown().await;

    let records = journal.records();
    let served: Vec<Served> = records.iter().filter_map(|r| r.custom()?.ok()).collect();
    assert_eq!(served.len(), 1);
    assert_eq!(served[0].deliveries, [delivery]);
    assert!(matches!(served[0].end, ServeEnd::Answered { .. }));
    assert_eq!(answer.text(), "[1, 2]", "after {} model calls", model.calls());
}

#[tokio::test]
async fn the_reply_of_a_failed_serve_is_not_the_result_of_a_resumed_service() {
    let last = |event: &Event| matches!(event, Event::AgentFinished(_));
    for (attempts, result, calls) in [(1, "", 1), (2, "[1, 2]", 2)] {
        let model = Model::new(wrong_then_right);
        let (id, records) = kept(numbers(attempts), model.clone(), last).await;
        assert_eq!(model.calls(), calls);
        for records in [compacted(records.clone()), records] {
            let model = Model::new(wrong_then_right);
            let resumed = resumed(id, &records, numbers(attempts), model.clone()).await;
            assert_eq!((resumed.unwrap().as_str(), model.calls()), (result, 0), "{attempts}");
        }
    }
}

#[tokio::test]
async fn an_answer_stays_the_result_when_a_later_delivery_cannot_be_appended() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let agent = Agent::new(Model::new(answers_all), service());
    let handle = harness.spawn(agent).prompt("prompt").execute().await.unwrap();
    harness.endpoint().send(handle.id(), unappendable()).unwrap();
    handle.close_inbox();
    assert_eq!(handle.join().await.unwrap().text(), "answer to prompt");
    harness.shutdown().await;
    let model = Model::new(answers_all);
    let result = resumed(handle.id(), &journal.records(), service(), model.clone()).await;
    assert_eq!((result.unwrap().as_str(), model.calls()), ("answer to prompt", 0));
}

/// Content no user message may hold.
fn unappendable() -> Content {
    vec![Block::ToolUse(ToolUse { id: "c1".into(), name: "echo".into(), input: json!({}) })]
}

/// One run of a batching service, given two sends with one that cannot be appended between them.
async fn batch_run(journal: Arc<MemoryJournal>, id: AgentId) -> Vec<DeliveryId> {
    let harness = Harness::builder(journal).build();
    let inbox = harness.reserve_inbox_at(id).unwrap();
    let contents = [text_content("a"), unappendable(), text_content("c")];
    let main = harness.endpoint();
    let sent = contents.map(|content| main.send(id, content).unwrap());
    let policy = Service::new(Arc::new(Chat::new(turns()))).batch_deliveries();
    let agent = Agent::new(Model::new(answers_all), Arc::new(policy));
    if let Ok(handle) = harness.spawn(agent).inbox(&inbox).execute().await {
        handle.close_inbox();
        let _ = handle.join().await;
    }
    harness.shutdown().await;
    sent.to_vec()
}

#[tokio::test]
async fn a_batch_killed_at_any_append_ends_every_delivery_in_it_once() {
    let mut first = 1;
    loop {
        let (journal, id) = (Arc::new(MemoryJournal::new()), AgentId::new());
        journal.fail_after(first);
        let sent = batch_run(journal.clone(), id).await;
        let kept = journal.records();
        let journal = journal_of(&kept).await;
        next_run(journal.clone(), id, None).await;
        let outcome = Outcome::of(&journal.records());
        let answered = |ends: &[&ServeEnd]| matches!(ends, [ServeEnd::Answered { .. }]);
        for (delivery, text) in [(sent[0], "a"), (sent[2], "c")] {
            let ends = outcome.ends_naming(delivery);
            let expected = if has_message(&kept, text) { answered(&ends) } else { ends.is_empty() };
            assert!(expected, "killed after {first} appends: {text} ended as {ends:?}");
        }
        let ends = outcome.ends_naming(sent[1]);
        let refused = matches!(ends[..], [] | [ServeEnd::Failed { .. }]);
        assert!(refused, "killed after {first} appends: {ends:?}");
        if kept.iter().any(|r| matches!(&*r.event, Event::AgentFinished(_))) {
            break;
        }
        first += 1;
    }
    assert!(first > 5, "it was killed at {first} appends");
}
