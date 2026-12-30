//! A driver with the state in one mutex. It steps the kernel and carries out the effects under the
//! lock, so their order is the kernel's. Nothing it does there waits or steps the same kernel.

use std::collections::HashMap;
use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use harness_kernel::*;
use tokio::select;
use tokio::sync::mpsc;
use tokio::sync::watch;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

/// Longer than any wait that ends. Paused time passes it at once.
const DAY: Duration = Duration::from_secs(24 * 3600);

pub type Work<T> = Pin<Box<dyn Future<Output = T> + Send>>;
/// What a tool does.
pub type Tool = Arc<dyn Fn(Cx, CallId) -> Work<String> + Send + Sync>;

/// A journaled entry and its text.
pub type Line = (Entry, String);

/// The journal of one agent. It outlives the agent.
#[derive(Clone)]
pub struct Journal {
    pub lines: Arc<Mutex<Vec<Line>>>,
    pub delay: Duration,
    /// The append, by its number, that fails.
    pub fail: Option<usize>,
}

impl Journal {
    pub fn new(delay: Duration) -> Self {
        Journal { lines: Arc::default(), delay, fail: None }
    }

    /// Append all of `lines`, or none if the journal does not have the length `claimed`.
    fn append(&self, new: Vec<Line>, claimed: Option<usize>) -> Written {
        let mut lines = self.lines.lock().unwrap();
        if claimed.is_some_and(|length| length != lines.len()) {
            return Written::Refused;
        }
        lines.extend(new);
        Written::Durable
    }

    pub fn entries(&self) -> Vec<Entry> {
        self.lines.lock().unwrap().iter().map(|l| l.0.clone()).collect()
    }

    pub fn texts(&self) -> Vec<String> {
        self.lines.lock().unwrap().iter().map(|l| l.1.clone()).filter(|t| !t.is_empty()).collect()
    }
}

/// What reaches the future that waits for a ticket.
enum Told {
    Run(CancellationToken),
    Reply(Reply),
}

struct Inner {
    state: State,
    ticket: Ticket,
    waiting: HashMap<Ticket, mpsc::UnboundedSender<Told>>,
    chains: HashMap<Ticket, CancellationToken>,
    calls: HashMap<(Ticket, CallId), CancellationToken>,
    tools: Tool,
    writer: mpsc::UnboundedSender<Vec<Line>>,
    /// Texts the journal is owed, by where the kernel says they come from.
    given: HashMap<Ticket, VecDeque<String>>,
    cut: HashMap<Ticket, String>,
    returned: HashMap<(Ticket, CallId), String>,
    /// The deliveries queued, and the number of the latest.
    inbox: HashMap<DeliveryId, String>,
    queued: DeliveryId,
    children: Vec<Agent>,
}

#[derive(Clone)]
pub struct Agent {
    inner: Arc<Mutex<Inner>>,
    over: watch::Receiver<bool>,
    ends: Arc<watch::Sender<bool>>,
}

/// A text and its shape.
#[derive(Clone)]
pub struct Said(pub Message, pub String);

pub fn said(role: Role, uses: &[CallId], text: &str) -> Said {
    Said(Message { role, uses: uses.to_vec(), results: vec![] }, text.into())
}

/// How an operation ended, if not well.
pub type Done<T> = Result<T, Error>;

impl Agent {
    /// Start an agent and run `policy` on it. `journal` is empty, or what an earlier run left.
    pub async fn start<F>(
        journal: Journal,
        keep_parked: bool,
        tools: Tool,
        seed: Vec<Said>,
        policy: impl FnOnce(Session) -> F,
    ) -> Done<Agent>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let (writer, writes) = mpsc::unbounded_channel();
        let (ends, over) = watch::channel(false);
        let inner = Inner {
            state: State::new(keep_parked),
            ticket: 0,
            waiting: HashMap::new(),
            chains: HashMap::new(),
            calls: HashMap::new(),
            tools,
            writer,
            given: HashMap::new(),
            cut: HashMap::new(),
            returned: HashMap::new(),
            inbox: HashMap::new(),
            queued: 0,
            children: vec![],
        };
        let agent = Agent { inner: Arc::new(Mutex::new(inner)), over, ends: Arc::new(ends) };
        let read = journal.entries();
        tokio::spawn(agent.clone().write(journal.clone(), read.len(), writes));
        let (shapes, texts) = split(seed);
        let start = agent.ask(texts, |op| {
            if read.is_empty() {
                Input::Spawn { op, seed: shapes }
            } else {
                Input::Resume { op, journal: read, seed: shapes }
            }
        });
        start.reply().await?;
        let run = policy(Session { agent: agent.clone() });
        let returned = agent.clone();
        tokio::spawn(async move {
            // A policy that panics has returned, too.
            let _ = tokio::spawn(run).await;
            returned.input(Input::Returned);
        });
        Ok(agent)
    }

    /// The one writer. Appends are made in the order the kernel asks for them.
    /// The first, a spawn, claims a journal of `read` entries.
    async fn write(
        self,
        journal: Journal,
        read: usize,
        mut writes: mpsc::UnboundedReceiver<Vec<Line>>,
    ) {
        let mut at = 0;
        while let Some(lines) = writes.recv().await {
            tokio::time::sleep(journal.delay).await;
            let written = if journal.fail == Some(at) {
                Written::Failed
            } else {
                journal.append(lines, (at == 0).then_some(read))
            };
            at += 1;
            self.input(Input::Written(written));
        }
    }

    fn input(&self, input: Input) {
        self.inner.lock().unwrap().input(self, input);
    }

    /// Make a request, which brings `texts`.
    fn ask(&self, texts: Vec<String>, input: impl FnOnce(Ticket) -> Input) -> Waiting {
        let mut inner = self.inner.lock().unwrap();
        inner.ticket += 1;
        let op = inner.ticket;
        let (told, rx) = mpsc::unbounded_channel();
        inner.waiting.insert(op, told);
        inner.given.insert(op, texts.into());
        inner.input(self, input(op));
        Waiting { agent: self.clone(), op, rx, done: false }
    }

    pub fn send(&self, text: &str) -> Option<DeliveryId> {
        let mut inner = self.inner.lock().unwrap();
        let before = inner.queued;
        inner.input(self, Input::Deliver);
        let queued = inner.queued;
        (queued > before).then(|| {
            inner.inbox.insert(queued, text.into());
            queued
        })
    }

    pub fn close_inbox(&self) {
        self.input(Input::CloseInbox);
    }

    pub fn stop(&self, cause: Cause) {
        self.input(Input::Stop(cause));
    }

    /// Interrupt the work, or that of a delivery. The reply says what came of it.
    pub fn interrupt(&self, delivery: Option<DeliveryId>, note: Option<&str>) -> Waiting {
        let shape = note.map(|_| Message { role: Role::User, uses: vec![], results: vec![] });
        let texts = note.iter().map(|n| n.to_string()).collect();
        self.ask(texts, |op| match delivery {
            Some(delivery) => Input::InterruptDelivery { op, delivery, note: shape },
            None => Input::Interrupt { op, note: shape },
        })
    }

    pub async fn join(&self) {
        let mut over = self.over.clone();
        timeout(DAY, over.wait_for(|over| *over)).await.expect("never over").unwrap();
    }

    pub fn is_waiting(&self) -> bool {
        self.inner.lock().unwrap().state.is_waiting()
    }

    /// Stop `child` with this agent, and wait for it before this agent finishes.
    pub fn adopt(&self, child: Agent) {
        self.inner.lock().unwrap().children.push(child);
    }
}

fn split(said: Vec<Said>) -> (Vec<Message>, Vec<String>) {
    said.into_iter().map(|s| (s.0, s.1)).unzip()
}

impl Inner {
    fn input(&mut self, agent: &Agent, input: Input) {
        for effect in step(&mut self.state, input) {
            self.perform(agent, effect);
        }
    }

    /// Answer the kernel from a task of its own, once the lock is free.
    fn answer(agent: &Agent, answer: impl Future<Output = Input> + Send + 'static) {
        let agent = agent.clone();
        tokio::spawn(async move {
            let input = answer.await;
            agent.input(input);
        });
    }

    fn perform(&mut self, agent: &Agent, effect: Effect) {
        match effect {
            Effect::Write(items) => {
                let lines = items.into_iter().map(|item| self.line(item)).collect();
                self.writer.send(lines).unwrap();
            }
            Effect::Reply { op, reply } => {
                self.chains.remove(&op);
                self.waiting.remove(&op).unwrap().send(Told::Reply(reply)).ok();
            }
            Effect::Refused(error) => assert_eq!(error, Error::Closed),
            Effect::Queued(delivery) => self.queued = delivery,
            Effect::StopRecovery => {}
            Effect::Recover(call) => {
                Self::answer(agent, async move { Input::Recovered(call) });
            }
            Effect::Run(op) => {
                let token = CancellationToken::new();
                self.chains.insert(op, token.clone());
                self.waiting[&op].send(Told::Run(token)).ok();
            }
            Effect::Abort { op, .. } => self.chains[&op].cancel(),
            Effect::StartCall { dispatch, call } => {
                let token = CancellationToken::new();
                self.calls.insert((dispatch, call), token.clone());
                let cx = Cx { agent: agent.clone(), dispatch, call };
                let work = (self.tools)(cx, call);
                let agent = agent.clone();
                tokio::spawn(async move {
                    let text = select! {
                        biased;
                        () = token.cancelled() => None,
                        text = work => Some(text),
                    };
                    let mut inner = agent.inner.lock().unwrap();
                    let end = if text.is_some() { CallEnd::Returned } else { CallEnd::Stopped };
                    inner.returned.insert((dispatch, call), text.unwrap_or_default());
                    inner.input(&agent, Input::CallEnded { dispatch, call, end });
                });
            }
            Effect::AbortCall { dispatch, call, .. } => self.calls[&(dispatch, call)].cancel(),
            Effect::Stopped(cause) => {
                for child in &self.children {
                    child.stop(cause);
                }
            }
            Effect::CloseChildren(cause) => {
                self.inbox.clear();
                let children = std::mem::take(&mut self.children);
                for child in &children {
                    child.stop(cause);
                }
                Self::answer(agent, async move {
                    for child in children {
                        child.join().await;
                    }
                    Input::ChildrenClosed
                });
            }
            Effect::Over { .. } => {
                agent.ends.send_replace(true);
            }
        }
    }

    /// An item with its text.
    fn line(&mut self, item: Item) -> Line {
        let text = match (&item.entry, item.source) {
            (Entry::Interrupted { .. }, _) => "interrupted".into(),
            (Entry::Checkpoint(checkpoint), Source::Given(op)) => {
                let given = self.given.get_mut(&op).unwrap();
                given.drain(..checkpoint.messages.len()).collect::<Vec<_>>().join("+")
            }
            (_, Source::Given(op) | Source::Interrupt(op)) => {
                self.given.get_mut(&op).unwrap().pop_front().unwrap()
            }
            (_, Source::Cut(op)) => self.cut.remove(&op).unwrap(),
            (_, Source::Returned { dispatch, call }) => {
                self.returned.remove(&(dispatch, call)).unwrap()
            }
            (_, Source::Recovered | Source::Unknown) => "unknown outcome".into(),
            (_, Source::Cancelled) => "cancelled".into(),
            (Entry::Finished { cause }, Source::Agent) => format!("finished {cause:?}"),
            (_, Source::Agent) => String::new(),
        };
        (item.entry, text)
    }
}

/// Waits for the reply to a ticket. Dropped before that, it tells the kernel.
pub struct Waiting {
    agent: Agent,
    op: Ticket,
    rx: mpsc::UnboundedReceiver<Told>,
    done: bool,
}

impl Waiting {
    async fn next(&mut self) -> Told {
        let told = timeout(DAY, self.rx.recv()).await.expect("never answered").unwrap();
        self.done = matches!(told, Told::Reply(_));
        told
    }

    pub async fn reply(mut self) -> Reply {
        loop {
            if let Told::Reply(reply) = self.next().await {
                return reply;
            }
        }
    }

    /// Run `chain` when the kernel says so, and tell it how it ended.
    async fn run<T>(
        mut self,
        chain: impl Future<Output = T>,
        end: impl FnOnce(&mut Inner, Ticket, Option<T>) -> Input,
    ) -> Reply {
        match self.next().await {
            Told::Reply(reply) => reply,
            Told::Run(token) => {
                let ended = select! {
                    biased;
                    () = token.cancelled() => None,
                    ended = chain => Some(ended),
                };
                {
                    let mut inner = self.agent.inner.lock().unwrap();
                    let input = end(&mut inner, self.op, ended);
                    inner.input(&self.agent, input);
                }
                self.reply().await
            }
        }
    }
}

impl Drop for Waiting {
    fn drop(&mut self) {
        if !self.done {
            self.agent.input(Input::Drop(self.op));
        }
    }
}

/// What a policy works with.
pub struct Session {
    pub agent: Agent,
}

impl Session {
    fn begin(&self, texts: Vec<String>, request: Request) -> Waiting {
        self.agent.ask(texts, |op| Input::Begin { op, request })
    }

    pub async fn push(&mut self, said: Vec<Said>) -> Done<()> {
        let (shapes, texts) = split(said);
        self.begin(texts, Request::Push(shapes)).reply().await.map(drop)
    }

    pub async fn checkpoint(&mut self, said: Vec<Said>) -> Done<()> {
        let (shapes, texts) = split(said);
        self.begin(texts, Request::Checkpoint(shapes)).reply().await.map(drop)
    }

    pub async fn context(&mut self, chain: impl Future<Output = Vec<Said>>) -> Done<()> {
        let end = |inner: &mut Inner, op, ended: Option<Vec<Said>>| {
            let end = match ended {
                None => ContextEnd::Failed,
                Some(said) => {
                    let (shapes, texts) = split(said);
                    inner.given.insert(op, texts.into());
                    ContextEnd::Replace(shapes)
                }
            };
            Input::ContextEnded { op, end }
        };
        self.begin(vec![], Request::Context).run(chain, end).await.map(drop)
    }

    /// `streamed` is the text the model has sent, should it be cut off.
    pub async fn call(&mut self, streamed: &str, model: impl Future<Output = Said>) -> Done<()> {
        self.model(Request::Call, streamed, model).await
    }

    pub async fn step(
        &mut self,
        streamed: &str,
        model: impl Future<Output = Said>,
        max: usize,
    ) -> Done<()> {
        self.model(Request::Step, streamed, model).await?;
        // Without an await in between, a drop cannot leave the policy at work.
        self.dispatch(max).await
    }

    pub async fn sample(&self, model: impl Future<Output = Said>) -> Done<()> {
        self.model(Request::Sample, "", model).await
    }

    async fn model(
        &self,
        request: Request,
        streamed: &str,
        model: impl Future<Output = Said>,
    ) -> Done<()> {
        let end = |inner: &mut Inner, op, ended: Option<Said>| {
            inner.cut.insert(op, streamed.into());
            let reply = ended.map(|Said(shape, text)| {
                inner.given.insert(op, [text].into());
                shape
            });
            Input::ModelEnded { op, reply, text: !streamed.is_empty() }
        };
        self.begin(vec![], request).run(model, end).await.map(drop)
    }

    pub async fn dispatch(&mut self, max: usize) -> Done<()> {
        self.begin(vec![], Request::Dispatch { max }).reply().await.map(drop)
    }

    pub async fn recv(&mut self) -> Done<String> {
        self.agent.ask(vec![], |op| Input::Receive { op, how: Receive::Ready }).reply().await?;
        // Without an await in between, a drop cannot lose the delivery.
        Ok(self.try_recv()?.unwrap())
    }

    pub fn try_recv(&mut self) -> Done<Option<String>> {
        let mut asked = self.agent.ask(vec![], |op| Input::Receive { op, how: Receive::Take });
        let Ok(Told::Reply(reply)) = asked.rx.try_recv() else { panic!("no reply at once") };
        asked.done = true;
        Ok(match reply? {
            Outcome::Took(delivery) => self.agent.inner.lock().unwrap().inbox.remove(&delivery),
            _ => None,
        })
    }

    pub fn history(&self) -> History {
        self.agent.inner.lock().unwrap().state.history().clone()
    }
}

/// What a tool works with.
#[derive(Clone)]
pub struct Cx {
    pub agent: Agent,
    dispatch: Ticket,
    call: CallId,
}

impl Cx {
    pub async fn record(&self, text: &str) -> Done<()> {
        self.agent.ask(vec![text.into()], |op| Input::Record { op }).reply().await.map(drop)
    }

    pub async fn peek(&self) -> Done<()> {
        self.agent
            .ask(vec![], |op| Input::Receive { op, how: Receive::Peek })
            .reply()
            .await
            .map(drop)
    }

    /// Wait for something outside the agent, which may outlive this process.
    pub async fn parked<T>(&self, wait: impl Future<Output = T>) -> Done<T> {
        let (dispatch, call) = (self.dispatch, self.call);
        let mut park = Park { cx: self, entered: true };
        self.agent.ask(vec![], |op| Input::Park { op, dispatch, call }).reply().await?;
        let ended = wait.await;
        park.entered = false;
        self.agent.ask(vec![], |op| Input::Unpark { op, dispatch, call }).reply().await?;
        Ok(ended)
    }
}

/// Leaves the park when its wait is dropped.
struct Park<'a> {
    cx: &'a Cx,
    entered: bool,
}

impl Drop for Park<'_> {
    fn drop(&mut self) {
        if self.entered {
            let (dispatch, call) = (self.cx.dispatch, self.cx.call);
            self.cx.agent.ask(vec![], |op| Input::Unpark { op, dispatch, call });
        }
    }
}
