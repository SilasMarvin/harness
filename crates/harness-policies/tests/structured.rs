use std::sync::Arc;

use harness_core::Agent;
use harness_core::Error;
use harness_core::Harness;
use harness_core::Role;
use harness_policies::StructuredOutput;
use harness_testing::ScriptedProvider;
use harness_testing::Step;
use serde::Deserialize;

#[derive(Debug, Deserialize, PartialEq)]
struct Count {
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
