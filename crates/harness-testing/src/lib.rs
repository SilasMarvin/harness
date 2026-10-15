//! Test support for code built on harness-core.
//!
//! - [`ScriptedProvider`]: replays scripted model responses, from one script or one per key of the
//!   request, and records every request it receives.
//! - [`EchoTool`]: a tool with a required-field schema that echoes its input.
//! - [`MemoryJournal`]: an in-memory journal that can be told to fail.
//! - [`check_tool_pairing`]: checks that a history is valid provider input with respect to tools.
//! - [`transcript`]: every message journaled for an agent, ignoring context checkpoints.
//! - [`drain_events`]: collects a subscription's events until a number of agents have finished.
//! - [`serve_once`]: a one-request HTTP server that captures the request, for exercising providers.

use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::future::Future;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use futures::FutureExt;
use futures::StreamExt;
use futures::future::BoxFuture;
use futures::future::Shared;
use futures::stream::BoxStream;
use harness_core::AgentId;
use harness_core::Content;
use harness_core::Cx;
use harness_core::Delta;
use harness_core::Error;
use harness_core::Event;
use harness_core::Events;
use harness_core::Journal;
use harness_core::Message;
use harness_core::ModelRequest;
use harness_core::Provider;
use harness_core::ProviderError;
use harness_core::ProviderErrorKind;
use harness_core::ProviderEvent;
use harness_core::Record;
use harness_core::StopReason;
use harness_core::Text;
use harness_core::Tool;
use harness_core::ToolError;
use harness_core::ToolResult;
use harness_core::ToolUse;
use harness_core::Usage;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;

/// One scripted model response.
///
/// A reply with tool uses stops with [`StopReason::ToolUse`]; any other reply stops with
/// [`StopReason::EndTurn`]. [`Step::stop`] overrides either.
#[derive(Clone, Debug)]
pub struct Step {
    kind: StepKind,
    gate: Option<Gate>,
}

#[derive(Clone)]
struct Gate(Shared<BoxFuture<'static, ()>>);

impl std::fmt::Debug for Gate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Gate")
    }
}

#[derive(Clone, Debug)]
enum StepKind {
    Reply(Reply),
    Error(ProviderError),
}

#[derive(Clone, Debug)]
struct Reply {
    text: Option<String>,
    streamed: bool,
    /// The most characters of a tool use's input in one delta; `None` for the whole input.
    input_piece: Option<NonZeroUsize>,
    tool_uses: Vec<ToolUse>,
    usage: Usage,
    stop: Option<StopReason>,
    /// Stream this many characters of the text, then never finish.
    stall_after: Option<usize>,
}

impl Step {
    pub fn text(text: impl Into<String>) -> Self {
        Self::reply(Some(text.into()), Vec::new())
    }

    pub fn tool_use(id: impl Into<String>, name: impl Into<String>, input: Value) -> Self {
        Self::reply(None, vec![ToolUse { id: id.into(), name: name.into(), input }])
    }

    pub fn tool_uses<I, S, N>(uses: I) -> Self
    where
        I: IntoIterator<Item = (S, N, Value)>,
        S: Into<String>,
        N: Into<String>,
    {
        let tool_uses = uses
            .into_iter()
            .map(|(id, name, input)| ToolUse { id: id.into(), name: name.into(), input })
            .collect();
        Self::reply(None, tool_uses)
    }

    /// The provider stream yields a [`ProviderErrorKind::Other`] error with `message` for this
    /// call.
    pub fn error(message: impl Into<String>) -> Self {
        Self::provider_error(ProviderError::new(ProviderErrorKind::Other, message))
    }

    /// The provider stream yields `error` for this call.
    pub fn provider_error(error: ProviderError) -> Self {
        Self { kind: StepKind::Error(error), gate: None }
    }

    /// Put a text block before this reply's tool uses.
    ///
    /// # Panics
    ///
    /// On an error step.
    pub fn text_before(mut self, text: impl Into<String>) -> Self {
        self.reply_mut("text_before").text = Some(text.into());
        self
    }

    /// Stream this reply before the final content: its text as one delta per character, then each
    /// tool use's input in deltas of at most `tool_input_piece` characters, or as one delta when
    /// `None`.
    ///
    /// # Panics
    ///
    /// On an error step.
    pub fn streamed(mut self, tool_input_piece: Option<NonZeroUsize>) -> Self {
        let reply = self.reply_mut("streamed");
        reply.streamed = true;
        reply.input_piece = tool_input_piece;
        self
    }

    /// Stream the first `chars` characters of this reply's text, one delta per character, then
    /// never finish: the call runs until it is stopped.
    ///
    /// # Panics
    ///
    /// On an error step.
    pub fn stall_after(mut self, chars: usize) -> Self {
        self.reply_mut("stall_after").stall_after = Some(chars);
        self
    }

    /// Hold this step until `ready` completes: the call's stream yields nothing before then. The
    /// call's request is recorded when the call is made.
    pub fn after(mut self, ready: impl Future<Output = ()> + Send + 'static) -> Self {
        self.gate = Some(Gate(ready.boxed().shared()));
        self
    }

    /// Report `usage` for this reply.
    ///
    /// # Panics
    ///
    /// On an error step.
    pub fn usage(mut self, usage: Usage) -> Self {
        self.reply_mut("usage").usage = usage;
        self
    }

    /// Stop with `reason` instead of the one implied by the reply's tool calls.
    ///
    /// # Panics
    ///
    /// On an error step.
    pub fn stop(mut self, reason: StopReason) -> Self {
        self.reply_mut("stop").stop = Some(reason);
        self
    }

    fn reply(text: Option<String>, tool_uses: Vec<ToolUse>) -> Self {
        Self {
            kind: StepKind::Reply(Reply {
                text,
                streamed: false,
                input_piece: None,
                tool_uses,
                usage: Usage::default(),
                stop: None,
                stall_after: None,
            }),
            gate: None,
        }
    }

    fn reply_mut(&mut self, setter: &str) -> &mut Reply {
        match &mut self.kind {
            StepKind::Reply(reply) => reply,
            StepKind::Error(_) => panic!("Step::{setter} on an error step, which has no reply"),
        }
    }

    fn into_stream(self) -> BoxStream<'static, ProviderEvent> {
        let events = match Self::stalled(&self.kind) {
            Some(streamed) => {
                futures::stream::iter(streamed).chain(futures::stream::pending()).boxed()
            }
            None => futures::stream::iter(Self::events(self.kind)).boxed(),
        };
        match self.gate {
            None => events.boxed(),
            Some(Gate(ready)) => ready.map(|()| events).flatten_stream().boxed(),
        }
    }

    /// The deltas a reply that stalls streams.
    fn stalled(kind: &StepKind) -> Option<Vec<ProviderEvent>> {
        let StepKind::Reply(Reply { text, stall_after: Some(chars), .. }) = kind else {
            return None;
        };
        let text = text.as_deref().unwrap_or_default().chars().take(*chars);
        Some(text.map(|c| ProviderEvent::Delta(Delta::Text(c.into()))).collect())
    }

    fn events(kind: StepKind) -> Vec<ProviderEvent> {
        let Reply { text, streamed, input_piece, tool_uses, usage, stop, stall_after: _ } =
            match kind {
                StepKind::Error(error) => return vec![ProviderEvent::Error(error)],
                StepKind::Reply(reply) => reply,
            };
        let mut events = Vec::new();
        let mut content: Content = Vec::new();
        if let Some(text) = text.filter(|t| !t.is_empty()) {
            if streamed {
                events.extend(text.chars().map(|c| ProviderEvent::Delta(Delta::Text(c.into()))));
            }
            content.push(Box::new(Text { text }));
        }
        let stop = stop.unwrap_or(if tool_uses.is_empty() {
            StopReason::EndTurn
        } else {
            StopReason::ToolUse
        });
        if streamed {
            for t in &tool_uses {
                let json: Vec<char> = t.input.to_string().chars().collect();
                let piece = input_piece.map_or(json.len(), NonZeroUsize::get);
                events.extend(json.chunks(piece).map(|piece| {
                    ProviderEvent::Delta(Delta::ToolInput {
                        tool_use: t.id.clone(),
                        name: t.name.clone(),
                        json: piece.iter().collect(),
                    })
                }));
            }
        }
        content.extend(tool_uses.into_iter().map(|t| Box::new(t) as _));
        events.push(ProviderEvent::Done { content, stop, usage });
        events
    }
}

/// A [`Provider`] that answers each `complete` call with the next [`Step`] of its script
/// ([`keyed`](Self::keyed) picks one per request); an exhausted script yields a "script exhausted"
/// error.
pub struct ScriptedProvider {
    key: Option<KeyFn>,
    scripts: Mutex<HashMap<String, VecDeque<Step>>>,
    requests: Mutex<Vec<ModelRequest>>,
}

type KeyFn = Box<dyn Fn(&ModelRequest) -> String + Send + Sync>;

impl ScriptedProvider {
    /// The provider's [`model`](Provider::model).
    pub const MODEL: &str = "scripted";

    pub fn new(steps: impl IntoIterator<Item = Step>) -> Self {
        Self::with_scripts(None, [(String::new(), steps)])
    }

    /// A provider with one script per key: each call takes the next step of the script that
    /// `key` names for its request. A call whose key names no script yields a "no script for key"
    /// error, and one whose script is exhausted a "script exhausted for key" error.
    ///
    /// Keying by the first user message scripts each sub-agent by its prompt, whatever order
    /// concurrent sub-agents call in:
    ///
    /// ```
    /// use harness_core::Role;
    /// use harness_testing::ScriptedProvider;
    /// use harness_testing::Step;
    ///
    /// let provider = ScriptedProvider::keyed(
    ///     |request| {
    ///         let first = request.messages.iter().find(|m| m.role == Role::User);
    ///         first.map(|m| m.text()).unwrap_or_default()
    ///     },
    ///     [
    ///         ("summarize a", vec![Step::text("a, summarized")]),
    ///         ("summarize b", vec![Step::text("b")]),
    ///     ],
    /// );
    /// ```
    ///
    /// # Panics
    ///
    /// If `scripts` holds a key twice.
    pub fn keyed<K, S>(
        key: impl Fn(&ModelRequest) -> String + Send + Sync + 'static,
        scripts: impl IntoIterator<Item = (K, S)>,
    ) -> Self
    where
        K: Into<String>,
        S: IntoIterator<Item = Step>,
    {
        Self::with_scripts(Some(Box::new(key)), scripts)
    }

    fn with_scripts<K, S>(key: Option<KeyFn>, scripts: impl IntoIterator<Item = (K, S)>) -> Self
    where
        K: Into<String>,
        S: IntoIterator<Item = Step>,
    {
        let mut scripts_by_key = HashMap::new();
        for (k, s) in scripts {
            let k = k.into();
            assert!(!scripts_by_key.contains_key(&k), "duplicate script key {k:?}");
            scripts_by_key.insert(k, s.into_iter().collect());
        }
        Self { key, scripts: Mutex::new(scripts_by_key), requests: Mutex::new(Vec::new()) }
    }

    /// Number of `complete` calls so far, including ones past the end of a script or with no
    /// script.
    pub fn calls(&self) -> usize {
        self.requests.lock().unwrap().len()
    }

    /// Every request received, in call order.
    pub fn requests(&self) -> Vec<ModelRequest> {
        self.requests.lock().unwrap().clone()
    }
}

impl Provider for ScriptedProvider {
    fn model(&self) -> &str {
        Self::MODEL
    }

    fn complete(&self, request: ModelRequest) -> BoxStream<'static, ProviderEvent> {
        let key = self.key.as_ref().map_or_else(String::new, |key| key(&request));
        self.requests.lock().unwrap().push(request);
        let error = match self.scripts.lock().unwrap().get_mut(&key).map(VecDeque::pop_front) {
            Some(Some(step)) => return step.into_stream(),
            Some(None) if self.key.is_some() => format!("script exhausted for key {key:?}"),
            Some(None) => "script exhausted".into(),
            None => format!("no script for key {key:?}"),
        };
        futures::stream::iter(script_error(error)).boxed()
    }
}

fn script_error(message: String) -> [ProviderEvent; 1] {
    [ProviderEvent::Error(ProviderError::new(ProviderErrorKind::Other, message))]
}

/// Tool named `echo` that takes a string `text` and returns `echoed: {text}`.
pub struct EchoTool;

/// [`EchoTool`]'s input.
#[derive(Deserialize, JsonSchema)]
pub struct EchoInput {
    /// The text to echo.
    pub text: String,
}

impl Tool for EchoTool {
    type Input = EchoInput;
    type Output = String;

    fn name(&self) -> &str {
        "echo"
    }

    fn description(&self) -> &str {
        "Echo the given text back."
    }

    async fn call(&self, input: EchoInput, _cx: Cx) -> harness_core::Result<String, ToolError> {
        Ok(format!("echoed: {}", input.text))
    }
}

/// A [`Journal`] that keeps records in memory.
#[derive(Default)]
pub struct MemoryJournal {
    records: Mutex<Vec<Record>>,
    /// Number of further `append` calls that succeed; `None` for no limit.
    remaining_appends: Mutex<Option<usize>>,
}

impl MemoryJournal {
    pub fn new() -> Self {
        Self::default()
    }

    /// After `appends` more successful `append` calls, every call fails with [`Error::Journal`]
    /// and stores nothing.
    pub fn fail_after(&self, appends: usize) {
        *self.remaining_appends.lock().unwrap() = Some(appends);
    }

    /// Every record, in sequence order.
    pub fn records(&self) -> Vec<Record> {
        self.records.lock().unwrap().iter().map(clone_record).collect()
    }

    /// The events journaled for `agent`, in order.
    pub fn events_of(&self, agent: AgentId) -> Vec<Arc<Event>> {
        self.records
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.event.agent() == Some(agent))
            .map(|r| r.event.clone())
            .collect()
    }
}

#[async_trait]
impl Journal for MemoryJournal {
    /// Fails with [`Error::Journal`], storing nothing, for an event that is not durable or that
    /// belongs to no agent, and with [`Error::AlreadyJournaled`] for a new agent's
    /// `AgentSpawned` when it holds a record of that agent.
    async fn append(&self, events: &[Arc<Event>]) -> harness_core::Result<()> {
        for event in events {
            let refuse = |why: &str| {
                Error::Journal(format!(
                    "MemoryJournal: `{}` {why} and cannot be journaled",
                    event.tag()
                ))
            };
            if event.agent().is_none() {
                return Err(refuse("belongs to no agent"));
            }
            if !event.is_durable() {
                return Err(refuse("is not durable"));
            }
        }
        let mut records = self.records.lock().unwrap();
        for event in events {
            if let Event::AgentSpawned(spawned) = &**event
                && !spawned.resumed
                && records.iter().any(|r| r.event.agent() == Some(spawned.agent))
            {
                return Err(Error::AlreadyJournaled(spawned.agent));
            }
        }
        if let Some(remaining) = self.remaining_appends.lock().unwrap().as_mut() {
            if *remaining == 0 {
                return Err(Error::Journal("MemoryJournal: injected failure".into()));
            }
            *remaining -= 1;
        }
        let ts_millis = harness_core::now_millis();
        for event in events {
            let seq = records.len() as u64;
            records.push(Record { seq, ts_millis, event: event.clone() });
        }
        Ok(())
    }

    fn load(&self, agent: AgentId) -> BoxStream<'static, harness_core::Result<Record>> {
        let records: Vec<_> = self
            .records
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.event.agent() == Some(agent))
            .map(|r| Ok(clone_record(r)))
            .collect();
        futures::stream::iter(records).boxed()
    }

    fn agents(&self) -> BoxStream<'static, harness_core::Result<AgentId>> {
        let mut agents: Vec<AgentId> = Vec::new();
        for agent in self.records.lock().unwrap().iter().filter_map(|r| r.event.agent()) {
            if !agents.contains(&agent) {
                agents.push(agent);
            }
        }
        futures::stream::iter(agents.into_iter().map(Ok)).boxed()
    }
}

fn clone_record(r: &Record) -> Record {
    Record { seq: r.seq, ts_millis: r.ts_millis, event: r.event.clone() }
}

/// Checks that every tool use in `messages` is answered by exactly one tool result before the
/// next assistant message, and that every tool result answers an earlier tool use. Returns a
/// description of the first violation.
pub fn check_tool_pairing(messages: &[Arc<Message>]) -> Result<(), String> {
    let mut pending: HashSet<String> = HashSet::new();
    for (i, message) in messages.iter().enumerate() {
        let uses: Vec<&ToolUse> =
            message.content.iter().filter_map(|b| b.as_any().downcast_ref::<ToolUse>()).collect();
        if !uses.is_empty() {
            if !pending.is_empty() {
                return Err(format!("message {i} uses tools while {pending:?} are unanswered"));
            }
            for tu in uses {
                if !pending.insert(tu.id.clone()) {
                    return Err(format!("message {i} repeats tool use id {}", tu.id));
                }
            }
            continue;
        }
        for result in message.content.iter().filter_map(|b| b.as_any().downcast_ref::<ToolResult>())
        {
            if !pending.remove(&result.id) {
                return Err(format!(
                    "message {i} has a tool result for {}, which is not an unanswered tool use",
                    result.id
                ));
            }
        }
        if message.role == harness_core::Role::Assistant && !pending.is_empty() {
            return Err(format!("assistant message {i} follows unanswered tool uses {pending:?}"));
        }
    }
    if pending.is_empty() { Ok(()) } else { Err(format!("tool uses {pending:?} are unanswered")) }
}

/// Every message appended to an agent's history, in order: the messages of its
/// `MessageAppended` records. Every other event is ignored, context checkpoints included, so this
/// keeps messages a checkpoint has since removed from the history; [`harness_core::history`]
/// rebuilds the history as a resume does. Pass one agent's records, as [`Journal::load`] returns
/// them: another agent's messages would be interleaved.
pub fn transcript(records: impl IntoIterator<Item = Record>) -> Vec<Arc<Message>> {
    let appended = records.into_iter().filter_map(|r| match &*r.event {
        Event::MessageAppended(appended) => Some(appended.message.clone()),
        _ => None,
    });
    appended.collect()
}

/// Collect events from `events` until `finished` `AgentFinished` events have been seen or the
/// subscription ends. Lag markers are collected like any other event. Panics after `timeout`.
pub async fn drain_events(
    mut events: Events,
    finished: usize,
    timeout: Duration,
) -> Vec<Arc<Event>> {
    let drain = async {
        let mut out = Vec::new();
        let mut seen = 0;
        while seen < finished {
            let Ok(ev) = events.recv().await else { break };
            if matches!(*ev, Event::AgentFinished(_)) {
                seen += 1;
            }
            out.push(ev);
        }
        out
    };
    tokio::time::timeout(timeout, drain).await.unwrap_or_else(|_| {
        panic!("drain_events: timed out after {timeout:?} waiting for {finished} AgentFinished")
    })
}

/// Answers the first HTTP request on a local port with `status` (e.g. `"429 Too Many Requests"`)
/// and the JSON `body`, then closes. Returns the server's base URL and a handle that yields the raw
/// request (head and body) once the response is written.
pub async fn serve_once(status: &str, body: &str) -> (String, tokio::task::JoinHandle<String>) {
    use tokio::io::AsyncReadExt;
    use tokio::io::AsyncWriteExt;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let url = format!("http://{}", listener.local_addr().expect("local addr"));
    let response = format!(
        "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\
         connection: close\r\n\r\n{body}",
        body.len()
    );
    let server = tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.expect("accept");
        let mut read = Vec::new();
        let mut buf = vec![0u8; 16 * 1024];
        // Consume the whole request so the client is not reset mid-write.
        while !http_request_complete(&read) {
            let n = sock.read(&mut buf).await.expect("read");
            if n == 0 {
                break;
            }
            read.extend_from_slice(&buf[..n]);
        }
        sock.write_all(response.as_bytes()).await.expect("write");
        sock.shutdown().await.expect("shutdown");
        String::from_utf8_lossy(&read).into_owned()
    });
    (url, server)
}

fn http_request_complete(read: &[u8]) -> bool {
    let text = String::from_utf8_lossy(read);
    let Some(header_end) = text.find("\r\n\r\n") else { return false };
    let content_length = text[..header_end]
        .lines()
        .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:")?.trim().parse().ok())
        .unwrap_or(0usize);
    read.len() >= header_end + 4 + content_length
}

#[cfg(test)]
mod tests {
    use super::*;

    fn uses(ids: &[&str]) -> Arc<Message> {
        let content = ids
            .iter()
            .map(|id| {
                Box::new(ToolUse {
                    id: (*id).into(),
                    name: "t".into(),
                    input: serde_json::json!({}),
                }) as _
            })
            .collect();
        Arc::new(Message { role: harness_core::Role::Assistant, content })
    }

    fn results(ids: &[&str]) -> Arc<Message> {
        let results = ids
            .iter()
            .map(|id| ToolResult { id: (*id).into(), content: Vec::new(), is_error: false })
            .collect();
        Arc::new(Message::tool_results(results))
    }

    fn request(user: &str) -> ModelRequest {
        ModelRequest {
            messages: vec![Arc::new(Message::user(user))],
            tools: Vec::new(),
            params: Default::default(),
        }
    }

    fn reply(provider: &ScriptedProvider, user: &str) -> Result<String, String> {
        let events =
            futures::executor::block_on(provider.complete(request(user)).collect::<Vec<_>>());
        match events.into_iter().next() {
            Some(ProviderEvent::Done { content, .. }) => Ok(harness_core::render_text(&content)),
            Some(ProviderEvent::Error(e)) => Err(e.to_string()),
            other => panic!("unexpected event {other:?}"),
        }
    }

    #[test]
    fn a_keyed_provider_answers_each_call_from_the_script_its_key_names() {
        let provider = ScriptedProvider::keyed(
            |r| r.messages[0].text(),
            [("a", vec![Step::text("a1"), Step::text("a2")]), ("b", vec![Step::text("b1")])],
        );
        assert_eq!(reply(&provider, "b").unwrap(), "b1");
        assert_eq!(reply(&provider, "a").unwrap(), "a1");
        assert!(reply(&provider, "b").unwrap_err().contains("script exhausted for key \"b\""));
        assert_eq!(reply(&provider, "a").unwrap(), "a2");
        assert!(reply(&provider, "c").unwrap_err().contains("no script for key \"c\""));
        assert_eq!(provider.calls(), 5);
    }

    #[test]
    fn a_step_after_a_future_streams_once_it_completes() {
        let ready = Arc::new(tokio::sync::Notify::new());
        let notified = ready.clone();
        let provider = ScriptedProvider::new([
            Step::text("held").after(async move { notified.notified().await }),
            Step::text("next"),
        ]);
        let mut held = provider.complete(request("a"));
        assert!(held.next().now_or_never().is_none());
        assert_eq!(provider.calls(), 1);
        assert_eq!(reply(&provider, "b").unwrap(), "next");
        assert!(held.next().now_or_never().is_none());
        ready.notify_one();
        let done = futures::executor::block_on(held.next());
        assert!(matches!(done, Some(ProviderEvent::Done { .. })), "{done:?}");
    }

    #[test]
    fn a_stalled_step_streams_its_first_characters_and_never_finishes() {
        let provider = ScriptedProvider::new([Step::text("hello world").stall_after(5)]);
        let mut stream = provider.complete(request("a"));
        let mut text = String::new();
        for _ in 0..5 {
            match stream.next().now_or_never() {
                Some(Some(ProviderEvent::Delta(Delta::Text(t)))) => text.push_str(&t),
                other => panic!("{other:?}"),
            }
        }
        assert_eq!(text, "hello");
        assert!(stream.next().now_or_never().is_none());
    }

    #[test]
    fn a_tool_input_streams_in_pieces_that_concatenate_to_its_json() {
        let input = serde_json::json!({"path": "a/b"});
        let step = Step::tool_use("t1", "read", input.clone()).streamed(NonZeroUsize::new(4));
        let provider = ScriptedProvider::new([step]);
        let events =
            futures::executor::block_on(provider.complete(request("a")).collect::<Vec<_>>());
        let pieces: Vec<String> = events
            .iter()
            .filter_map(|e| match e {
                ProviderEvent::Delta(Delta::ToolInput { tool_use, json, .. }) => {
                    assert_eq!(tool_use, "t1");
                    Some(json.clone())
                }
                _ => None,
            })
            .collect();
        assert_eq!(pieces, ["{\"pa", "th\":", "\"a/b", "\"}"]);
        assert_eq!(pieces.concat(), input.to_string());
    }

    #[test]
    fn a_reply_setter_on_an_error_step_panics() {
        let setters: [fn(Step) -> Step; 5] = [
            |step| step.stall_after(1),
            |step| step.text_before("x"),
            |step| step.streamed(None),
            |step| step.usage(Usage::default()),
            |step| step.stop(StopReason::EndTurn),
        ];
        for set in setters {
            assert!(std::panic::catch_unwind(|| set(Step::error("e"))).is_err());
        }
    }

    #[test]
    #[should_panic(expected = "duplicate script key \"a\"")]
    fn a_keyed_provider_refuses_a_repeated_key() {
        ScriptedProvider::keyed(|_| String::new(), [("a", vec![]), ("a", vec![Step::text("a")])]);
    }

    #[test]
    fn an_exhausted_single_script_does_not_name_a_key() {
        let provider = ScriptedProvider::new([]);
        assert!(reply(&provider, "x").unwrap_err().ends_with("script exhausted"));
    }

    #[test]
    fn memory_journal_refuses_events_that_are_not_durable_or_belong_to_no_agent() {
        let journal = MemoryJournal::new();
        let agent = AgentId::new();
        let finished = Arc::new(Event::from(harness_core::event::AgentFinished {
            agent,
            message: None,
            error: None,
            cancel_cause: None,
        }));
        let delta = Arc::new(Event::from(harness_core::event::TextDelta {
            agent,
            call: 1,
            text: "hi".into(),
        }));
        let err =
            futures::executor::block_on(journal.append(&[finished.clone(), delta])).unwrap_err();
        assert!(matches!(&err, Error::Journal(m) if m.contains("not durable")), "got: {err:?}");
        let orphan: Event = serde_json::from_value(serde_json::json!({"event": "gone"})).unwrap();
        let err =
            futures::executor::block_on(journal.append(&[finished.clone(), Arc::new(orphan)]))
                .unwrap_err();
        assert!(matches!(&err, Error::Journal(m) if m.contains("no agent")), "got: {err:?}");
        assert!(journal.records().is_empty());
        futures::executor::block_on(journal.append(&[finished])).unwrap();
        assert_eq!(journal.records().len(), 1);
    }

    #[test]
    fn tool_pairing() {
        let user = Arc::new(Message::user("go"));
        let done = Arc::new(Message::assistant("done"));
        let ok = [user.clone(), uses(&["a", "b"]), results(&["b", "a"]), done.clone()];
        assert!(check_tool_pairing(&ok).is_ok());

        for bad in [
            vec![user.clone(), uses(&["a", "b"]), results(&["a"])],
            vec![user.clone(), uses(&["a"]), done.clone()],
            vec![user.clone(), uses(&["a"]), uses(&["b"]), results(&["a", "b"])],
            vec![user.clone(), results(&["a"])],
            vec![user.clone(), uses(&["a"]), results(&["a", "a"])],
            vec![user, uses(&["a", "a"]), results(&["a"])],
        ] {
            assert!(check_tool_pairing(&bad).is_err(), "{:?}", check_tool_pairing(&bad));
        }
    }
}
