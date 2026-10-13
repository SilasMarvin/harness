use std::sync::Arc;

use harness_core::Agent;
use harness_core::Error;
use harness_core::Harness;
use harness_core::Role;
use harness_policies::StructuredOutput;
use harness_testing::ScriptedProvider;
use harness_testing::Step;
use schemars::JsonSchema;
use serde::Deserialize;

#[derive(Debug, Deserialize, JsonSchema, PartialEq)]
struct Count {
    /// How many.
    n: u32,
}

fn positive() -> StructuredOutput<Count> {
    StructuredOutput::<Count>::new()
        .check(|c| if c.n > 0 { Ok(()) } else { Err("n must be positive".into()) })
}

#[tokio::test(flavor = "multi_thread")]
async fn rejected_replies_are_answered_with_the_reason_until_one_is_accepted() {
    let provider = ScriptedProvider::new(vec![
        Step::text("about three"),
        Step::text("```json\n{\"n\": 0}\n```"),
        Step::text("{\"n\": 2}"),
    ]);
    let harness = Harness::builder().build();
    let agent = Agent::new(provider.clone(), Arc::new(positive()));
    let mut handle = harness.spawn(agent).prompt("count").execute().await.unwrap();
    let reply = handle.join().await.unwrap();
    assert_eq!(StructuredOutput::<Count>::parse(&reply).unwrap(), Count { n: 2 });

    let history = handle.snapshot().messages.clone();
    let feedback: Vec<String> =
        history.iter().skip(1).filter(|m| m.role == Role::User).map(|m| m.text()).collect();
    assert_eq!(feedback.len(), 2, "each rejected reply stays in history with the reason");
    assert!(feedback[0].contains("not valid JSON"), "{}", feedback[0]);
    assert!(feedback[1].contains("n must be positive"), "{}", feedback[1]);
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn too_many_rejected_replies_fail_the_agent() {
    let provider = ScriptedProvider::new(vec![Step::text("no"), Step::text("still no")]);
    let harness = Harness::builder().build();
    let agent = Agent::new(provider.clone(), Arc::new(positive().max_attempts(2)));
    let mut handle = harness.spawn(agent).prompt("count").execute().await.unwrap();
    let result = handle.join().await;
    assert!(matches!(&result, Err(Error::Policy(m)) if m.contains("2 attempts")), "{result:?}");
    assert_eq!(provider.calls(), 2);
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_resumed_structured_output_checks_its_journaled_reply_before_asking_again() {
    let harness = Harness::builder().journal(harness_testing::MemoryJournal::new()).build();
    let first = ScriptedProvider::new(vec![Step::text("{\"n\": 0}")]);
    let agent = Agent::new(first, Arc::new(positive().max_attempts(1)));
    let mut handle = harness.spawn(agent).prompt("count").execute().await.unwrap();
    assert!(handle.join().await.is_err(), "n = 0 fails the check");

    let provider = ScriptedProvider::new(vec![Step::text("{\"n\": 5}")]);
    let agent = Agent::new(provider.clone(), Arc::new(positive()));
    let mut resumed = harness.spawn(agent).resume_from(handle.id()).execute().await.unwrap();
    let reply = resumed.join().await.unwrap();
    assert_eq!(StructuredOutput::<Count>::parse(&reply).unwrap(), Count { n: 5 });
    assert_eq!(provider.calls(), 1, "the journaled reply counted as the first attempt");
    let empty = Agent::new(ScriptedProvider::new(Vec::new()), Arc::new(positive()));
    let mut empty = harness.spawn(empty).execute().await.unwrap();
    assert!(matches!(empty.join().await, Err(Error::Policy(_))));
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn new_states_the_schema_in_every_request_but_not_in_the_history() {
    let provider = ScriptedProvider::new(vec![Step::text("three"), Step::text("{\"n\": 3}")]);
    let harness = Harness::builder().build();
    let agent = Agent::new(provider.clone(), Arc::new(positive())).instructions("count");
    let mut handle = harness.spawn(agent).prompt("how many?").execute().await.unwrap();
    handle.join().await.unwrap();

    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    for request in &requests {
        let last = request.messages.last().unwrap();
        assert_eq!(last.role, Role::System);
        let schema = last.text();
        assert!(schema.contains("JSON Schema") && schema.contains("\"How many.\""), "{schema}");
    }
    let history = handle.snapshot().messages.clone();
    let system = history.iter().filter(|m| m.role == Role::System).count();
    assert_eq!(system, 1, "only the instructions are kept");
    harness.shutdown().await;
}

/// A value with no JSON Schema.
#[derive(Deserialize)]
struct Plain {
    n: u32,
}

#[tokio::test(flavor = "multi_thread")]
async fn described_by_prompt_adds_nothing_to_the_request() {
    let provider = ScriptedProvider::new(vec![Step::text("{\"n\": 3}")]);
    let harness = Harness::builder().build();
    let policy = StructuredOutput::<Plain>::described_by_prompt();
    let agent = Agent::new(provider.clone(), Arc::new(policy));
    let mut handle = harness.spawn(agent).prompt("reply with {\"n\": 3}").execute().await.unwrap();
    let reply = handle.join().await.unwrap();
    assert_eq!(StructuredOutput::<Plain>::parse(&reply).unwrap().n, 3);
    let roles: Vec<Role> = provider.requests()[0].messages.iter().map(|m| m.role).collect();
    assert_eq!(roles, [Role::User]);
    harness.shutdown().await;
}
