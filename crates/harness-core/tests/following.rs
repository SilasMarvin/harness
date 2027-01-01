//! A UI that follows one agent: its records, read on from the last one whenever a subscription
//! yields a durable event, and the text of the model call under way.

mod common;

use std::num::NonZeroUsize;
use std::sync::Arc;

use async_trait::async_trait;
use common::Fault;
use common::FaultyJournal;
use common::looping;
use common::policy;
use common::provider;
use futures::FutureExt;
use futures::StreamExt;
use futures::TryStreamExt;
use futures::stream::BoxStream;
use harness_core::Agent;
use harness_core::AgentId;
use harness_core::Delta;
use harness_core::Error;
use harness_core::Event;
use harness_core::Harness;
use harness_core::Journal;
use harness_core::Message;
use harness_core::ModelRequest;
use harness_core::Outcome;
use harness_core::Provider;
use harness_core::ProviderError;
use harness_core::ProviderEvent;
use harness_core::Result;
use harness_core::Role;
use harness_core::event::ModelAttemptFailed;
use harness_core::event::ModelAttemptStarted;
use harness_core::history;
use harness_core::middleware::Middleware;
use harness_core::middleware::ModelCall;
use harness_core::middleware::ModelCallReq;
use harness_core::middleware::Next;
use harness_testing::MemoryJournal;
use harness_testing::Step;

/// The text of a model call whose reply is not among the records read.
struct Draft {
    call: u64,
    turn: u32,
    text: String,
}

/// What a UI that follows `agent` holds, as `docs/journal-consumers.md` describes one.
struct Viewer {
    journal: Arc<MemoryJournal>,
    agent: AgentId,
    next: u64,
    seen: Vec<Arc<Event>>,
    messages: Vec<Arc<Message>>,
    turns: u32,
    draft: Option<Draft>,
}

impl Viewer {
    fn new(journal: Arc<MemoryJournal>, agent: AgentId) -> Self {
        let (seen, messages) = (vec![], vec![]);
        Self { journal, agent, next: 0, seen, messages, turns: 0, draft: None }
    }

    async fn read(&mut self) {
        let records = self.journal.load_from(self.agent, self.next);
        for record in records.try_collect::<Vec<_>>().await.unwrap() {
            self.next = record.seq + 1;
            match &*record.event {
                Event::ContextCheckpoint(checkpoint) => {
                    self.messages = checkpoint.messages.clone();
                    self.turns = checkpoint.turn;
                }
                Event::MessageAppended(appended) => {
                    self.messages.push(appended.message.clone());
                    self.turns += u32::from(appended.message.role == Role::Assistant);
                }
                _ => {}
            }
            self.seen.push(record.event);
        }
        let turns = self.turns;
        self.draft = self.draft.take().filter(|draft| draft.turn > turns);
    }

    async fn on(&mut self, event: &Arc<Event>) {
        if event.is_durable() {
            self.read().await;
            assert!(self.seen.contains(event), "its record loads once it is received: {event:?}");
        }
        match &**event {
            Event::ModelCallStarted(started) => {
                let turn = started.turn.filter(|turn| *turn > self.turns);
                self.draft =
                    turn.map(|turn| Draft { call: started.call, turn, text: String::new() });
            }
            Event::ModelAttemptStarted(ModelAttemptStarted { call, .. })
            | Event::ModelAttemptFailed(ModelAttemptFailed { call, .. }) => {
                if let Some(draft) = self.draft.as_mut().filter(|draft| draft.call == *call) {
                    draft.text.clear();
                }
            }
            Event::TextDelta(delta) => {
                if let Some(draft) = self.draft.as_mut().filter(|d| d.call == delta.call) {
                    draft.text.push_str(&delta.text);
                }
            }
            Event::ModelCallFailed(_) | Event::AgentFinished(_) => self.draft = None,
            _ => {}
        }
    }
}

/// Assistant messages that `events` append over the agent's life.
fn turns(events: &[Arc<Event>]) -> u32 {
    let replies = events.iter().filter(
        |event| matches!(&***event, Event::MessageAppended(m) if m.message.role == Role::Assistant),
    );
    replies.count() as u32
}

/// The same of the agent's records below `before`, read back only to one that says it.
async fn turns_from_the_end(journal: &dyn Journal, agent: AgentId, before: Option<u64>) -> u32 {
    let mut records = journal.load_back(agent, before);
    let mut after = 0;
    while let Some(record) = records.try_next().await.unwrap() {
        match &*record.event {
            Event::ContextCheckpoint(checkpoint) => return checkpoint.turn + after,
            Event::ModelCallCompleted(completed) if completed.turn.is_some() => {
                return completed.turn.unwrap() + after;
            }
            _ => after += turns(&[record.event]),
        }
    }
    after
}

/// Replies, is cut off in a reply, replaces its history, and replies again.
fn first_run() -> Agent {
    let steps = [
        Step::text("first").streamed(None),
        Step::text("second").stall_after(3),
        Step::text("third").streamed(None),
    ];
    let run = policy(|session| {
        async move {
            let request = session.build_request().await?;
            session.call(request).await?;
            session.push(Message::user("more")).await?;
            let request = session.build_request().await?;
            assert!(matches!(session.call(request).await, Err(Error::Interrupted)));
            let shorter = [Message::user("summary"), Message::assistant("a reply, not a turn")];
            session.checkpoint_context(shorter.map(Arc::new).to_vec()).await?;
            session.push(Message::user("go on")).await?;
            let request = session.build_request().await?;
            Ok(session.call(request).await?.message)
        }
        .boxed()
    });
    Agent::new(provider(steps), run)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_viewer_shows_each_reply_once() {
    let journal = Arc::new(MemoryJournal::new());
    let room = NonZeroUsize::new(1024).unwrap();
    let mut agent = None;
    let mut live: Option<Viewer> = None;
    let mut received = vec![];
    for _ in 0..2 {
        let harness = Harness::builder(journal.clone()).build();
        let mut events = harness.subscribe(room);
        let handle = match agent {
            None => harness.spawn(first_run()).prompt("go").execute().await.unwrap(),
            Some(id) => {
                let steps = [Step::text("fourth").streamed(None)];
                let again = Agent::new(provider(steps), Arc::new(common::ToolLoop));
                harness.resume(id, again).prompt("and then?").execute().await.unwrap()
            }
        };
        agent = Some(handle.id());
        let viewer = live.get_or_insert_with(|| Viewer::new(journal.clone(), handle.id()));
        loop {
            let event = events.recv().await.unwrap();
            if let Event::ModelCallStarted(started) = &*event {
                assert_eq!(
                    started.turn,
                    Some(turns(&received) + 1),
                    "one more than the replies before it"
                );
            }
            viewer.on(&event).await;
            received.push(event.clone());
            if viewer.draft.as_ref().is_some_and(|draft| draft.text == "sec") {
                handle.interrupt(None).unwrap();
            }
            if matches!(&*event, Event::AgentFinished(_)) {
                break;
            }
        }
        handle.join().await.unwrap();
        harness.shutdown().await;
    }
    let agent = agent.unwrap();
    let viewer = live.unwrap();
    let records = journal.load(agent).try_collect::<Vec<_>>().await.unwrap();
    assert!(viewer.draft.is_none());
    assert_eq!(viewer.turns, 4);
    for held in 0..=records.len() {
        let before = records.get(held).map(|record| record.seq);
        let counted = turns_from_the_end(&*journal, agent, before).await;
        let events: Vec<_> = records[..held].iter().map(|record| record.event.clone()).collect();
        assert_eq!(counted, turns(&events), "of the first {held} records");
    }
    assert_eq!(viewer.messages, history(records).unwrap());

    // One that receives every event only once all is journaled has each reply from its first read.
    let mut late = Viewer::new(journal, agent);
    for event in &received {
        late.on(event).await;
        assert!(late.draft.is_none(), "no text of a call whose reply it holds: {event:?}");
    }
    assert_eq!(late.messages, viewer.messages);
}

/// Streams `half`, then fails.
struct FailsHalfway;

impl Provider for FailsHalfway {
    fn model(&self) -> &str {
        "fails-halfway"
    }

    fn complete(&self, _: ModelRequest) -> BoxStream<'static, ProviderEvent> {
        let half = ProviderEvent::Delta(Delta::Text("half".into()));
        let failed = ProviderEvent::Error(ProviderError::stream("the connection was lost"));
        futures::stream::iter([half, failed]).boxed()
    }
}

/// Never makes the next attempt after one that failed.
struct BacksOff;

#[async_trait]
impl Middleware<ModelCall> for BacksOff {
    async fn handle(&self, req: ModelCallReq, next: Next<ModelCall>) -> Result<Outcome> {
        assert!(next.run(req).await.is_err());
        std::future::pending().await
    }
}

#[tokio::test]
async fn the_text_of_a_failed_attempt_is_gone_while_the_next_is_waited_for() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let mut events = harness.subscribe(NonZeroUsize::new(1024).unwrap());
    let agent = Agent::new(Arc::new(FailsHalfway), Arc::new(common::ToolLoop))
        .layer_model(Arc::new(BacksOff));
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    let mut viewer = Viewer::new(journal, handle.id());
    let mut text = String::new();
    loop {
        let event = events.recv().await.unwrap();
        viewer.on(&event).await;
        let shown = viewer.draft.as_ref().map(|draft| draft.text.clone()).unwrap_or_default();
        if matches!(&*event, Event::ModelAttemptFailed(_)) {
            assert_eq!((&*text, &*shown), ("half", ""));
            break;
        }
        text = shown;
    }
    handle.cancel();
    harness.shutdown().await;
}

/// The records hold a reply that no event announced.
#[tokio::test]
async fn a_failed_append_is_not_announced_and_only_a_journaled_finish_is() {
    for finish_fails in [false, true] {
        let journal = FaultyJournal::new(&Arc::new(MemoryJournal::new()), move |_, events| {
            let finish = events.iter().any(|event| matches!(&**event, Event::AgentFinished(_)));
            (turns(events) > 0 || finish && finish_fails).then_some(Fault::FailOnceStored)
        });
        let harness = Harness::builder(journal.clone()).build();
        let mut events = harness.subscribe(NonZeroUsize::new(1024).unwrap());
        let agent = looping([Step::text("reply")]);
        let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
        assert!(matches!(handle.join().await, Err(Error::Journal(_))));
        harness.shutdown().await;

        let mut received = vec![];
        while let Ok(event) = events.recv().await {
            received.push(event);
        }
        let finishes = |event: &Arc<Event>| matches!(&**event, Event::AgentFinished(_));
        assert_eq!(received.iter().any(finishes), !finish_fails, "{received:?}");
        assert!(received.iter().any(|event| matches!(&**event, Event::ModelCallFailed(_))));
        assert_eq!(turns(&received), 0, "the reply's append failed");
        let records = journal.load(handle.id()).map_ok(|record| record.event);
        assert_eq!(turns(&records.try_collect::<Vec<_>>().await.unwrap()), 1);
    }
}
