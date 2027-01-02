//! Follows one agent, for a UI that shows its conversation: the records its journal holds, in
//! order, and the reply under way as it streams.
//!
//! [`Harness::subscribe`](harness_core::Harness::subscribe) alone is not enough for that. It loses
//! events when the UI is slow, and begins when it is called. A [`Follow`] takes from it only when
//! to read the journal and what streams, so its [records](Followed::Record) lack nothing, and only
//! the text of a reply under way may stop short until the whole reply comes as a record.
//!
//! ```
//! use std::num::NonZeroUsize;
//! use std::sync::Arc;
//!
//! use futures::StreamExt;
//! use harness_core::AgentId;
//! use harness_core::Delta;
//! use harness_core::Harness;
//! use harness_core::Journal;
//! use harness_follow::Follow;
//! use harness_follow::Followed;
//!
//! async fn show(harness: &Harness, journal: Arc<dyn Journal>, agent: AgentId) {
//!     let events = harness.subscribe(NonZeroUsize::new(1024).unwrap());
//!     let mut followed = Follow::new(events, journal, agent).stream();
//!     let mut draft = String::new();
//!     while let Some(next) = followed.next().await {
//!         match next {
//!             Ok(Followed::Record(record)) => println!("{:?}", record.event),
//!             Ok(Followed::CallStarted { turn: None, .. }) => println!("working"),
//!             Ok(Followed::CallStarted { .. }) => println!("replying"),
//!             Ok(Followed::Delta { delta: Delta::Text(text), .. }) => draft.push_str(&text),
//!             Ok(Followed::Delta { .. }) => {}
//!             Ok(Followed::Void { .. } | Followed::CallEnded { .. }) => draft.clear(),
//!             Err(error) => eprintln!("reading again: {error}"),
//!         }
//!     }
//! }
//! ```
//!
//! It needs a Tokio runtime with time enabled.

use std::collections::BTreeSet;
use std::future::pending;
use std::sync::Arc;
use std::time::Duration;

use async_stream::stream;
use futures::FutureExt;
use futures::StreamExt;
use futures::TryStreamExt;
use futures::future::BoxFuture;
use futures::stream::BoxStream;
use harness_core::AgentId;
use harness_core::Delta;
use harness_core::Event;
use harness_core::Events;
use harness_core::Journal;
use harness_core::Record;
use harness_core::Result;
use harness_core::Role;
use harness_core::event::Lagged;
use harness_core::event::ModelCallCompleted;
use tokio::time::Instant;
use tokio::time::sleep;
use tokio::time::sleep_until;

/// How long after a read that failed the next one begins. It doubles with each that fails after it,
/// up to [`LONGEST_RETRY`].
const RETRY: Duration = Duration::from_millis(250);
const LONGEST_RETRY: Duration = Duration::from_secs(15);

/// What a [`Follow`] yields.
///
/// A `call` is numbered as in [`ModelCallStarted`](harness_core::event::ModelCallStarted), from 1
/// in each run of the agent.
#[derive(Debug, Clone)]
pub enum Followed {
    /// The agent's next record. None comes twice, and none is missing but those the journal
    /// removed.
    Record(Record),
    /// A model call is running. One that was over already, by the records before this, is left out.
    CallStarted {
        /// The call.
        call: u64,
        /// The turn of the agent the call is to make; `None` for one whose reply goes to the
        /// policy alone, as a summary may: a
        /// [`Session::sample`](harness_core::Session::sample).
        turn: Option<u32>,
    },
    /// The next piece of what a call with a `turn` streams. None before it is missing: after the
    /// subscription lost events, no more come until the call makes another attempt.
    Delta {
        /// The call.
        call: u64,
        /// The piece.
        delta: Delta,
    },
    /// What the call has streamed is no part of its reply: its attempt failed, or it made another.
    Void {
        /// The call.
        call: u64,
    },
    /// The call is over. Its reply, if the agent kept one, is the record before this. For a call
    /// without a turn this may come early, when the subscription lost events.
    CallEnded {
        /// The call.
        call: u64,
    },
}

/// Follows an agent; see the [crate docs](crate).
pub struct Follow {
    events: Events,
    journal: Arc<dyn Journal>,
    agent: AgentId,
    next: u64,
    poll: Option<Duration>,
    finished: BoxFuture<'static, ()>,
}

impl Follow {
    /// Follow `agent` by its records in `journal` and by `events`, a subscription to the harness
    /// that runs it. Subscribe before the agent is resumed to see all that the run streams: a call
    /// under way when the subscription began shows only as its reply.
    pub fn new(events: Events, journal: Arc<dyn Journal>, agent: AgentId) -> Self {
        let finished = pending().boxed();
        Self { events, journal, agent, next: 0, poll: None, finished }
    }

    /// Begin at the first record with a sequence of at least `seq`, in place of the agent's first.
    pub fn from_seq(mut self, seq: u64) -> Self {
        self.next = seq;
        self
    }

    /// Also read the journal when `interval` has passed since the last read, for an agent that
    /// another process runs.
    pub fn poll_every(mut self, interval: Duration) -> Self {
        self.poll = Some(interval);
        self
    }

    /// End once `finished` has completed and the records up to then are read.
    pub fn until(mut self, finished: impl Future<Output = ()> + Send + 'static) -> Self {
        self.finished = finished.boxed();
        self
    }

    /// What the agent does. A read of the journal that fails is yielded as its error and made
    /// again, less often the longer they fail, so nothing is lost by going on after one. The
    /// stream ends with the subscription, unless it [polls](Self::poll_every), or as
    /// [`until`](Self::until) says.
    pub fn stream(self) -> BoxStream<'static, Result<Followed>> {
        let Self { mut events, journal, agent, mut next, poll, mut finished } = self;
        let stream = stream! {
            let mut retry = RETRY;
            let mut calls = loop {
                match Calls::before(&*journal, agent, next).await {
                    Ok(calls) => break calls,
                    Err(error) => yield Err(error),
                }
                sleep(retry).await;
                retry = LONGEST_RETRY.min(retry * 2);
            };
            let (mut subscribed, mut over) = (true, false);
            // What came before the subscription is lost like what overflows it.
            let lost = Arc::new(Event::Lagged(Lagged { dropped: 0 }));
            let (mut reads, mut event) = (true, Some(lost));
            let mut read_at = Instant::now();
            loop {
                while std::mem::take(&mut reads) {
                    let mut records = journal.load_from(agent, next);
                    while let Some(record) = records.next().await {
                        let Ok(record) = record else {
                            reads = true;
                            yield record.map(Followed::Record);
                            sleep(retry).await;
                            retry = LONGEST_RETRY.min(retry * 2);
                            break;
                        };
                        next = record.seq + 1;
                        let ended = calls.read(&record);
                        yield Ok(Followed::Record(record));
                        for ended in ended {
                            yield Ok(ended);
                        }
                    }
                    read_at = Instant::now();
                }
                retry = RETRY;
                if over {
                    break;
                }
                for followed in event.take().into_iter().flat_map(|event| calls.on(&event)) {
                    yield Ok(followed);
                }
                tokio::select! {
                    received = events.next(), if subscribed => match received {
                        Some(received) if received.agent().is_none_or(|of| of == agent) => {
                            reads = received.is_durable() || matches!(&*received, Event::Lagged(_));
                            event = Some(received);
                        }
                        Some(_) => {}
                        None => (subscribed, reads, over) = (false, true, poll.is_none()),
                    },
                    () = sleep_until(read_at + poll.unwrap_or_default()), if poll.is_some() => {
                        reads = true;
                    }
                    () = &mut finished => (reads, over) = (true, true),
                }
            }
        };
        stream.boxed()
    }
}

/// The model calls under way.
struct Calls {
    /// How many replies the records read so far hold, over the agent's life.
    turns: u32,
    /// Whether the run that the newest record is of is over.
    over: bool,
    /// The start of that run; `None` if it is further back than was read.
    started: Option<Arc<Event>>,
    /// Whether the events received are of that run and it is not over. The records may be ahead of
    /// them by whole runs, whose calls are not under way.
    live: bool,
    /// The call for the reply after those.
    reply: Option<Reply>,
    /// The calls without a turn.
    others: BTreeSet<u64>,
}

struct Reply {
    call: u64,
    /// Whether every delta of the attempt under way has come so far.
    whole: bool,
    /// Whether any of its deltas were yielded.
    streamed: bool,
}

impl Calls {
    /// The calls of `agent` as of its records before `seq`, which are read back to the newest that
    /// says how many replies there were.
    async fn before(journal: &dyn Journal, agent: AgentId, seq: u64) -> Result<Self> {
        let mut records = journal.load_back(agent, Some(seq));
        let (mut turns, mut over, mut started) = (0, None, None);
        while let Some(record) = records.try_next().await? {
            over.get_or_insert(matches!(&*record.event, Event::AgentFinished(_)));
            match &*record.event {
                Event::ContextCheckpoint(checkpoint) => {
                    turns += checkpoint.turn;
                    break;
                }
                Event::ModelCallCompleted(ModelCallCompleted { turn: Some(turn), .. }) => {
                    turns += turn;
                    break;
                }
                Event::MessageAppended(appended) if appended.message.role == Role::Assistant => {
                    turns += 1;
                }
                Event::AgentSpawned(_) => _ = started.get_or_insert(record.event),
                _ => {}
            }
        }
        let over = over.unwrap_or_default();
        Ok(Self { turns, over, started, live: false, reply: None, others: BTreeSet::new() })
    }

    /// Take in the next record. Returns the ends of the calls it ends.
    fn read(&mut self, record: &Record) -> Vec<Followed> {
        self.over = matches!(&*record.event, Event::AgentFinished(_));
        match &*record.event {
            Event::ContextCheckpoint(checkpoint) => self.turns = checkpoint.turn,
            Event::MessageAppended(appended) if appended.message.role == Role::Assistant => {
                self.turns += 1;
                return self.end_reply().into_iter().collect();
            }
            Event::AgentSpawned(_) => {
                self.started = Some(record.event.clone());
                return self.end_run();
            }
            Event::AgentFinished(_) => return self.end_run(),
            _ => {}
        }
        vec![]
    }

    /// Take in an event, once the records up to it are read.
    fn on(&mut self, event: &Event) -> Vec<Followed> {
        match event {
            // What was lost may hold the end of a call without a turn, and the start of a run.
            Event::Lagged(_) => {
                self.live = !self.over;
                if let Some(reply) = &mut self.reply {
                    reply.whole = false;
                }
                self.end_others()
            }
            Event::AgentSpawned(_) => {
                let ended = self.end_run();
                self.live =
                    !self.over && self.started.as_deref().is_none_or(|start| start == event);
                ended
            }
            Event::AgentFinished(_) => self.end_run(),
            Event::ModelCallStarted(_) if !self.live => vec![],
            Event::ModelCallStarted(started) => {
                let (call, turn) = (started.call, started.turn);
                let mut followed = vec![];
                match turn {
                    None => _ = self.others.insert(call),
                    // The records are ahead of the events.
                    Some(turn) if turn <= self.turns => return followed,
                    Some(_) => {
                        followed.extend(self.end_reply());
                        self.reply = Some(Reply { call, whole: false, streamed: false });
                    }
                }
                followed.push(Followed::CallStarted { call, turn });
                followed
            }
            Event::ModelAttemptStarted(attempt) => self.attempt(attempt.call, true),
            Event::ModelAttemptFailed(attempt) => self.attempt(attempt.call, false),
            Event::TextDelta(delta) => self.delta(delta.call, || Delta::Text(delta.text.clone())),
            Event::ThinkingDelta(delta) => {
                self.delta(delta.call, || Delta::Thinking(delta.text.clone()))
            }
            Event::ToolInputDelta(delta) => self.delta(delta.call, || Delta::ToolInput {
                tool_use: delta.tool_use.clone(),
                name: delta.name.clone(),
                json: delta.json.clone(),
            }),
            Event::ModelCallCompleted(completed) => self.end(completed.call),
            Event::ModelCallFailed(failed) => self.end(failed.call),
            _ => vec![],
        }
    }

    /// An attempt of `call` starts or is over, so what it streamed before is void.
    fn attempt(&mut self, call: u64, starts: bool) -> Vec<Followed> {
        let Some(reply) = self.reply.as_mut().filter(|reply| reply.call == call) else {
            return vec![];
        };
        reply.whole = starts;
        let streamed = std::mem::take(&mut reply.streamed);
        streamed.then_some(Followed::Void { call }).into_iter().collect()
    }

    fn delta(&mut self, call: u64, delta: impl FnOnce() -> Delta) -> Vec<Followed> {
        match &mut self.reply {
            Some(reply) if reply.call == call && reply.whole => {
                reply.streamed = true;
                vec![Followed::Delta { call, delta: delta() }]
            }
            _ => vec![],
        }
    }

    fn end(&mut self, call: u64) -> Vec<Followed> {
        match self.others.remove(&call) {
            true => vec![Followed::CallEnded { call }],
            false if self.reply.as_ref().is_some_and(|reply| reply.call == call) => {
                self.end_reply().into_iter().collect()
            }
            false => vec![],
        }
    }

    fn end_run(&mut self) -> Vec<Followed> {
        self.live = false;
        let mut ended = self.end_others();
        ended.extend(self.end_reply());
        ended
    }

    fn end_reply(&mut self) -> Option<Followed> {
        self.reply.take().map(|reply| Followed::CallEnded { call: reply.call })
    }

    fn end_others(&mut self) -> Vec<Followed> {
        let others = std::mem::take(&mut self.others);
        others.into_iter().map(|call| Followed::CallEnded { call }).collect()
    }
}
