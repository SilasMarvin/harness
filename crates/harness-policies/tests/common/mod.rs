//! A model that answers from the request alone, and journals cut short as a crash cuts them.

// Each test binary uses some of these.
#![allow(dead_code)]

use std::num::NonZeroU32;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::Mutex;

use futures::StreamExt;
use futures::stream::BoxStream;
use harness_core::Block;
use harness_core::Content;
use harness_core::Event;
use harness_core::Journal;
use harness_core::ModelRequest;
use harness_core::Provider;
use harness_core::ProviderEvent;
use harness_core::Record;
use harness_core::StopReason;
use harness_core::ToolUse;
use harness_core::Usage;
use harness_policies::CONTINUE_PROMPT;
use harness_policies::OnMaxTokens;
use harness_policies::OnRefused;
use harness_policies::Turns;
use harness_testing::MemoryJournal;
use serde_json::json;

/// Answers each request with what its function makes of it, so a resumed agent gets the reply its
/// history calls for, however far the run before it came.
pub struct Model {
    answer: fn(&ModelRequest) -> (Content, StopReason),
    requests: Mutex<Vec<ModelRequest>>,
}

impl Model {
    pub fn new(answer: fn(&ModelRequest) -> (Content, StopReason)) -> Arc<Self> {
        Arc::new(Self { answer, requests: Mutex::default() })
    }

    pub fn calls(&self) -> usize {
        self.requests.lock().unwrap().len()
    }
}

impl Model {
    /// The last message of every request, as text.
    pub fn asked(&self) -> Vec<String> {
        let requests = self.requests.lock().unwrap();
        requests.iter().filter_map(|r| r.messages.last()).map(|m| m.text()).collect()
    }
}

impl Provider for Model {
    fn model(&self) -> &str {
        "function"
    }

    fn complete(&self, request: ModelRequest) -> BoxStream<'static, ProviderEvent> {
        let (content, stop) = (self.answer)(&request);
        self.requests.lock().unwrap().push(request);
        let done = ProviderEvent::Done { content, stop, usage: Usage::default() };
        futures::stream::iter([done]).boxed()
    }
}

pub fn says(text: &str, stop: StopReason) -> (Content, StopReason) {
    (vec![Block::text(text)], stop)
}

pub fn uses(id: &str, name: &str) -> (Content, StopReason) {
    let input = json!({ "text": id });
    let call = ToolUse { id: id.into(), name: name.into(), input };
    (vec![Block::ToolUse(call)], StopReason::ToolUse)
}

pub fn turns() -> Turns {
    Turns {
        on_max_tokens: OnMaxTokens::Fail,
        max_turns: None,
        on_refused: OnRefused::Fail,
        max_tool_concurrency: NonZeroUsize::new(4).unwrap(),
    }
}

/// Turns that continue up to `max` cut-off replies in a row.
pub fn continuing(max: u32) -> Turns {
    let in_a_row = NonZeroU32::new(max).unwrap();
    let on_max_tokens = OnMaxTokens::Continue { in_a_row, prompt: CONTINUE_PROMPT.into() };
    Turns { on_max_tokens, ..turns() }
}

/// A journal holding `records`, which another held, for a runtime of its own.
pub async fn journal_of(records: &[Record]) -> Arc<MemoryJournal> {
    let journal = Arc::new(MemoryJournal::new());
    for record in records {
        let mut event = record.event.clone();
        if let Event::AgentSpawned(spawned) = &mut Arc::make_mut(&mut event) {
            // It names a record of the other journal.
            spawned.after = None;
        }
        journal.append(&[event]).await.unwrap();
    }
    journal
}

/// `records`, of one agent, without any that [`Journal`] lets a backend remove.
pub fn compacted(records: Vec<Record>) -> Vec<Record> {
    let is_checkpoint = |r: &Record| matches!(&*r.event, Event::ContextCheckpoint(_));
    let newest = records.iter().rposition(is_checkpoint).unwrap_or(0);
    let superseded = |i: usize, r: &Record| {
        let removable = matches!(
            &*r.event,
            Event::MessageAppended(_) | Event::AgentInterrupted(_) | Event::ContextCheckpoint(_)
        );
        i < newest && removable
    };
    let kept = records.into_iter().enumerate().filter(|(i, r)| !superseded(*i, r));
    kept.map(|(_, record)| record).collect()
}
