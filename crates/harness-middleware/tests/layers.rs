//! What each layer documents holds whatever the order of the layers, and the history stays valid,
//! while calls fail, the user interrupts, and the process stops and resumes the agent. No request
//! changes what the model had read before its reasoning.

use std::collections::VecDeque;
use std::num::NonZeroU32;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use futures::stream::BoxStream;
use harness_core::middleware::ContextUpdate;
use harness_core::middleware::Middleware;
use harness_core::middleware::ModelCall;
use harness_core::middleware::ModelCallReq;
use harness_core::middleware::Next;
use harness_core::*;
use harness_middleware::Budget;
use harness_middleware::LowerBlocks;
use harness_middleware::Retry;
use harness_middleware::SUMMARY_INSTRUCTIONS;
use harness_middleware::Summarize;
use harness_middleware::SummarizeOptions;
use harness_middleware::TurnLimit;
use harness_middleware::TurnWarning;
use harness_policies::Chat;
use harness_policies::OnMaxTokens;
use harness_policies::OnRefused;
use harness_policies::ServeEnd;
use harness_policies::Served;
use harness_policies::Service;
use harness_policies::Turns;
use harness_testing::EchoTool;
use harness_testing::MemoryJournal;
use harness_testing::PreservedThinking;
use harness_testing::check_tool_pairing;
use hegel::TestCase;
use hegel::generators as gs;
use serde_json::json;
use tokio::sync::Notify;

/// Longer than anything here takes, on a clock that skips waits.
const GUARD: Duration = Duration::from_secs(3600);
const INSTRUCTIONS: &str = "Be brief.";
const WARNING: &str = "Turns left: ";

fn between(tc: &TestCase, least: usize, most: usize) -> usize {
    tc.draw(gs::integers::<usize>().min_value(least).max_value(most))
}

/// What the provider does with one request.
#[derive(Clone, Debug)]
enum Reply {
    Text,
    ToolUse,
    CutOff,
    Overloaded,
    Refused,
    /// Streams nothing until the call is stopped.
    Stalls,
}

/// How a call ended, as the layer around it saw it.
#[derive(Clone, Debug, PartialEq)]
enum End {
    /// It returned a reply, which used so many tokens.
    Used(u64),
    /// It failed with a provider error that says to try again.
    Retryable,
    Failed(String),
    /// It was cancelled, or dropped unfinished.
    Stopped,
}

/// One call through the chain at some depth, with the calls the layer below that depth made of it.
#[derive(Clone, Debug)]
struct Call {
    turn: Option<u32>,
    messages: Vec<Arc<Message>>,
    inner: Vec<Call>,
    end: End,
}

/// What happened in one run, seen from between the layers and from the provider.
#[derive(Default)]
struct Seen {
    /// The calls under way, outermost first.
    open: Vec<Call>,
    done: Vec<Call>,
    /// What a check that ran inside the agent found wrong.
    wrong: Vec<String>,
}

/// Sits between two layers, `depth` layers from the outside, and notes the calls that pass.
struct Between {
    depth: usize,
    seen: Arc<Mutex<Seen>>,
}

/// Notes the end of a call, `Stopped` if it is dropped with no other.
struct Passing {
    depth: usize,
    seen: Arc<Mutex<Seen>>,
    end: End,
}

impl Drop for Passing {
    fn drop(&mut self) {
        let mut seen = self.seen.lock().unwrap();
        let Some(mut call) = seen.open.pop() else { return };
        call.end = self.end.clone();
        if seen.open.len() != self.depth {
            seen.wrong.push(format!("calls ended out of order at depth {}", self.depth));
        }
        match seen.open.last_mut() {
            Some(outer) => outer.inner.push(call),
            None => seen.done.push(call),
        }
    }
}

#[async_trait]
impl Middleware<ModelCall> for Between {
    async fn handle(&self, req: ModelCallReq, next: Next<ModelCall>) -> Result<Outcome> {
        let messages = req.request.messages.clone();
        let call = Call { turn: req.turn, messages, inner: Vec::new(), end: End::Stopped };
        self.seen.lock().unwrap().open.push(call);
        let mut passing = Passing { depth: self.depth, seen: self.seen.clone(), end: End::Stopped };
        let result = next.run(req).await;
        passing.end = match &result {
            Ok(outcome) => End::Used(outcome.usage.total()),
            Err(Error::Provider(e)) if e.is_retryable() => End::Retryable,
            Err(Error::Cancelled | Error::Interrupted) => End::Stopped,
            Err(e) => End::Failed(e.to_string()),
        };
        result
    }
}

/// Replies as drawn, then with text, and checks every request.
struct Drawn {
    replies: Mutex<VecDeque<(Reply, u64)>>,
    seen: Arc<Mutex<Seen>>,
    stalled: Arc<Notify>,
}

impl Provider for Drawn {
    fn model(&self) -> &str {
        "drawn"
    }

    fn complete(&self, request: ModelRequest) -> BoxStream<'static, ProviderEvent> {
        let summarizes = request.messages[0].text() == SUMMARY_INSTRUCTIONS;
        if let Err(why) = check_request(&request.messages) {
            self.seen.lock().unwrap().wrong.push(format!("{why}: {:?}", request.messages));
        }
        let (reply, tokens) = self.replies.lock().unwrap().pop_front().unwrap_or((Reply::Text, 1));
        let done = |content: Content, stop| {
            let usage = Usage { output_tokens: tokens, ..Usage::default() };
            ProviderEvent::Done { content, stop, usage }
        };
        let error = |kind| ProviderEvent::Error(ProviderError::new(kind, "drawn"));
        let event = match reply {
            Reply::Text => done(text_content("some words of an answer"), StopReason::EndTurn),
            // The summarizer has no tools.
            Reply::ToolUse if summarizes => done(text_content("summary"), StopReason::EndTurn),
            Reply::ToolUse => {
                let calls = ["a", "b"].map(|name| {
                    let id = format!("{}-{name}", request.messages.len());
                    let input = json!({ "text": "a result of some words" });
                    Block::ToolUse(ToolUse { id, name: "echo".into(), input })
                });
                done(calls.to_vec(), StopReason::ToolUse)
            }
            Reply::CutOff => done(text_content("some words of"), StopReason::MaxTokens),
            Reply::Overloaded => error(ProviderErrorKind::Overloaded),
            Reply::Refused => error(ProviderErrorKind::InvalidRequest),
            Reply::Stalls => {
                self.stalled.notify_one();
                return futures::stream::pending().boxed();
            }
        };
        futures::stream::iter([event]).boxed()
    }
}

fn check_request(messages: &[Arc<Message>]) -> std::result::Result<(), String> {
    check_tool_pairing(messages)?;
    if messages[0].role != Role::System {
        return Err("a request without its instructions".into());
    }
    let last = messages.iter().rfind(|m| m.role != Role::System);
    if last.is_none_or(|m| m.role == Role::Assistant) {
        return Err("a request with nothing to answer".into());
    }
    if messages.iter().any(|m| m.content.iter().any(|b| lowered(b).is_some())) {
        return Err("a request with a block that is to be lowered".into());
    }
    Ok(())
}

fn note() -> Block {
    Block::Custom(Custom::new("test.note", json!({})).unwrap())
}

fn lowered(block: &Block) -> Option<Content> {
    matches!(block, Block::Custom(_)).then(|| text_content("[a note]"))
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Layer {
    Retry,
    Budget,
    TurnLimit,
    LowerBlocks,
}

/// The limits the layers of a case hold to.
#[derive(Clone, Debug)]
struct Limits {
    /// The layers, outermost first.
    order: Vec<Layer>,
    /// They are the runtime's, so the summarizer's calls pass them too.
    of_runtime: bool,
    attempts: usize,
    tokens: u64,
    turns: u32,
    warn_within: u32,
    /// The warning is the outer context layer, and the summary the inner one.
    warns_outside: bool,
    trigger: u64,
    keep: u64,
}

fn draw_limits(tc: &TestCase) -> Limits {
    let mut left = vec![Layer::Retry, Layer::Budget, Layer::TurnLimit, Layer::LowerBlocks];
    let mut order = Vec::new();
    while !left.is_empty() {
        order.push(left.remove(between(tc, 0, left.len() - 1)));
    }
    let trigger = between(tc, 10, 80) as u64;
    Limits {
        order,
        of_runtime: tc.draw(gs::booleans()),
        attempts: between(tc, 1, 3),
        tokens: 10 * between(tc, 1, 40) as u64,
        turns: between(tc, 1, 12) as u32,
        warn_within: between(tc, 0, 3) as u32,
        warns_outside: tc.draw(gs::booleans()),
        trigger,
        keep: between(tc, 1, trigger as usize / 2) as u64,
    }
}

/// What a layer makes of a request's messages.
type Change<'a> = dyn Fn(&[Arc<Message>]) -> Vec<Arc<Message>> + 'a;

/// Checks that `layer` did with `call` what it documents. `spent` is what the budget has counted.
fn check_call(limits: &Limits, layer: Layer, call: &Call, spent: &mut u64) {
    let passed_on = |change: &Change<'_>| {
        let expected = change(&call.messages);
        assert!(call.inner.iter().all(|inner| inner.messages == expected), "{layer:?}: {call:?}");
    };
    let same_end = || {
        let [inner] = &call.inner[..] else { panic!("{layer:?}: {call:?}") };
        assert_eq!(call.end, inner.end, "{layer:?}");
    };
    match layer {
        Layer::Retry => {
            passed_on(&<[_]>::to_vec);
            let (last, failed) = call.inner.split_last().expect("at least one attempt");
            assert!(call.inner.len() <= limits.attempts, "{call:?}");
            assert!(failed.iter().all(|attempt| attempt.end == End::Retryable), "{call:?}");
            match &last.end {
                // Stopped while it waited to try again.
                End::Retryable if call.end == End::Stopped => {}
                End::Retryable => assert_eq!(call.inner.len(), limits.attempts),
                end => assert_eq!(call.end, *end),
            }
        }
        Layer::Budget => {
            passed_on(&<[_]>::to_vec);
            if *spent >= limits.tokens {
                let (limit, max) = (Limit::Tokens, limits.tokens);
                let over = Error::BudgetExceeded { limit, max, spent: *spent };
                assert_eq!((call.inner.len(), &call.end), (0, &End::Failed(over.to_string())));
                return;
            }
            same_end();
            if let End::Used(tokens) = call.end {
                *spent += tokens;
            }
        }
        Layer::TurnLimit => {
            let Some(turn) = call.turn else { return same_end() };
            if turn > limits.turns {
                let (max, spent) = (u64::from(limits.turns), u64::from(turn - 1));
                let over = Error::BudgetExceeded { limit: Limit::Turns, max, spent };
                assert_eq!((call.inner.len(), &call.end), (0, &End::Failed(over.to_string())));
                return;
            }
            same_end();
            passed_on(&<[_]>::to_vec);
            let left = limits.turns - (turn - 1);
            let expected = (left <= limits.warn_within).then_some(left);
            let since = call.messages.iter().rev().take_while(|m| m.role != Role::Assistant);
            let warnings = since.filter_map(|m| m.text().strip_prefix(WARNING)?.parse().ok());
            let mut warnings: Vec<u32> = warnings.collect();
            // A summary keeps the warnings before the replies it replaced.
            if call.messages.iter().any(|m| m.text().starts_with("[Summary of the earlier")) {
                assert!(warnings.is_sorted_by(|newer, older| newer < older), "{call:?}");
                warnings.truncate(1);
            }
            assert_eq!(warnings, Vec::from_iter(expected), "{call:?}");
        }
        Layer::LowerBlocks => {
            same_end();
            passed_on(&|messages| {
                let lower = |block: &Block| lowered(block).unwrap_or_else(|| vec![block.clone()]);
                let lower = |m: &Arc<Message>| {
                    Arc::new(Message::new(m.role, m.content.iter().flat_map(lower).collect()))
                };
                messages.iter().map(lower).collect()
            });
        }
    }
}

/// Checks `call`, which passed the layers of `limits` from the one at `depth`.
fn check_calls(limits: &Limits, depth: usize, call: &Call, spent: &mut u64) {
    if let End::Failed(error) = &call.end {
        assert!(!error.contains("messages."), "{error}: {:#?}", call.messages);
    }
    let Some(layer) = limits.order.get(depth) else { return };
    // The budget's count when it decided on this call, which came before what the call spent.
    check_call(limits, *layer, call, spent);
    for inner in &call.inner {
        check_calls(limits, depth + 1, inner, spent);
    }
}

/// Checks the agent's `records`: what each summary replaced, and what the history holds.
fn check_history(limits: &Limits, records: &[Record], sent: &[Content]) {
    let copy = |r: &Record| Record { seq: r.seq, ts_millis: r.ts_millis, event: r.event.clone() };
    let history = |end: usize| history(records[..end].iter().map(copy)).unwrap();
    let system = |messages: &[Arc<Message>]| -> Vec<Arc<Message>> {
        messages.iter().filter(|m| m.role == Role::System).cloned().collect()
    };
    let mut turns = 0;
    for (at, record) in records.iter().enumerate() {
        match &*record.event {
            Event::ContextCheckpoint(_) => {
                let (before, mut after) = (history(at), history(at + 1));
                check_tool_pairing(&after).unwrap();
                if system(&before).len() < system(&after).len() {
                    let warning = after.pop().unwrap();
                    let left = limits.turns - turns;
                    assert_eq!(*warning, Message::system(format!("{WARNING}{left}")));
                    if before == after {
                        continue;
                    }
                }
                assert_eq!(system(&before), system(&after));
                let read = before.iter().rposition(|m| m.role == Role::Assistant);
                let unread = &before[read.map_or(0, |at| at + 1)..];
                assert!(after.ends_with(unread), "{before:?} became {after:?}");
                let rest: Vec<_> = after.iter().filter(|m| m.role != Role::System).collect();
                assert!(rest[0].text().starts_with("[Summary of the earlier"), "{after:?}");
                assert!(rest.get(1).is_none_or(|m| m.role != Role::Tool), "{after:?}");
                assert!(rest.len() < before.len(), "{before:?} became {after:?}");
            }
            Event::MessageAppended(appended) if appended.message.role == Role::User => {
                assert!(sent.contains(&appended.message.content), "{:?}", appended.message);
            }
            Event::ModelCallCompleted(call) => turns += u32::from(call.turn.is_some()),
            _ => {}
        }
        if let Some(served) = record.custom::<Served>()
            && let ServeEnd::Failed { error, .. } = served.unwrap().end
        {
            // What the provider and the limits may do, and nothing a layer did wrong.
            let causes = ["provider error: ", "budget exceeded: ", "unexpected stop reason: "];
            assert!(causes.iter().any(|cause| error.starts_with(cause)), "{error}");
        }
    }
    assert!(turns <= limits.turns, "{turns} turns completed");
    check_tool_pairing(&history(records.len())).unwrap();
}

/// How one run of the agent goes.
#[derive(Clone, Debug)]
struct Run {
    /// Whether each prompt holds a note.
    prompts: Vec<bool>,
    /// The process stops after so many appends.
    stops_after: Option<usize>,
}

fn draw_run(tc: &TestCase, stops: bool) -> Run {
    let prompts = (0..between(tc, 1, 4)).map(|_| tc.draw(gs::booleans())).collect();
    Run { prompts, stops_after: stops.then(|| between(tc, 1, 40)) }
}

fn prompt(has_note: bool) -> Content {
    let mut content = text_content("a prompt of several words");
    content.extend(has_note.then(note));
    content
}

fn agent(limits: &Limits, provider: Arc<dyn Provider>) -> Agent {
    let turns = Turns {
        on_max_tokens: OnMaxTokens::Fail,
        max_turns: NonZeroU32::new(6),
        on_refused: OnRefused::Fail,
        max_tool_concurrency: NonZeroUsize::new(2).unwrap(),
    };
    let summarize = Summarize::new(SummarizeOptions {
        provider: provider.clone(),
        trigger_tokens: limits.trigger,
        keep_recent_tokens: limits.keep,
        params: ModelParams::default(),
        max_input_bytes: None,
        max_summary_bytes: 10_000,
        timeout: Duration::from_secs(60),
        instructions: SUMMARY_INSTRUCTIONS.into(),
    });
    let note = |left| format!("{WARNING}{left}");
    let mut layers: [Arc<dyn Middleware<ContextUpdate>>; 2] =
        [Arc::new(TurnWarning::new(limits.turns, limits.warn_within, note)), Arc::new(summarize)];
    if !limits.warns_outside {
        layers.reverse();
    }
    let agent = Agent::new(provider, Arc::new(Service::new(Arc::new(Chat::new(turns)))))
        .instructions(INSTRUCTIONS)
        .tool(Arc::new(EchoTool));
    layers.into_iter().fold(agent, Agent::layer_context)
}

/// The layers in their order, with a [`Between`] outside each and inside the last.
fn chain(
    limits: &Limits,
    spent: u64,
    seen: &Arc<Mutex<Seen>>,
) -> (Arc<Budget>, Vec<Arc<dyn Middleware<ModelCall>>>) {
    let budget = Arc::new(Budget::new().max_total_tokens(limits.tokens, spent));
    let mut chain: Vec<Arc<dyn Middleware<ModelCall>>> = Vec::new();
    for (depth, layer) in limits.order.iter().enumerate() {
        chain.push(Arc::new(Between { depth, seen: seen.clone() }));
        chain.push(match layer {
            Layer::Retry => {
                let (attempts, wait) = (limits.attempts as u32, Duration::from_millis(10));
                Arc::new(Retry::new(NonZeroU32::new(attempts).unwrap(), wait, wait))
            }
            Layer::Budget => budget.clone(),
            Layer::TurnLimit => Arc::new(TurnLimit::new(limits.turns)),
            Layer::LowerBlocks => Arc::new(LowerBlocks::new(lowered)),
        });
    }
    chain.push(Arc::new(Between { depth: limits.order.len(), seen: seen.clone() }));
    (budget, chain)
}

/// Runs agent `id` on `records` as `run` says, checks what its layers did, and returns the records
/// after it.
async fn carry_out(
    limits: &Limits,
    run: &Run,
    replies: &mut VecDeque<(Reply, u64)>,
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
    let counted = |r: &Record| limits.of_runtime || r.event.agent() == Some(id);
    let resumes = records.iter().any(|r| r.event.agent() == Some(id));
    let mut spent = usage(records.into_iter().filter(counted)).tokens.total();

    let (seen, stalled) = (Arc::new(Mutex::new(Seen::default())), Arc::new(Notify::new()));
    let provider = Arc::new(Drawn {
        replies: Mutex::new(std::mem::take(replies)),
        seen: seen.clone(),
        stalled: stalled.clone(),
    });
    let (budget, chain) = chain(limits, spent, &seen);
    // It refuses a request in which anything that came before its reasoning has changed.
    let mut agent = agent(limits, Arc::new(PreservedThinking::new(provider.clone())));
    let mut harness = Harness::builder(journal.clone());
    for layer in chain {
        match limits.of_runtime {
            true => harness = harness.layer_model(layer),
            false => agent = agent.layer_model(layer),
        }
    }
    let harness = harness.build();
    let started = match resumes {
        true => harness.resume(id, agent).execute().await,
        false => {
            let inbox = harness.reserve_inbox_at(id).unwrap();
            harness.spawn(agent).inbox(&inbox).execute().await
        }
    };
    if let Ok(handle) = started {
        let me = harness.endpoint();
        let work = async {
            for has_note in &run.prompts {
                let _ = me.request(id, prompt(*has_note), GUARD).await;
            }
            handle.close_inbox();
            handle.join().await
        };
        let interrupts = async {
            loop {
                stalled.notified().await;
                handle.interrupt(None);
            }
        };
        let ended = tokio::select! {
            ended = tokio::time::timeout(GUARD, work) => ended.expect("the service ends"),
            () = interrupts => unreachable!(),
        };
        match (ended, run.stops_after) {
            (Ok(_), _) | (Err(Error::Journal(_)), Some(_)) => {}
            (Err(e), _) => panic!("the service failed: {e}"),
        }
    }
    harness.shutdown().await;

    let seen = std::mem::take(&mut *seen.lock().unwrap());
    assert!(seen.wrong.is_empty(), "{:#?}", seen.wrong);
    assert!(seen.open.is_empty(), "{:#?}", seen.open);
    for call in &seen.done {
        check_calls(limits, 0, call, &mut spent);
    }
    assert_eq!(budget.tokens_spent(), spent);
    *replies = std::mem::take(&mut *provider.replies.lock().unwrap());
    journal.records()
}

#[hegel::test(test_cases = 400)]
fn layers_in_any_order_keep_their_promises(tc: TestCase) {
    let limits = draw_limits(&tc);
    let mut replies: VecDeque<(Reply, u64)> = (0..between(&tc, 0, 40))
        .map(|_| {
            let reply = match between(&tc, 0, 9) {
                0..=2 => Reply::ToolUse,
                3 | 4 => Reply::Overloaded,
                5 => Reply::Refused,
                6 => Reply::Stalls,
                7 => Reply::CutOff,
                _ => Reply::Text,
            };
            (reply, 10 * between(&tc, 1, 3) as u64)
        })
        .collect();
    let mut runs: Vec<Run> = (0..between(&tc, 0, 2)).map(|_| draw_run(&tc, true)).collect();
    runs.push(draw_run(&tc, false));
    let sent: Vec<Content> = [false, true].map(prompt).to_vec();

    let id = AgentId::new();
    let mut records = Vec::new();
    let mut runtime = tokio::runtime::Builder::new_current_thread();
    let runtime = runtime.enable_time().start_paused(true).build().unwrap();
    for run in &runs {
        records = runtime.block_on(carry_out(&limits, run, &mut replies, id, records));
    }
    let own: Vec<Record> = records.into_iter().filter(|r| r.event.agent() == Some(id)).collect();
    check_history(&limits, &own, &sent);
}
