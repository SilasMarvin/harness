//! An asynchronous driver small enough to read, and what a harness needs of it.

mod agent;
#[path = "../../src/tests/history.rs"]
mod history;

use std::sync::Arc;
use std::time::Duration;

use agent::Agent;
use agent::Cx;
use agent::Journal;
use agent::Said;
use agent::Session;
use agent::Tool;
use agent::Work;
use agent::said;
use harness_kernel::*;
use history::first_fault;
use history::first_fault_read;
use tokio::sync::oneshot;
use tokio::time::sleep;
use tokio::time::timeout;

const TICK: Duration = Duration::from_millis(10);
const LONG: Duration = Duration::from_secs(3600);

/// A tool that takes as many ticks as its call's id.
fn slow() -> Tool {
    tool(|_, call| async move {
        sleep(TICK * call as u32).await;
        format!("result {call}")
    })
}

fn tool<F>(run: impl Fn(Cx, CallId) -> F + Send + Sync + 'static) -> Tool
where
    F: Future<Output = String> + Send + 'static,
{
    Arc::new(move |cx, call| Box::pin(run(cx, call)) as Work<String>)
}

fn user(text: &str) -> Said {
    said(Role::User, &[], text)
}

async fn model(uses: &[CallId], text: &str) -> Said {
    sleep(TICK).await;
    said(Role::Assistant, uses, text)
}

async fn never() -> Said {
    std::future::pending().await
}

/// Every journal is one the rules allow.
fn check(journal: &Journal) {
    let entries = journal.entries();
    assert_eq!(first_fault(&entries), None, "{entries:?}");
    assert_eq!(first_fault_read(&entries), None, "{entries:?}");
}

async fn run<F>(journal: &Journal, tools: Tool, policy: impl FnOnce(Session) -> F) -> Agent
where
    F: Future<Output = ()> + Send + 'static,
{
    Agent::start(journal.clone(), true, tools, vec![user("go")], policy).await.unwrap()
}

#[tokio::test(start_paused = true)]
async fn a_whole_life() {
    let journal = Journal::new(TICK);
    let agent = run(&journal, slow(), |mut s| async move {
        let text = s.recv().await.unwrap();
        s.push(vec![user(&text)]).await.unwrap();
        s.context(async { vec![user("summary")] }).await.unwrap();
        s.call("", model(&[3, 1, 2], "use tools")).await.unwrap();
        s.dispatch(2).await.unwrap();
        s.sample(model(&[], "aside")).await.unwrap();
        s.checkpoint(vec![user("short"), user("shorter")]).await.unwrap();
        s.call("", model(&[], "done")).await.unwrap();
        assert_eq!(s.recv().await, Err(Error::Closed));
    })
    .await;
    assert_eq!(agent.send("hello"), Some(1));
    agent.close_inbox();
    assert_eq!(agent.send("late"), None);
    agent.join().await;
    let told = [
        "go",
        "hello",
        "summary",
        "use tools",
        "result 1",
        "result 3",
        "result 2",
        "aside",
        "short+shorter",
        "done",
        "finished None",
    ];
    assert_eq!(journal.texts(), told);
    check(&journal);
}

#[tokio::test(start_paused = true)]
async fn a_dropped_operation_leaves_the_next_one_a_history_it_can_use() {
    // The drop may come at any point of the model call, its write, the tools and theirs.
    for ticks in 0..14 {
        let journal = Journal::new(TICK / 2);
        let agent = run(&journal, slow(), move |mut s| async move {
            let turn = async {
                s.call("", model(&[2, 4], "use tools")).await.unwrap();
                s.dispatch(1).await.unwrap();
            };
            timeout(TICK * ticks / 2 + TICK / 4, turn).await.ok();
            s.call("", model(&[], "after")).await.unwrap();
            assert!(s.history().open().is_empty());
        })
        .await;
        agent.join().await;
        assert!(journal.texts().contains(&"after".into()));
        check(&journal);
    }
}

#[tokio::test(start_paused = true)]
async fn a_dropped_wait_loses_no_delivery() {
    let journal = Journal::new(Duration::ZERO);
    let agent = run(&journal, slow(), |mut s| async move {
        let mut got = Vec::new();
        while got.len() < 3 {
            // Polled once, then dropped.
            if let Ok(text) = timeout(Duration::ZERO, s.recv()).await {
                got.push(text.unwrap());
            }
            sleep(TICK).await;
        }
        assert_eq!(got, ["1", "2", "3"]);
        s.push(vec![user("all")]).await.unwrap();
    })
    .await;
    for text in ["1", "2", "3"] {
        sleep(TICK * 2).await;
        agent.send(text);
    }
    agent.join().await;
    assert!(journal.texts().contains(&"all".into()));
}

#[tokio::test(start_paused = true)]
async fn an_interrupt_ends_the_work_and_is_journaled_first() {
    let journal = Journal::new(TICK);
    let agent = run(&journal, slow(), |mut s| async move {
        s.call("", model(&[1, 1000], "use tools")).await.unwrap();
        assert_eq!(s.dispatch(2).await, Err(Error::Interrupted));
        assert!(s.history().is_interrupted());
        assert_eq!(s.call("so far", never()).await, Err(Error::Interrupted));
        s.recv().await.unwrap_err();
    })
    .await;
    sleep(TICK * 8).await;
    let told = agent.interrupt(None, Some("stop that")).reply().await;
    assert_eq!(told, Ok(Outcome::Reported));
    sleep(TICK).await;
    assert_eq!(agent.interrupt(None, None).reply().await, Ok(Outcome::Reported));
    let waits = async {
        while !agent.is_waiting() {
            sleep(TICK).await;
        }
    };
    timeout(LONG, waits).await.unwrap();
    assert_eq!(agent.interrupt(None, None).reply().await, Ok(Outcome::Ignored));
    agent.close_inbox();
    agent.join().await;
    let told = [
        "go",
        "use tools",
        "result 1",
        "cancelled",
        "stop that",
        "interrupted",
        "so far",
        "interrupted",
        "finished None",
    ];
    assert_eq!(journal.texts(), told);
    check(&journal);
}

#[tokio::test(start_paused = true)]
async fn an_interrupt_of_a_queued_delivery_waits_for_it() {
    let journal = Journal::new(TICK);
    let agent = run(&journal, slow(), |mut s| async move {
        while let Ok(text) = s.recv().await {
            s.push(vec![user(&text)]).await.unwrap();
            let done = s.call("", model(&[], "done")).await;
            assert_eq!(done.is_err(), text == "second");
        }
    })
    .await;
    agent.send("first");
    let second = agent.send("second");
    agent.send("third");
    let told = agent.interrupt(second, None);
    agent.close_inbox();
    assert_eq!(told.reply().await, Ok(Outcome::Reported));
    agent.join().await;
    let told = ["go", "first", "done", "second", "interrupted", "third", "done", "finished None"];
    assert_eq!(journal.texts(), told);
}

#[tokio::test(start_paused = true)]
async fn a_parked_call_survives_a_shutdown_and_a_resume() {
    let journal = Journal::new(TICK);
    let approve = |answer: Duration| {
        tool(move |cx, call| async move {
            if call == 1 {
                cx.record("asked").await.unwrap();
                cx.parked(sleep(answer)).await.unwrap();
            }
            format!("result {call}")
        })
    };
    let first = run(&journal, approve(LONG), |mut s| async move {
        s.call("", model(&[1, 2], "use tools")).await.unwrap();
        assert_eq!(s.dispatch(2).await, Err(Error::Stopped(Cause::ShutDown)));
    })
    .await;
    sleep(TICK * 20).await;
    first.stop(Cause::ShutDown);
    first.join().await;
    check(&journal);

    let again = Agent::start(journal.clone(), true, approve(TICK), vec![], |mut s| async move {
        assert_eq!(s.history().open(), [1]);
        s.dispatch(1).await.unwrap();
    });
    again.await.unwrap().join().await;
    let told = [
        "go",
        "use tools",
        "asked",
        "result 2",
        "finished Some(ShutDown)",
        "asked",
        "result 1",
        "finished None",
    ];
    assert_eq!(journal.texts(), told);
    check(&journal);
}

#[tokio::test(start_paused = true)]
async fn one_of_two_starts_from_the_same_journal_is_refused() {
    let journal = Journal::new(TICK);
    for (error, spawns) in [(Error::AlreadyJournaled, 1), (Error::Stale, 2)] {
        let start = || {
            let policy = |mut s: Session| async move {
                s.call("", model(&[], "done")).await.unwrap();
            };
            Agent::start(journal.clone(), true, slow(), vec![user("go")], policy)
        };
        let (first, second) = tokio::join!(start(), start());
        first.unwrap().join().await;
        assert_eq!(second.err(), Some(error));
        let entries = journal.entries();
        let spawned = entries.iter().filter(|e| matches!(e, Entry::Spawned { .. })).count();
        assert_eq!((spawned, entries.len()), (spawns, spawns * 4));
        check(&journal);
    }
}

#[tokio::test(start_paused = true)]
async fn a_failed_write_ends_every_operation() {
    let mut journal = Journal::new(TICK);
    // After the spawn and the reply, the first result.
    journal.fail = Some(2);
    let agent = run(&journal, slow(), |mut s| async move {
        s.call("", model(&[1, 1000], "use tools")).await.unwrap();
        assert_eq!(s.dispatch(2).await, Err(Error::Journal));
        assert_eq!(s.push(vec![user("more")]).await, Err(Error::Journal));
        assert_eq!(s.recv().await, Err(Error::Journal));
    })
    .await;
    timeout(LONG, agent.join()).await.unwrap();
    assert_eq!(journal.texts(), ["go", "use tools", "finished None"]);
}

#[tokio::test(start_paused = true)]
async fn a_sub_agent_finishes_first_and_for_the_same_cause() {
    let (parents, childs) = (Journal::new(TICK), Journal::new(TICK * 5));
    let journal = childs.clone();
    let agent = run(&parents, slow(), |mut s| async move {
        let child = run(&journal, slow(), |mut s| async move {
            s.recv().await.unwrap_err();
        });
        s.agent.adopt(child.await);
        let error = s.call("", never()).await;
        assert_eq!(error, Err(Error::Stopped(Cause::Cancelled)));
    })
    .await;
    sleep(TICK * 20).await;
    agent.stop(Cause::Cancelled);
    agent.stop(Cause::ShutDown);
    agent.join().await;
    assert_eq!(childs.texts(), ["go", "finished Some(Cancelled)"]);
    assert_eq!(parents.texts(), ["go", "finished Some(Cancelled)"]);
}

/// Policies that give up at any moment, on many threads, against interrupts and stops from outside.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn chaos() {
    let mut lives = tokio::task::JoinSet::new();
    for seed in 0..600_u64 {
        lives.spawn(life(seed));
    }
    let (mut replies, mut interrupts) = (0, 0);
    while let Some(journal) = lives.join_next().await {
        let journal = journal.unwrap();
        check(&journal);
        let entries = journal.entries();
        assert!(matches!(entries.last(), Some(Entry::Finished { .. })), "{entries:?}");
        let count = |of: fn(&Entry) -> bool| entries.iter().filter(|e| of(e)).count();
        replies += count(|e| matches!(e, Entry::Message { reply: true, .. }));
        interrupts += count(|e| matches!(e, Entry::Interrupted { .. }));
    }
    println!("{replies} replies, {interrupts} interrupts");
    assert!(replies > 600 && interrupts > 100, "{replies} replies, {interrupts} interrupts");
}

async fn life(seed: u64) -> Journal {
    let some = move |n: u64| {
        Duration::from_micros(seed.wrapping_mul(2654435761).rotate_left(n as u32) % 900)
    };
    let journal = Journal::new(some(3) / 4);
    let tools = tool(move |cx, call| async move {
        cx.record("progress").await.ok();
        if (seed + call).is_multiple_of(3) {
            cx.parked(sleep(some(call))).await.ok();
        }
        timeout(some(call), cx.peek()).await.ok();
        String::from("result")
    });
    let policy = move |mut s: Session| async move {
        for turn in 0..8 {
            let work = async {
                s.recv().await?;
                s.push(vec![user("next")]).await?;
                let reply = async { said(Role::Assistant, &[1, 2, 3], "reply") };
                if turn % 2 == 0 {
                    s.step("some", reply, 2).await?;
                } else {
                    s.call("some", reply).await?;
                    s.dispatch(2).await?;
                }
                s.call("", async { said(Role::Assistant, &[], "reply") }).await
            };
            timeout(some(turn) * 16, work).await.ok();
        }
    };
    let agent =
        Agent::start(journal.clone(), seed.is_multiple_of(2), tools, vec![], policy).await.unwrap();
    let (done, mut ended) = oneshot::channel::<()>();
    let outside = agent.clone();
    let poke = tokio::spawn(async move {
        for n in 0.. {
            let delivery = outside.send("hello");
            if n % 3 == 1 {
                // Whatever becomes of it, it is answered.
                timeout(LONG, outside.interrupt(delivery, Some("wait")).reply())
                    .await
                    .unwrap()
                    .ok();
            }
            if timeout(some(n % 16), &mut ended).await.is_ok() {
                return;
            }
        }
    });
    if seed.is_multiple_of(4) {
        sleep(some(5) * 20).await;
        agent.stop(if seed.is_multiple_of(8) { Cause::ShutDown } else { Cause::Cancelled });
    }
    timeout(Duration::from_secs(20), agent.join()).await.expect("the agent never ends");
    done.send(()).ok();
    poke.await.unwrap();
    journal
}
