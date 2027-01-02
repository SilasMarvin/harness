use std::num::NonZeroU32;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;

use harness_core::Agent;
use harness_core::Error;
use harness_core::Harness;
use harness_core::NoopJournal;
use harness_core::Role;
use harness_core::text_content;
use harness_policies::CONTINUE_PROMPT;
use harness_policies::OnMaxTokens;
use harness_policies::OnRefused;
use harness_policies::REJECTED_PROMPT;
use harness_policies::Service;
use harness_policies::StructuredOutput;
use harness_policies::Turns;
use harness_testing::ScriptedProvider;
use harness_testing::Step;
use schemars::JsonSchema;
use serde::Deserialize;

#[derive(Debug, Deserialize, JsonSchema, PartialEq)]
struct Count {
    /// How many.
    n: u32,
}

/// Accepts a `Count` whose `n` is positive, within `max_attempts` attempts.
fn positive(max_attempts: u32) -> StructuredOutput<Count> {
    StructuredOutput::<Count>::new(turns(), NonZeroU32::new(max_attempts).unwrap())
        .check(|c, _| if c.n > 0 { Ok(()) } else { Err("n must be positive".into()) })
}

#[tokio::test(flavor = "multi_thread")]
async fn rejected_replies_are_answered_with_the_reason_until_one_is_accepted() {
    let provider = Arc::new(ScriptedProvider::new(vec![
        Step::text("about three"),
        Step::text("```json\n{\"n\": 0}\n```"),
        Step::text("{\"n\": 2}"),
    ]));
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let agent = Agent::new(provider.clone(), Arc::new(positive(3)));
    let handle = harness.spawn(agent).prompt("count").execute().await.unwrap();
    let reply = handle.join().await.unwrap();
    assert_eq!(StructuredOutput::<Count>::parse(&reply.text()).unwrap(), Count { n: 2 });

    let history = handle.snapshot().history.clone();
    let feedback: Vec<String> =
        history.iter().skip(1).filter(|m| m.role == Role::User).map(|m| m.text()).collect();
    assert_eq!(feedback.len(), 2, "each rejected reply stays in history with the reason");
    assert!(feedback[0].contains("not valid JSON"), "{}", feedback[0]);
    assert_eq!(feedback[1], REJECTED_PROMPT.replace("{reason}", "n must be positive"));
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn too_many_rejected_replies_fail_the_agent() {
    let provider = Arc::new(ScriptedProvider::new(vec![Step::text("no"), Step::text("still no")]));
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let agent = Agent::new(provider.clone(), Arc::new(positive(2)));
    let handle = harness.spawn(agent).prompt("count").execute().await.unwrap();
    let result = handle.join().await;
    assert!(matches!(&result, Err(Error::Failed(m)) if m.contains("2 attempts")), "{result:?}");
    assert_eq!(provider.calls(), 2);
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_resumed_structured_output_checks_its_journaled_reply_before_asking_again() {
    let harness = Harness::builder(Arc::new(harness_testing::MemoryJournal::new())).build();
    let first = Arc::new(ScriptedProvider::new(vec![Step::text("{\"n\": 0}")]));
    let agent = Agent::new(first, Arc::new(positive(1)));
    let handle = harness.spawn(agent).prompt("count").execute().await.unwrap();
    assert!(handle.join().await.is_err(), "n = 0 fails the check");

    let provider = Arc::new(ScriptedProvider::new(vec![Step::text("{\"n\": 5}")]));
    let agent = Agent::new(provider.clone(), Arc::new(positive(3)));
    let resumed = harness.resume(handle.id(), agent).execute().await.unwrap();
    let reply = resumed.join().await.unwrap();
    assert_eq!(StructuredOutput::<Count>::parse(&reply.text()).unwrap(), Count { n: 5 });
    assert_eq!(provider.calls(), 1, "the journaled reply counted as the first attempt");
    let empty = Agent::new(Arc::new(ScriptedProvider::new(Vec::new())), Arc::new(positive(3)));
    let empty = harness.spawn(empty).execute().await.unwrap();
    assert!(matches!(empty.join().await, Err(Error::Failed(_))));
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn new_states_the_schema_at_the_same_place_in_every_request_but_not_in_the_history() {
    let provider =
        Arc::new(ScriptedProvider::new(vec![Step::text("three"), Step::text("{\"n\": 3}")]));
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let agent = Agent::new(provider.clone(), Arc::new(positive(3))).instructions("count");
    let handle = harness.spawn(agent).prompt("how many?").execute().await.unwrap();
    handle.join().await.unwrap();

    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    for request in &requests {
        assert_eq!(request.messages[0].text(), "count");
        assert_eq!(request.messages[1].role, Role::System);
        let schema = request.messages[1].text();
        assert!(schema.contains("JSON Schema") && schema.contains("\"How many.\""), "{schema}");
    }
    let history = handle.snapshot().history.clone();
    let system = history.iter().filter(|m| m.role == Role::System).count();
    assert_eq!(system, 1, "only the instructions are kept");
    harness.shutdown().await;
}

#[derive(Deserialize, JsonSchema)]
#[serde(untagged)]
enum NumberOrText {
    Number(u32),
    Text(String),
}

#[derive(Deserialize, JsonSchema)]
enum Mixed {
    Unknown,
    Known(u32),
}

/// Runs `StructuredOutput::<T>::new` on a reply of `reply` and
/// returns the schema it sent and the value it accepted.
async fn schema_sent<T>(reply: &str) -> (serde_json::Value, T)
where
    T: serde::de::DeserializeOwned + JsonSchema + 'static,
{
    let provider = Arc::new(ScriptedProvider::new(vec![Step::text(reply)]));
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let agent = Agent::new(
        provider.clone(),
        Arc::new(StructuredOutput::<T>::new(turns(), NonZeroU32::new(3).unwrap())),
    );
    let handle = harness.spawn(agent).prompt("answer").execute().await.unwrap();
    let accepted = handle.join().await.expect("the reply is accepted");
    harness.shutdown().await;
    let note = provider.requests()[0].messages[0].text();
    let (_, schema) = note.split_once("JSON Schema: ").unwrap();
    (serde_json::from_str(schema).unwrap(), StructuredOutput::<T>::parse(&accepted.text()).unwrap())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reply_that_need_not_be_an_object_gets_a_schema_that_allows_it() {
    let (untagged, value) = schema_sent::<NumberOrText>("3").await;
    assert!(matches!(value, NumberOrText::Number(3)));
    assert!(untagged.get("type").is_none(), "{untagged}");
    assert_eq!(untagged["anyOf"][0]["type"], "integer", "{untagged}");
    let (mixed, value) = schema_sent::<Mixed>("\"Unknown\"").await;
    assert!(matches!(value, Mixed::Unknown));
    assert!(mixed.get("type").is_none(), "{mixed}");
    assert_eq!(mixed["oneOf"][0]["enum"][0], "Unknown", "{mixed}");

    let parse_text = StructuredOutput::<NumberOrText>::parse("\"x\"");
    assert!(matches!(parse_text, Ok(NumberOrText::Text(t)) if t == "x"));
    let parse_known = StructuredOutput::<Mixed>::parse("{\"Known\": 2}");
    assert!(matches!(parse_known, Ok(Mixed::Known(2))));
}

/// A value with no JSON Schema.
#[derive(Deserialize)]
struct Plain {
    n: u32,
}

#[tokio::test(flavor = "multi_thread")]
async fn described_by_prompt_adds_nothing_to_the_request() {
    let provider = Arc::new(ScriptedProvider::new(vec![Step::text("{\"n\": 3}")]));
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let policy =
        StructuredOutput::<Plain>::described_by_prompt(turns(), NonZeroU32::new(3).unwrap());
    let agent = Agent::new(provider.clone(), Arc::new(policy));
    let handle = harness.spawn(agent).prompt("reply with {\"n\": 3}").execute().await.unwrap();
    let reply = handle.join().await.unwrap();
    assert_eq!(StructuredOutput::<Plain>::parse(&reply.text()).unwrap().n, 3);
    let roles: Vec<Role> = provider.requests()[0].messages.iter().map(|m| m.role).collect();
    assert_eq!(roles, [Role::User]);
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cut_off_reply_is_continued_up_to_the_bound() {
    for (max, accepted) in [(1, true), (0, false)] {
        let provider = Arc::new(ScriptedProvider::new(vec![
            Step::text("{\"n\":").stop(harness_core::StopReason::MaxTokens),
            Step::text("{\"n\": 4}"),
        ]));
        let harness = Harness::builder(Arc::new(NoopJournal)).build();
        let policy = StructuredOutput::<Count>::new(continuing(max), NonZeroU32::new(3).unwrap());
        let agent = Agent::new(provider.clone(), Arc::new(policy));
        let handle = harness.spawn(agent).prompt("count").execute().await.unwrap();
        let result = handle.join().await;
        if accepted {
            assert_eq!(
                StructuredOutput::<Count>::parse(&result.unwrap().text()).unwrap(),
                Count { n: 4 }
            );
        } else {
            assert!(matches!(result, Err(Error::UnexpectedStop(_))), "{result:?}");
        }
        harness.shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_check_reads_each_run_from_its_session() {
    let policy = Arc::new(
        StructuredOutput::<Count>::new(turns(), NonZeroU32::new(3).unwrap()).check(|c, session| {
            let wanted: u32 = session.history()[0].text().parse().unwrap();
            if c.n == wanted { Ok(()) } else { Err(format!("n must be {wanted}")) }
        }),
    );
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    for (prompt, accepted) in [("2", 2), ("3", 3)] {
        let provider = Arc::new(ScriptedProvider::new(vec![
            Step::text("{\"n\": 2}"),
            Step::text("{\"n\": 3}"),
        ]));
        let agent = Agent::new(provider.clone(), policy.clone());
        let handle = harness.spawn(agent).prompt(prompt).execute().await.unwrap();
        let reply = handle.join().await.unwrap();
        assert_eq!(StructuredOutput::<Count>::parse(&reply.text()).unwrap().n, accepted);
    }
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_service_reply_parses_from_the_delivery_text() {
    let provider = Arc::new(ScriptedProvider::new([Step::text("```json\n{\"n\": 7}\n```")]));
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let agent = Agent::new(provider, Arc::new(Service::new(Arc::new(positive(1)))));
    let service = harness.spawn(agent).execute().await.unwrap();
    let main = harness.endpoint();
    let reply = main.request(service.id(), text_content("count"), Duration::MAX).await.unwrap();
    assert_eq!(StructuredOutput::<Count>::parse(&reply.text()).unwrap(), Count { n: 7 });
    harness.shutdown().await;
}

fn turns() -> Turns {
    Turns {
        on_max_tokens: OnMaxTokens::Fail,
        max_turns: None,
        on_refused: OnRefused::Fail,
        max_tool_concurrency: NonZeroUsize::new(16).unwrap(),
    }
}

/// Turns that continue up to `max` cut-off replies in a row, or fail at the first if `max` is 0.
fn continuing(max: u32) -> Turns {
    let on_max_tokens = match NonZeroU32::new(max) {
        Some(in_a_row) => OnMaxTokens::Continue { in_a_row, prompt: CONTINUE_PROMPT.into() },
        None => OnMaxTokens::Fail,
    };
    Turns { on_max_tokens, ..turns() }
}
