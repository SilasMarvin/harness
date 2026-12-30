//! What the crate promises of several runtimes on one database, when they share one journal.

use std::num::NonZeroU32;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;

use futures::TryStreamExt;
use harness_core::Agent;
use harness_core::Event;
use harness_core::Harness;
use harness_core::Journal;
use harness_core::Record;
use harness_core::text_content;
use harness_journal_sqlite::SqliteJournal;
use harness_policies::Chat;
use harness_policies::OnMaxTokens;
use harness_policies::Service;
use harness_policies::Turns;
use harness_testing::ScriptedProvider;
use harness_testing::Step;

/// A journal holds an agent it spawned until it appends the agent's `AgentFinished`, "so a second
/// runtime spawning, resuming or finishing the agent meanwhile fails".
#[tokio::test]
async fn a_second_runtime_on_one_journal_cannot_finish_an_agent_the_first_runs() {
    let dir = tempfile::tempdir().unwrap();
    let second = Duration::from_secs(1);
    let journal =
        SqliteJournal::open(dir.path().join("journal.db"), second, 5 * second).await.unwrap();
    let journal = Arc::new(journal);
    let turns = Turns {
        on_max_tokens: OnMaxTokens::Fail,
        max_turns: NonZeroU32::new(8),
        max_tool_concurrency: NonZeroUsize::MIN,
    };
    let provider = Arc::new(ScriptedProvider::new([Step::text("Still here.")]));
    let agent = Agent::new(provider, Arc::new(Service::new(Arc::new(Chat::new(turns)))));

    let first = Harness::builder(journal.clone()).build();
    let other = Harness::builder(journal.clone()).build();
    let handle = first.spawn(agent).execute().await.unwrap();
    let abandoned = other.abandon(handle.id()).await;

    let reply = first.endpoint().request(handle.id(), text_content("Hello?"), 5 * second).await;
    handle.close_inbox();
    let _ = handle.join().await;
    first.shutdown().await;
    other.shutdown().await;
    let records: Vec<Record> = journal.load(handle.id()).try_collect().await.unwrap();
    let events: Vec<&str> = records.iter().map(|record| record.event.tag()).collect();
    let finished = records.iter().filter(|r| matches!(&*r.event, Event::AgentFinished(_))).count();
    assert!(
        abandoned.is_err(),
        "the running agent was finished {finished} times, then answered {:?}: {events:?}",
        reply.map(|reply| reply.text()),
    );
    assert_eq!(finished, 1, "{events:?}");
}
