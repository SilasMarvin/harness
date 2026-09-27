//! Test support for code built on harness-core.
//!
//! - [`ScriptedProvider`]: replays scripted model responses and records every request it receives.
//! - [`EchoTool`]: a tool with a required-field schema that echoes its input.
//! - [`MemoryJournal`]: an in-memory journal that can be told to fail.
//! - [`check_tool_pairing`]: checks that a history is valid provider input with respect to tools.
//! - [`drain_bus`]: collects broadcast events until a number of agents have finished.
//! - [`Network`]: routers for simulated processes, serializing every signal that crosses them, and
//!   optionally holding each one in flight until the test releases it.
//! - [`settle`] and [`advance`]: drive a current-thread runtime with a paused clock step by step.
//! - [`serve_once`]: a one-request HTTP server that captures the request, for exercising providers.

use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use futures::stream::BoxStream;
use harness_core::AgentFinished;
use harness_core::AgentId;
use harness_core::Block;
use harness_core::Content;
use harness_core::Cx;
use harness_core::Delta;
use harness_core::Endpoint;
use harness_core::Error;
use harness_core::Event;
use harness_core::Journal;
use harness_core::LocalRouter;
use harness_core::Message;
use harness_core::Provider;
use harness_core::ProviderError;
use harness_core::ProviderErrorKind;
use harness_core::ProviderEvent;
use harness_core::Record;
use harness_core::Request;
use harness_core::Router;
use harness_core::Signal;
use harness_core::StopReason;
use harness_core::Text;
use harness_core::Tool;
use harness_core::ToolResult;
use harness_core::ToolUse;
use harness_core::Usage;
use serde_json::Value;
use serde_json::json;
use tokio::sync::broadcast;
use uuid::Uuid;

/// One scripted model response.
///
/// A reply with tool calls stops with [`StopReason::ToolUse`]; any other reply stops with
/// [`StopReason::EndTurn`]. [`Step::stop`] overrides either.
#[derive(Clone, Debug)]
pub struct Step {
    kind: StepKind,
}

#[derive(Clone, Debug)]
enum StepKind {
    Reply {
        text: Option<String>,
        streamed: bool,
        tool_uses: Vec<ToolUse>,
        usage: Usage,
        stop: Option<StopReason>,
    },
    Error(ProviderError),
}

impl Step {
    pub fn text(text: impl Into<String>) -> Self {
        Self::reply(Some(text.into()), Vec::new())
    }

    pub fn tool_call(id: impl Into<String>, name: impl Into<String>, input: Value) -> Self {
        Self::reply(None, vec![ToolUse { id: id.into(), name: name.into(), input }])
    }

    pub fn tool_calls<I, S, N>(calls: I) -> Self
    where
        I: IntoIterator<Item = (S, N, Value)>,
        S: Into<String>,
        N: Into<String>,
    {
        let tool_uses = calls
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
        Self { kind: StepKind::Error(error) }
    }

    /// Put a text block before this reply's tool calls. No effect on an error step.
    pub fn with_text(mut self, text: impl Into<String>) -> Self {
        if let StepKind::Reply { text: t, .. } = &mut self.kind {
            *t = Some(text.into());
        }
        self
    }

    /// Stream this reply's text as one delta per character before the final content.
    pub fn streamed(mut self) -> Self {
        if let StepKind::Reply { streamed, .. } = &mut self.kind {
            *streamed = true;
        }
        self
    }

    pub fn usage(mut self, usage: Usage) -> Self {
        if let StepKind::Reply { usage: u, .. } = &mut self.kind {
            *u = usage;
        }
        self
    }

    /// Stop with `reason` instead of the one implied by the reply's tool calls. No effect on an
    /// error step.
    pub fn stop(mut self, reason: StopReason) -> Self {
        if let StepKind::Reply { stop, .. } = &mut self.kind {
            *stop = Some(reason);
        }
        self
    }

    fn reply(text: Option<String>, tool_uses: Vec<ToolUse>) -> Self {
        Self {
            kind: StepKind::Reply {
                text,
                streamed: false,
                tool_uses,
                usage: Usage::default(),
                stop: None,
            },
        }
    }

    fn into_events(self) -> Vec<ProviderEvent> {
        let (text, streamed, tool_uses, usage, stop) = match self.kind {
            StepKind::Error(error) => return vec![ProviderEvent::Error(error)],
            StepKind::Reply { text, streamed, tool_uses, usage, stop } => {
                (text, streamed, tool_uses, usage, stop)
            }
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
        content.extend(tool_uses.into_iter().map(|t| Box::new(t) as _));
        events.push(ProviderEvent::Done { content, stop, usage });
        events
    }
}

/// A [`Provider`] that answers each `complete` call with the next scripted [`Step`]. Once the
/// script is exhausted, every call yields a "script exhausted" error.
pub struct ScriptedProvider {
    steps: Mutex<VecDeque<Step>>,
    requests: Mutex<Vec<Request>>,
}

impl ScriptedProvider {
    pub fn new(steps: impl IntoIterator<Item = Step>) -> Arc<Self> {
        Arc::new(Self {
            steps: Mutex::new(steps.into_iter().collect()),
            requests: Mutex::new(Vec::new()),
        })
    }

    pub fn builder() -> ScriptBuilder {
        ScriptBuilder::default()
    }

    /// Number of `complete` calls so far, including ones past the end of the script.
    pub fn calls(&self) -> usize {
        self.requests.lock().unwrap().len()
    }

    /// Every request received, in call order.
    pub fn requests(&self) -> Vec<Request> {
        self.requests.lock().unwrap().clone()
    }
}

impl Provider for ScriptedProvider {
    fn complete(&self, request: Request) -> BoxStream<'static, ProviderEvent> {
        self.requests.lock().unwrap().push(request);
        let events = match self.steps.lock().unwrap().pop_front() {
            Some(step) => step.into_events(),
            None => vec![ProviderEvent::Error(ProviderError::new(
                ProviderErrorKind::Other,
                "script exhausted",
            ))],
        };
        futures::stream::iter(events).boxed()
    }
}

#[derive(Default)]
pub struct ScriptBuilder {
    steps: Vec<Step>,
}

impl ScriptBuilder {
    pub fn text(self, text: impl Into<String>) -> Self {
        self.step(Step::text(text))
    }

    pub fn tool_call(self, id: impl Into<String>, name: impl Into<String>, input: Value) -> Self {
        self.step(Step::tool_call(id, name, input))
    }

    pub fn error(self, message: impl Into<String>) -> Self {
        self.step(Step::error(message))
    }

    pub fn step(mut self, step: Step) -> Self {
        self.steps.push(step);
        self
    }

    pub fn build(self) -> Arc<ScriptedProvider> {
        ScriptedProvider::new(self.steps)
    }
}

/// Tool named `echo` whose schema requires a string `text`. Returns `echoed: {text}`.
pub struct EchoTool;

impl EchoTool {
    pub fn schema() -> Value {
        json!({
            "type": "object",
            "properties": {"text": {"type": "string"}},
            "required": ["text"]
        })
    }
}

#[async_trait]
impl Tool for EchoTool {
    fn name(&self) -> &str {
        "echo"
    }

    fn description(&self) -> &str {
        "Echo the given text back."
    }

    fn schema(&self) -> Value {
        Self::schema()
    }

    async fn call(&self, input: Value, _cx: Cx) -> harness_core::Result<Content> {
        let text = input.get("text").and_then(|v| v.as_str()).unwrap_or("");
        Ok(vec![Box::new(Text { text: format!("echoed: {text}") })])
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
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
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
    pub fn events_of(&self, agent: AgentId) -> Vec<Arc<dyn Event>> {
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
    async fn append(&self, events: &[Arc<dyn Event>]) -> harness_core::Result<()> {
        if let Some(remaining) = self.remaining_appends.lock().unwrap().as_mut() {
            if *remaining == 0 {
                return Err(Error::Journal("MemoryJournal: injected failure".into()));
            }
            *remaining -= 1;
        }
        let mut records = self.records.lock().unwrap();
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

/// Concatenated text of every `Text` block in `content`.
pub fn text_of(content: &[Box<dyn Block>]) -> String {
    content
        .iter()
        .filter_map(|b| b.as_any().downcast_ref::<Text>())
        .map(|t| t.text.as_str())
        .collect()
}

/// Collect events from `rx` until `finished` `AgentFinished` events have been seen. Lagged
/// receivers skip the missed events and keep draining. Panics after `timeout`.
pub async fn drain_bus(
    mut rx: broadcast::Receiver<Arc<dyn Event>>,
    finished: usize,
    timeout: Duration,
) -> Vec<Arc<dyn Event>> {
    let drain = async {
        let mut out = Vec::new();
        let mut seen = 0;
        while seen < finished {
            match rx.recv().await {
                Ok(ev) => {
                    if ev.as_any().downcast_ref::<AgentFinished>().is_some() {
                        seen += 1;
                    }
                    out.push(ev);
                }
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
        out
    };
    tokio::time::timeout(timeout, drain).await.unwrap_or_else(|_| {
        panic!("drain_bus: timed out after {timeout:?} waiting for {finished} AgentFinished")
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

/// Simulated processes for exercising distribution in one test binary.
///
/// Each [`node`](Network::node) is a [`Router`] for one simulated process: install one per
/// [`Harness`](harness_core::Harness). The network keeps a directory of which node holds each
/// agent id, so an id is registered at most once across all nodes. A signal for an agent on the
/// same node is delivered directly; a signal for an agent on another node is serialized to JSON
/// and deserialized on the receiving side, as a real transport would.
///
/// A [`partition`](Network::partition)ed node is cut off: delivery between it and any other node
/// fails with [`Error::Unreachable`] until it is [`heal`](Network::heal)ed. Delivery within the
/// node is unaffected.
///
/// A network made with [`new`](Network::new) delivers each frame between nodes as it is sent. One
/// made with [`queued`](Network::queued) holds every such frame in flight until the test
/// [`release`](Network::release)s or [drops](Network::drop_frame) it, so a test can delay, reorder
/// and lose messages.
#[derive(Default)]
pub struct Network {
    nodes: Mutex<Vec<Arc<LocalRouter>>>,
    /// The address of each node's router, by node index, to find a node from its router.
    routers: Mutex<Vec<usize>>,
    partitioned: Mutex<HashSet<usize>>,
    owners: Mutex<HashMap<AgentId, usize>>,
    frames: Mutex<Vec<String>>,
    /// Frames sent between nodes and not yet released or dropped, in the order they were sent.
    /// `None` when frames are delivered as they are sent.
    in_flight: Option<Mutex<Vec<InFlight>>>,
}

/// A frame held by a [`Network::queued`] network.
struct InFlight {
    info: FrameInfo,
    frame: String,
}

/// A frame in flight on a [`Network::queued`] network, as [`Network::in_flight`] lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FrameInfo {
    /// Its position among the frames in flight: what [`Network::release`] and
    /// [`Network::drop_frame`] take.
    pub index: usize,
    /// How many frames were sent between nodes before this one. Unlike `index`, it does not
    /// change while the frame is in flight.
    pub id: usize,
    /// The sending node, by the order nodes were made with [`Network::node`].
    pub from: usize,
    /// The node that held the recipient when the frame was sent.
    pub to: usize,
    /// The recipient.
    pub agent: AgentId,
    /// What the frame carries.
    pub kind: FrameKind,
    /// The serialized type tag of the delivery's first content block; `None` for an interrupt or
    /// empty content.
    pub block: Option<&'static str>,
    /// The correlation that pairs a request with its reply.
    pub correlation: Option<Uuid>,
}

/// What a frame carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FrameKind {
    /// A delivery that asks for a reply, from [`Cx::request`](harness_core::Cx::request).
    Request,
    /// The answer to a request, from [`Cx::reply`](harness_core::Cx::reply).
    Reply,
    /// A delivery that is neither.
    Plain,
    /// [`Signal::Interrupt`].
    Interrupt,
}

impl Network {
    /// A network that delivers each frame between nodes as it is sent.
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// A network that holds every frame between nodes in flight until the test releases or drops
    /// it, for tests that control message order and loss.
    ///
    /// A send between nodes serializes the signal, appends it to the network-wide list of frames
    /// in flight and succeeds; nothing reaches the recipient until [`release`](Self::release). A
    /// send from or to a partitioned node still fails at once with [`Error::Unreachable`], and a
    /// send within a node is still delivered at once. Frames already in flight when a node is
    /// partitioned stay in flight; releasing one while its sender's or recipient's node is
    /// partitioned drops it.
    pub fn queued() -> Arc<Self> {
        Arc::new(Self { in_flight: Some(Mutex::new(Vec::new())), ..Self::default() })
    }

    /// A router for a new simulated process on this network.
    pub fn node(self: &Arc<Self>) -> Arc<dyn Router> {
        let mut nodes = self.nodes.lock().unwrap();
        nodes.push(Arc::new(LocalRouter::new()));
        let router: Arc<dyn Router> =
            Arc::new(NodeRouter { network: self.clone(), index: nodes.len() - 1 });
        self.routers.lock().unwrap().push(router_address(&router));
        router
    }

    /// The index of `node`, a router from [`node`](Self::node): the number of nodes made before
    /// it. [`FrameInfo`] names nodes by index.
    pub fn index_of(&self, node: &Arc<dyn Router>) -> usize {
        let address = router_address(node);
        self.routers
            .lock()
            .unwrap()
            .iter()
            .position(|a| *a == address)
            .expect("the router is a node of this network")
    }

    /// Cut `node`, a router from [`node`](Self::node), off from every other node.
    pub fn partition(&self, node: &Arc<dyn Router>) {
        let index = self.index_of(node);
        self.partitioned.lock().unwrap().insert(index);
    }

    /// Reconnect `node` after a [`partition`](Self::partition).
    pub fn heal(&self, node: &Arc<dyn Router>) {
        let index = self.index_of(node);
        self.partitioned.lock().unwrap().remove(&index);
    }

    /// Every signal sent between nodes, as the JSON that crossed, including frames still in
    /// flight or dropped.
    pub fn frames(&self) -> Vec<String> {
        self.frames.lock().unwrap().clone()
    }

    /// The frames in flight, oldest first. Always empty on a network that is not
    /// [`queued`](Self::queued).
    pub fn in_flight(&self) -> Vec<FrameInfo> {
        let Some(in_flight) = &self.in_flight else { return Vec::new() };
        in_flight.lock().unwrap().iter().map(|f| f.info.clone()).collect()
    }

    /// Deliver the frame at `index` in [`in_flight`](Self::in_flight) to whichever node holds its
    /// recipient now. The frame is dropped instead, as a real network drops a frame its sender
    /// was already told was sent, if its sender's or recipient's node is partitioned
    /// ([`Error::Unreachable`]), the recipient is gone ([`Error::UnknownAgent`]), or the
    /// recipient's inbox refuses it ([`Error::Closed`]).
    ///
    /// Panics if `index` is out of range or the network is not [`queued`](Self::queued).
    pub async fn release(&self, index: usize) -> Result<(), Error> {
        let InFlight { info, frame } = self.take(index);
        let owner = self.owners.lock().unwrap().get(&info.agent).copied();
        let owner = owner.ok_or(Error::UnknownAgent(info.agent))?;
        let cut = {
            let partitioned = self.partitioned.lock().unwrap();
            partitioned.contains(&info.from) || partitioned.contains(&owner)
        };
        if cut {
            return Err(Error::Unreachable(info.agent));
        }
        let signal: Signal = serde_json::from_str(&frame)?;
        let local = self.nodes.lock().unwrap()[owner].clone();
        local.deliver(info.agent, signal).await
    }

    /// Release every frame in flight, oldest first, and return each release's result in that
    /// order.
    pub async fn release_all(&self) -> Vec<Result<(), Error>> {
        let mut results = Vec::new();
        for _ in 0..self.in_flight().len() {
            results.push(self.release(0).await);
        }
        results
    }

    /// Drop the frame at `index` in [`in_flight`](Self::in_flight) without delivering it, and
    /// return it.
    ///
    /// Panics if `index` is out of range or the network is not [`queued`](Self::queued).
    pub fn drop_frame(&self, index: usize) -> FrameInfo {
        self.take(index).info
    }

    fn take(&self, index: usize) -> InFlight {
        let in_flight = self.in_flight.as_ref().expect("the network is queued");
        let mut in_flight = in_flight.lock().unwrap();
        let taken = in_flight.remove(index);
        for (i, frame) in in_flight.iter_mut().enumerate().skip(index) {
            frame.info.index = i;
        }
        taken
    }
}

fn router_address(router: &Arc<dyn Router>) -> usize {
    Arc::as_ptr(router) as *const () as usize
}

struct NodeRouter {
    network: Arc<Network>,
    index: usize,
}

impl NodeRouter {
    fn local(&self, index: usize) -> Arc<LocalRouter> {
        self.network.nodes.lock().unwrap()[index].clone()
    }

    fn hold(
        &self,
        in_flight: &Mutex<Vec<InFlight>>,
        id: usize,
        to: (usize, AgentId),
        signal: &Signal,
        frame: String,
    ) {
        let (kind, block, correlation) = match signal {
            Signal::Interrupt => (FrameKind::Interrupt, None, None),
            Signal::Deliver(d) => {
                let kind = match (d.reply_to(), d.correlation()) {
                    (Some(_), _) => FrameKind::Request,
                    (None, Some(_)) => FrameKind::Reply,
                    (None, None) => FrameKind::Plain,
                };
                let block = d.content().first().map(|b| harness_core::block_type(&**b));
                (kind, block, d.correlation())
            }
        };
        let mut in_flight = in_flight.lock().unwrap();
        let info = FrameInfo {
            index: in_flight.len(),
            id,
            from: self.index,
            to: to.0,
            agent: to.1,
            kind,
            block,
            correlation,
        };
        in_flight.push(InFlight { info, frame });
    }
}

#[async_trait]
impl Router for NodeRouter {
    fn register(&self, id: AgentId, endpoint: Endpoint) -> Result<(), Error> {
        let mut owners = self.network.owners.lock().unwrap();
        if owners.contains_key(&id) {
            return Err(Error::DuplicateAgent(id));
        }
        self.local(self.index).register(id, endpoint)?;
        owners.insert(id, self.index);
        Ok(())
    }

    fn unregister(&self, id: AgentId) {
        let mut owners = self.network.owners.lock().unwrap();
        if owners.get(&id) == Some(&self.index) {
            owners.remove(&id);
            self.local(self.index).unregister(id);
        }
    }

    async fn deliver(&self, to: AgentId, signal: Signal) -> Result<(), Error> {
        let network = &self.network;
        let owner = network.owners.lock().unwrap().get(&to).copied();
        let owner = owner.ok_or(Error::UnknownAgent(to))?;
        if owner == self.index {
            return self.local(owner).deliver(to, signal).await;
        }
        let cut = {
            let partitioned = network.partitioned.lock().unwrap();
            partitioned.contains(&self.index) || partitioned.contains(&owner)
        };
        if cut {
            return Err(Error::Unreachable(to));
        }
        let frame = serde_json::to_string(&signal)?;
        let id = {
            let mut frames = network.frames.lock().unwrap();
            frames.push(frame.clone());
            frames.len() - 1
        };
        if let Some(in_flight) = &network.in_flight {
            self.hold(in_flight, id, (owner, to), &signal, frame);
            return Ok(());
        }
        let signal: Signal = serde_json::from_str(&frame)?;
        self.local(owner).deliver(to, signal).await
    }
}

/// How many times [`settle`] yields.
const SETTLE_YIELDS: usize = 256;

/// Let every task that can run do so, without moving virtual time.
///
/// For a test on a current-thread runtime with a paused clock (`#[tokio::test(start_paused =
/// true)]`, or a runtime built with `start_paused(true)`). Each yield lets the scheduler run every
/// ready task, and the tasks those wake, before the test's own task runs again. Work waiting on a
/// timer stays pending until [`advance`].
///
/// With a paused clock, virtual time moves only when the test's task awaits something other than
/// a yield while no task can run: the runtime then jumps the clock to the next timer. A test that
/// holds frames on a [`Network::queued`] network must therefore never await a future that needs
/// those frames, such as a request or a remote spawn, or the clock jumps to that request's
/// timeout. Spawn such a future as a task instead, drive the world with `settle`,
/// [`Network::release`] and [`advance`], and await the task's `JoinHandle` once it
/// `is_finished`.
pub async fn settle() {
    for _ in 0..SETTLE_YIELDS {
        tokio::task::yield_now().await;
    }
}

/// Move virtual time forward by `duration`, then [`settle`]. Each timer due meanwhile fires at its
/// own instant, and the tasks it wakes run before time moves on. For the same runtimes as
/// [`settle`].
pub async fn advance(duration: Duration) {
    tokio::time::sleep(duration).await;
    settle().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn uses(ids: &[&str]) -> Arc<Message> {
        let content = ids
            .iter()
            .map(|id| {
                Box::new(ToolUse { id: (*id).into(), name: "t".into(), input: json!({}) }) as _
            })
            .collect();
        Arc::new(Message { role: harness_core::Role::Assistant, content })
    }

    fn results(ids: &[&str]) -> Arc<Message> {
        let content = ids
            .iter()
            .map(|id| {
                Box::new(ToolResult { id: (*id).into(), content: Vec::new(), is_error: false }) as _
            })
            .collect();
        Arc::new(Message::tool_results(content))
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
