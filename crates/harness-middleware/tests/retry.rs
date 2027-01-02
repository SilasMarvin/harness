//! `Retry`: which failures are retried, and how attempts are reported.

use std::num::NonZeroU32;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering::SeqCst;
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use futures::stream::BoxStream;
use harness_core::Agent;
use harness_core::Block;
use harness_core::Delta;
use harness_core::Event;
use harness_core::Harness;
use harness_core::Message;
use harness_core::ModelRequest;
use harness_core::NoopJournal;
use harness_core::Policy;
use harness_core::Provider;
use harness_core::ProviderError;
use harness_core::ProviderErrorKind;
use harness_core::ProviderEvent;
use harness_core::Role;
use harness_core::Session;
use harness_middleware::Budget;
use harness_middleware::Retry;
use harness_policies::Chat;
use harness_policies::OnMaxTokens;
use harness_policies::OnRefused;
use harness_policies::Turns;
use harness_testing::ScriptedProvider;
use harness_testing::Step;
use harness_testing::drain_events;

fn retry() -> Arc<Retry> {
    Arc::new(Retry::new(
        NonZeroU32::new(3).unwrap(),
        Duration::from_millis(1),
        Duration::from_millis(1),
    ))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_transient_failure_is_retried_and_each_attempt_reported() {
    let overloaded = ProviderError::new(ProviderErrorKind::Overloaded, "busy");
    let provider =
        Arc::new(ScriptedProvider::new(vec![Step::provider_error(overloaded), Step::text("ok")]));
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let rx = harness.subscribe(NonZeroUsize::new(1024).unwrap());
    let agent = Agent::new(provider.clone(), Arc::new(Chat::new(turns()))).layer_model(retry());
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    assert_eq!(handle.join().await.unwrap().text(), "ok");
    assert_eq!(provider.calls(), 2);

    let events = drain_events(rx, 1, Duration::from_secs(60)).await;
    let attempts: Vec<(u64, u32)> = events
        .iter()
        .filter_map(|e| match e.as_ref() {
            Event::ModelAttemptStarted(e) => Some(e),
            _ => None,
        })
        .map(|a| (a.call, a.attempt))
        .collect();
    assert_eq!(attempts, [(1, 1), (1, 2)]);
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_permanent_failure_is_not_retried_and_attempts_are_bounded() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let provider = Arc::new(ScriptedProvider::new(vec![Step::error("bad request")]));
    let agent = Agent::new(provider.clone(), Arc::new(Chat::new(turns()))).layer_model(retry());
    let result = harness.spawn(agent).prompt("go").execute().await.unwrap().join().await;
    assert!(result.is_err());
    assert_eq!(provider.calls(), 1);

    let busy = || Step::provider_error(ProviderError::new(ProviderErrorKind::RateLimited, "slow"));
    let provider =
        Arc::new(ScriptedProvider::new(vec![busy(), busy(), busy(), Step::text("never")]));
    let agent = Agent::new(provider.clone(), Arc::new(Chat::new(turns()))).layer_model(retry());
    let result = harness.spawn(agent).prompt("go").execute().await.unwrap().join().await;
    assert!(matches!(result, Err(harness_core::Error::Provider(_))), "got: {result:?}");
    assert_eq!(provider.calls(), 3);
    harness.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn the_wait_a_provider_asks_for_is_kept_or_the_error_returned() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let run = async |asked| {
        let mut busy = ProviderError::new(ProviderErrorKind::RateLimited, "slow down");
        busy.retry_after = Some(Duration::from_secs(asked));
        let steps = vec![Step::provider_error(busy), Step::text("ok")];
        let provider = Arc::new(ScriptedProvider::new(steps));
        let retry = Retry::new(
            NonZeroU32::new(3).unwrap(),
            Duration::from_secs(1),
            Duration::from_secs(60),
        );
        let agent =
            Agent::new(provider.clone(), Arc::new(Chat::new(turns()))).layer_model(Arc::new(retry));
        let started = tokio::time::Instant::now();
        let result = harness.spawn(agent).prompt("go").execute().await.unwrap().join().await;
        (result.is_ok(), provider.calls(), started.elapsed().as_secs())
    };
    assert_eq!(run(30).await, (true, 2, 30));
    assert_eq!(run(61).await, (false, 1, 0));
    harness.shutdown().await;
}

/// A provider that is overloaded, with a wait it asks for or none, `failures` times, then replies.
fn down(failures: usize, asked: Option<u64>) -> Arc<ScriptedProvider> {
    let mut busy = ProviderError::new(ProviderErrorKind::Overloaded, "busy");
    busy.retry_after = asked.map(Duration::from_secs);
    let failed = std::iter::repeat_n(Step::provider_error(busy), failures);
    Arc::new(ScriptedProvider::new(failed.chain([Step::text("ok")]).collect::<Vec<_>>()))
}

/// Retries after 1, 2, 4, 8 and then every 10 seconds, without a bound on the attempts.
fn patient() -> Retry {
    Retry::new(NonZeroU32::MAX, Duration::from_secs(1), Duration::from_secs(10))
}

#[tokio::test(start_paused = true)]
async fn an_outage_is_waited_out_until_the_time_is_up() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let run = async |retry: Retry, failures, asked| {
        let provider = down(failures, asked);
        let agent =
            Agent::new(provider.clone(), Arc::new(Chat::new(turns()))).layer_model(Arc::new(retry));
        let started = tokio::time::Instant::now();
        let result = harness.spawn(agent).prompt("go").execute().await.unwrap().join().await;
        (result.is_ok(), provider.calls(), started.elapsed().as_secs())
    };
    let minute = || patient().max_elapsed(Duration::from_secs(60));
    // Attempts at 0, 1, 3, 7, 15, 25, 35, 45 and 55 seconds.
    assert_eq!(run(minute(), 8, None).await, (true, 9, 55));
    assert_eq!(run(minute(), 9, None).await, (false, 9, 60));
    // A wait the provider asks for may exceed the backoff, and the time left cuts it.
    assert_eq!(run(minute(), 1, Some(60)).await, (false, 1, 60));
    assert_eq!(run(minute(), 1, Some(59)).await, (true, 2, 59));
    assert_eq!(run(minute(), 2, Some(40)).await, (false, 2, 60));
    assert_eq!(run(minute(), 1, Some(61)).await, (false, 1, 0));
    // The attempts stay bounded too.
    let twice = Retry::new(NonZeroU32::new(2).unwrap(), Duration::from_secs(1), Duration::MAX);
    assert_eq!(run(twice.max_elapsed(Duration::from_secs(60)), 2, None).await, (false, 2, 1));
    harness.shutdown().await;
}

/// Calls the model until it replies, adding to the history what was delivered when a call fails.
/// A call that fails with nothing delivered ends it.
struct GoesOn;

#[async_trait]
impl Policy for GoesOn {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "GoesOn".into()
    }

    async fn run(&self, session: &mut Session) -> harness_core::Result<Arc<Message>> {
        loop {
            let request = session.build_request().await?;
            let error = match session.call(request).await {
                Ok(outcome) => return Ok(outcome.message),
                Err(error) => error,
            };
            let Some(delivery) = session.try_recv()? else { return Err(error) };
            session.push(Message::new(Role::User, delivery.into_content())).await?;
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_delivery_ends_the_backoff_only_when_asked_to() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let hour = Duration::from_secs(3600);
    for (retry, seconds, history) in [
        (patient(), 1, vec!["go", "ok"]),
        (Retry::new(NonZeroU32::MAX, hour, hour), 3600, vec!["go", "ok"]),
        (Retry::new(NonZeroU32::MAX, hour, hour).until_delivery(), 20, vec!["go", "more", "ok"]),
    ] {
        let provider = down(1, None);
        let agent = Agent::new(provider.clone(), Arc::new(GoesOn)).layer_model(Arc::new(retry));
        let started = tokio::time::Instant::now();
        let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
        let (main, id) = (harness.endpoint(), handle.id());
        let sends = async {
            tokio::time::sleep(Duration::from_secs(20)).await;
            let _ = main.send(id, vec![Block::text("more")]);
        };
        let (_, result) = tokio::join!(sends, async {
            let result = handle.join().await;
            assert_eq!(started.elapsed().as_secs(), seconds);
            result
        });
        assert_eq!(result.unwrap().text(), "ok");
        let texts: Vec<String> = handle.snapshot().history.iter().map(|m| m.text()).collect();
        assert_eq!(texts, history);
        assert_eq!(provider.calls(), 2);
    }
    harness.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn a_delivery_queued_before_the_failure_ends_the_backoff_and_a_closed_inbox_does_not() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    for (queued, seconds) in [(true, 0), (false, 1)] {
        let inbox = harness.reserve_inbox();
        if queued {
            harness.endpoint().send(inbox.id(), vec![Block::text("more")]).unwrap();
        }
        harness.endpoint().close_inbox(inbox.id()).unwrap();
        let agent = Agent::new(down(1, None), Arc::new(GoesOn))
            .layer_model(Arc::new(patient().until_delivery()));
        let started = tokio::time::Instant::now();
        let spawn = harness.spawn(agent).prompt("go").inbox(&inbox);
        assert_eq!(spawn.execute().await.unwrap().join().await.unwrap().text(), "ok");
        assert_eq!(started.elapsed().as_secs(), seconds, "queued: {queued}");
    }
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_interrupt_during_the_backoff_ends_the_call_without_retrying() {
    let overloaded = ProviderError::new(ProviderErrorKind::Overloaded, "busy");
    let provider =
        Arc::new(ScriptedProvider::new(vec![Step::provider_error(overloaded), Step::text("ok")]));
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let mut events = harness.subscribe(NonZeroUsize::new(1024).unwrap());
    let slow = Retry::new(NonZeroU32::new(3).unwrap(), Duration::from_secs(3600), Duration::MAX)
        .max_elapsed(Duration::MAX)
        .until_delivery();
    let agent =
        Agent::new(provider.clone(), Arc::new(Chat::new(turns()))).layer_model(Arc::new(slow));
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    while !matches!(&*events.recv().await.unwrap(), Event::ModelAttemptFailed(_)) {}
    handle.interrupt(None);

    let result = tokio::time::timeout(Duration::from_secs(60), handle.join()).await.unwrap();
    assert!(matches!(result, Err(harness_core::Error::Interrupted)), "got: {result:?}");
    assert_eq!(provider.calls(), 1);
    assert_eq!(handle.snapshot().history.len(), 1, "the interrupted call appended nothing");
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_spent_budget_inside_a_retry_ends_the_call_at_once() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let slow = Retry::new(NonZeroU32::new(3).unwrap(), Duration::from_secs(3600), Duration::MAX);
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let agent = Agent::new(provider.clone(), Arc::new(Chat::new(turns())))
        .layer_model(Arc::new(slow))
        .layer_model(Arc::new(Budget::new().max_total_tokens(10, 10)));
    let result = harness.spawn(agent).prompt("go").execute().await.unwrap().join().await;
    assert!(matches!(result, Err(harness_core::Error::BudgetExceeded { .. })), "got: {result:?}");
    assert_eq!(provider.calls(), 0);
    harness.shutdown().await;
}

/// Streams a word and then fails as an overloaded provider does, `failures` times, then replies.
struct BreaksOff {
    failures: AtomicUsize,
}

impl Provider for BreaksOff {
    fn model(&self) -> &str {
        "breaks-off"
    }

    fn complete(&self, request: ModelRequest) -> BoxStream<'static, ProviderEvent> {
        let fails = |left: usize| left.checked_sub(1);
        if self.failures.try_update(SeqCst, SeqCst, fails).is_err() {
            return ScriptedProvider::new([Step::text("ok")]).complete(request);
        }
        let error = ProviderError::new(ProviderErrorKind::Overloaded, "busy");
        let delta = ProviderEvent::Delta(Delta::Text("discarded".into()));
        futures::stream::iter([delta, ProviderEvent::Error(error)]).boxed()
    }
}

#[tokio::test(start_paused = true)]
async fn the_text_a_failed_attempt_streamed_stays_out_of_the_history() {
    for interrupted in [true, false] {
        let harness = Harness::builder(Arc::new(NoopJournal)).build();
        let mut events = harness.subscribe(NonZeroUsize::new(1024).unwrap());
        let hour = Duration::from_secs(3600);
        let slow = Retry::new(NonZeroU32::new(3).unwrap(), hour, Duration::MAX);
        let provider = Arc::new(BreaksOff { failures: AtomicUsize::new(1) });
        let agent = Agent::new(provider, Arc::new(Chat::new(turns()))).layer_model(Arc::new(slow));
        let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
        while !matches!(&*events.recv().await.unwrap(), Event::ModelAttemptFailed(_)) {}
        if interrupted {
            handle.interrupt(None);
        }
        let result = handle.join().await;
        assert_eq!(result.is_err(), interrupted, "{result:?}");
        let history = &handle.snapshot().history;
        let texts: Vec<String> = history.iter().map(|message| message.text()).collect();
        assert_eq!(texts, if interrupted { vec!["go"] } else { vec!["go", "ok"] });
        harness.shutdown().await;
    }
}

fn turns() -> Turns {
    Turns {
        on_max_tokens: OnMaxTokens::Fail,
        max_turns: None,
        on_refused: OnRefused::Fail,
        max_tool_concurrency: NonZeroUsize::new(16).unwrap(),
    }
}
