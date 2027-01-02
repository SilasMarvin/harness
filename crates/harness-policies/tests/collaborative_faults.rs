//! What `Collaborative` documents holds while the model fails, stops short and calls tools that
//! fail, deliveries, interrupts and a close arrive at any moment, and the process stops and resumes
//! the agent.

mod common;

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::time::Duration;

use async_trait::async_trait;
use common::continuing;
use common::turns;
use futures::FutureExt;
use futures::StreamExt;
use futures::stream::BoxStream;
use harness_core::*;
use harness_policies::Collaborative;
use harness_policies::ServeEnd;
use harness_policies::Served;
use harness_testing::MemoryJournal;
use harness_testing::PreservedThinking;
use harness_testing::check_tool_pairing;
use hegel::TestCase;
use hegel::generators as gs;
use serde_json::Value;
use serde_json::json;

/// Longer than anything here takes, on a clock that skips waits.
const GUARD: Duration = Duration::from_secs(3600);
const ANSWER: &str = "answer";
const FINISH: &str = "finish";

/// What the model does with one request.
#[derive(Clone, Copy, Debug)]
enum Reply {
    Answers,
    /// Calls a tool that is not the finish tool, or fails.
    Works {
        fails: bool,
    },
    /// Calls the finish tool, which may fail, and another.
    Finishes {
        fails: bool,
    },
    CutOff,
    Fails,
    /// Streams nothing until the call is stopped.
    Stalls,
}

/// What others do to the agent.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Action {
    Send,
    Interrupt,
    Close,
}

/// Fails if its input says so.
struct Tool(&'static str);

#[async_trait]
impl DynTool for Tool {
    fn spec(&self) -> ToolSpec {
        let input_schema = json!({"type": "object"});
        ToolSpec { name: self.0.into(), description: self.0.into(), input_schema }
    }

    fn output_schema(&self) -> Value {
        json!({})
    }

    async fn invoke(&self, input: Value, _: Cx) -> Result<ToolValue, ToolError> {
        match input["fails"] == true {
            true => Err(ToolError::message("no")),
            false => Ok(ToolValue::text("done")),
        }
    }
}

/// Everything outside the agent.
struct World {
    agent: AgentId,
    me: OnceLock<Endpoint>,
    /// The model's replies, and what others do as each request arrives.
    replies: Mutex<VecDeque<(Reply, Vec<Action>)>>,
    calls: Mutex<usize>,
    /// The deliveries of this run, with their texts.
    sent: Mutex<Vec<(DeliveryId, String)>>,
    done: Mutex<Vec<Action>>,
    wrong: Mutex<Vec<String>>,
}

impl World {
    fn act(&self, action: Action) {
        let me = self.me.get().unwrap();
        // The agent may have finished.
        let done = match action {
            Action::Send => {
                let mut sent = self.sent.lock().unwrap();
                let text = format!("delivery {}", sent.len());
                me.send(self.agent, text_content(text.clone())).map(|id| sent.push((id, text)))
            }
            Action::Interrupt => {
                // Refused at once if the agent is gone.
                match me.interrupt(self.agent, None).now_or_never() {
                    Some(Err(error @ Error::Unreachable(_))) => Err(error),
                    _ => Ok(()),
                }
            }
            Action::Close => me.close_inbox(self.agent),
        };
        if done.is_ok() {
            self.done.lock().unwrap().push(action);
        }
    }
}

struct Model(Arc<World>);

impl Provider for Model {
    fn model(&self) -> &str {
        "drawn"
    }

    fn complete(&self, request: ModelRequest) -> BoxStream<'static, ProviderEvent> {
        let world = &self.0;
        if let Err(e) = check_tool_pairing(&request.messages) {
            world.wrong.lock().unwrap().push(e);
        }
        if request.messages.last().is_none_or(|m| m.role == Role::Assistant) {
            world.wrong.lock().unwrap().push("nothing new for the model".into());
        }
        let next = world.replies.lock().unwrap().pop_front();
        let (reply, actions) = next.unwrap_or((Reply::Answers, Vec::new()));
        actions.into_iter().for_each(|action| world.act(action));
        let call = {
            let mut calls = world.calls.lock().unwrap();
            *calls += 1;
            *calls
        };
        let uses = |name: &str, fails: bool| {
            let (id, input) = (format!("{name}{call}"), json!({ "fails": fails }));
            Block::ToolUse(ToolUse { id, name: name.into(), input })
        };
        let (content, stop) = match reply {
            Reply::Answers => (text_content(ANSWER), StopReason::EndTurn),
            Reply::Works { fails } => (vec![uses("work", fails)], StopReason::ToolUse),
            Reply::Finishes { fails } => {
                (vec![uses("work", !fails), uses(FINISH, fails)], StopReason::ToolUse)
            }
            Reply::CutOff => (text_content("ans"), StopReason::MaxTokens),
            Reply::Fails => {
                let error = ProviderError::new(ProviderErrorKind::Overloaded, "busy");
                return futures::stream::iter([ProviderEvent::Error(error)]).boxed();
            }
            Reply::Stalls => return futures::stream::pending().boxed(),
        };
        let done = ProviderEvent::Done { content, stop, usage: Usage::default() };
        futures::stream::iter([done]).boxed()
    }
}

#[derive(Clone, Debug)]
struct Run {
    seeded: bool,
    /// What others do once the agent waits, one at a time.
    actions: Vec<Action>,
    /// The process stops after so many appends.
    stops_after: Option<usize>,
}

fn between(tc: &TestCase, least: usize, most: usize) -> usize {
    tc.draw(gs::integers::<usize>().min_value(least).max_value(most))
}

fn draw_actions(tc: &TestCase, most: usize) -> Vec<Action> {
    let draw = |_| match between(tc, 0, 4) {
        0..=2 => Action::Send,
        3 => Action::Interrupt,
        _ => Action::Close,
    };
    (0..between(tc, 0, most)).map(draw).collect()
}

fn draw_reply(tc: &TestCase) -> Reply {
    match between(tc, 0, 9) {
        0..=3 => Reply::Works { fails: tc.draw(gs::booleans()) },
        4 => Reply::CutOff,
        5 => Reply::Stalls,
        6 => Reply::Fails,
        7 | 8 => Reply::Finishes { fails: tc.draw(gs::booleans()) },
        _ => Reply::Answers,
    }
}

/// Runs agent `id` on `records` as `run` says, checks that run, and returns the records after it.
async fn carry_out(
    policy: Collaborative,
    run: &Run,
    replies: &mut VecDeque<(Reply, Vec<Action>)>,
    calls: &mut usize,
    id: AgentId,
    records: Vec<Record>,
) -> Vec<Record> {
    let journal = Arc::new(MemoryJournal::new());
    for record in &records {
        journal.append(std::slice::from_ref(&record.event)).await.unwrap();
    }
    if let Some(appends) = run.stops_after {
        journal.fail_after(appends);
    }
    let harness = Harness::builder(journal.clone()).build();
    let world = Arc::new(World {
        agent: id,
        me: OnceLock::new(),
        replies: Mutex::new(std::mem::take(replies)),
        calls: Mutex::new(*calls),
        sent: Mutex::default(),
        done: Mutex::default(),
        wrong: Mutex::default(),
    });
    let _ = world.me.set(harness.endpoint());
    let provider = Arc::new(PreservedThinking::new(Arc::new(Model(world.clone()))));
    let agent = Agent::new(provider, Arc::new(policy))
        .tool(Arc::new(Tool("work")))
        .tool(Arc::new(Tool(FINISH)));
    let started = if records.is_empty() {
        let inbox = harness.reserve_inbox_at(id).unwrap();
        let spawn = harness.spawn(agent).inbox(&inbox);
        if run.seeded { spawn.prompt("prompt").execute().await } else { spawn.execute().await }
    } else {
        harness.resume(id, agent).execute().await
    };
    let mut ended = None;
    if let Ok(handle) = started {
        for action in &run.actions {
            tokio::time::sleep(Duration::from_secs(1)).await;
            world.act(*action);
        }
        // A stalled call holds a close up.
        for action in [Action::Close, Action::Interrupt] {
            tokio::time::sleep(Duration::from_secs(1)).await;
            world.act(action);
        }
        let result = tokio::time::timeout(GUARD, handle.join()).await.expect("the agent ends");
        let history = handle.snapshot().history.clone();
        ended = Some((result, history));
    }
    harness.shutdown().await;
    assert!(world.wrong.lock().unwrap().is_empty(), "{:?}", world.wrong.lock().unwrap());
    *replies = std::mem::take(&mut *world.replies.lock().unwrap());
    *calls = *world.calls.lock().unwrap();
    let all = journal.records();
    if let Some((result, history)) = ended {
        let stops = run.stops_after.is_some();
        check_run(&world, &all, records.len(), &result, &history, stops);
    }
    all
}

fn check_run(
    world: &World,
    records: &[Record],
    // How many of them came before this run.
    earlier: usize,
    result: &Result<Arc<Message>>,
    history: &[Arc<Message>],
    stops: bool,
) {
    let (sent, done) = (world.sent.lock().unwrap(), world.done.lock().unwrap());
    // The deliveries appended so far, and those a `Served` named.
    let (mut taken, mut named) = (Vec::new(), Vec::new());
    let mut unanswered = false;
    // The newest `Served`: whether it is of this run, and how the work ended.
    let mut last_end = None;
    for (at, record) in records.iter().enumerate() {
        match &*record.event {
            Event::MessageAppended(e) if at >= earlier && e.message.role == Role::User => {
                if let Some((id, _)) = sent.iter().find(|(_, text)| *text == e.message.text()) {
                    taken.push(*id);
                    unanswered = true;
                }
            }
            Event::MessageAppended(e) if e.message.role == Role::Assistant => unanswered = false,
            _ => {}
        }
        if let Some(served) = record.custom::<Served>() {
            let served = served.unwrap();
            if at >= earlier {
                named.extend(served.deliveries);
                assert_eq!(named, taken, "a Served names what was taken since the last");
            }
            last_end = Some((at >= earlier, served.end));
        }
    }
    let stopped = matches!(result, Err(Error::Journal(_)));
    assert!(stops || !stopped);
    if stopped {
        return;
    }
    assert_eq!(named, taken, "every delivery taken is named");
    let sent: Vec<DeliveryId> = sent.iter().map(|(id, _)| *id).collect();
    assert!(sent.starts_with(&taken), "in order, none left out");
    match result {
        Ok(message) => {
            let latest = history.iter().rev().find(|m| m.role == Role::Assistant);
            let latest = latest.cloned().unwrap_or_else(|| Arc::new(Message::assistant("")));
            assert_eq!(*message, latest);
            assert!(!matches!(last_end, Some((true, ServeEnd::Failed { .. }))), "{last_end:?}");
        }
        Err(Error::Provider(_) | Error::UnexpectedStop(_)) => {
            assert!(matches!(last_end, Some((_, ServeEnd::Failed { .. }))), "{last_end:?}");
        }
        Err(e) => panic!("{e}"),
    }
    let closed = done.iter().position(|a| *a == Action::Close);
    let cut_short = closed.is_some_and(|at| done[at..].contains(&Action::Interrupt));
    if result.is_ok() && !cut_short && !is_over(history) {
        assert_eq!(taken, sent, "it reads everything queued before the close");
        assert!(!unanswered || done.contains(&Action::Interrupt), "and the model had a turn on it");
    }
}

/// Whether `history` ends as the policy's does when the model is done.
fn is_over(history: &[Arc<Message>]) -> bool {
    let Some(last) = history.last() else { return false };
    let finished =
        |b: &Block| b.as_tool_result().is_some_and(|r| !r.is_error && r.id.starts_with(FINISH));
    last.role == Role::Assistant && last.text() == ANSWER || last.content.iter().any(finished)
}

#[hegel::test(test_cases = 1000)]
fn collaborative_keeps_its_promises_whatever_happens(tc: TestCase) {
    let finishes = tc.draw(gs::booleans());
    let continues = tc.draw(gs::booleans());
    let policy = || {
        let policy = Collaborative::new(if continues { continuing(1) } else { turns() });
        if finishes { policy.finish_on_tool(FINISH) } else { policy }
    };
    let mut replies: VecDeque<(Reply, Vec<Action>)> =
        (0..between(&tc, 0, 14)).map(|_| (draw_reply(&tc), draw_actions(&tc, 2))).collect();
    let draw_run = |stops: bool| Run {
        seeded: tc.draw(gs::booleans()),
        actions: draw_actions(&tc, 5),
        stops_after: stops.then(|| between(&tc, 1, 20)),
    };
    let mut runs: Vec<Run> = (0..between(&tc, 0, 2)).map(|_| draw_run(true)).collect();
    runs.push(draw_run(false));

    let (id, mut records, mut calls) = (AgentId::new(), Vec::new(), 0);
    let mut runtime = tokio::runtime::Builder::new_current_thread();
    let runtime = runtime.enable_time().start_paused(true).build().unwrap();
    for run in &runs {
        records = runtime.block_on(carry_out(policy(), run, &mut replies, &mut calls, id, records));
    }

    // Once the model is done, no run does anything but say so once.
    let mut history = Vec::new();
    let (mut over, mut said) = (false, 0);
    for record in &records {
        if let Event::MessageAppended(e) = &*record.event {
            assert!(!over, "it went on after the end with {:?}", e.message);
            history.push(e.message.clone());
            over = is_over(&history) && (finishes || e.message.role == Role::Assistant);
        }
        said += usize::from(over && record.custom::<Served>().is_some());
    }
    assert_eq!(said, usize::from(over), "{over}");
}
