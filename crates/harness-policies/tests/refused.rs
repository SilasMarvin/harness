//! A conversation whose history holds what the model refuses goes on without it, whatever it is and
//! wherever a crash falls.

mod common;

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use async_trait::async_trait;
use common::turns;
use futures::StreamExt;
use futures::stream::BoxStream;
use harness_core::*;
use harness_policies::Chat;
use harness_policies::Collaborative;
use harness_policies::Notice;
use harness_policies::OnRefused;
use harness_policies::Turns;
use harness_testing::MemoryJournal;
use harness_testing::PreservedThinking;
use harness_testing::check_tool_pairing;
use hegel::Generator as _;
use hegel::TestCase;
use hegel::generators as gs;
use serde_json::Value;
use serde_json::json;

const LEFT_OUT: &str = "[left out]";
/// More than every small item of a conversation together, and less than one giant.
const MOST_TEXT: usize = 1500;
const MOST_MEDIA: usize = 20;

fn leaving_out() -> Turns {
    Turns { on_refused: OnRefused::LeaveOut(Notice::new(|_, _| LEFT_OUT.into())), ..turns() }
}

/// Something a user or a tool puts in the history.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Item {
    Small,
    Giant,
    Good,
    Damaged,
}

impl Item {
    fn block(self, name: &str) -> Block {
        let source = |what: &str| Source::Reference { reference: format!("{what} {name}") };
        match self {
            Item::Small => Block::text(format!("small {name} {}", "s".repeat(24))),
            Item::Giant => Block::text(format!("giant {name} {}", "g".repeat(2000))),
            Item::Good => Block::Document(Document { title: None, source: source("good") }),
            Item::Damaged => Block::Image(Image { source: source("damaged") }),
        }
    }
}

/// What the user sends, and what each call the model then makes returns.
#[derive(Clone, Debug)]
struct Turn {
    sent: Vec<Item>,
    results: Vec<Item>,
}

/// Refuses a request that holds too much or a damaged file. Otherwise makes the calls of the turn
/// that the latest user message is of, or answers.
struct Picky {
    turns: Arc<Vec<Turn>>,
    refused: AtomicUsize,
    requests: Mutex<Vec<ModelRequest>>,
}

impl Picky {
    fn new(turns: &Arc<Vec<Turn>>) -> Arc<Self> {
        let turns = turns.clone();
        Arc::new(Self { turns, refused: AtomicUsize::new(0), requests: Mutex::default() })
    }

    fn reply(&self, messages: &[Arc<Message>]) -> Result<(Content, StopReason), ProviderErrorKind> {
        check_tool_pairing(messages).unwrap();
        let media = media(messages);
        if media.iter().any(|name| name.starts_with("damaged")) {
            return Err(ProviderErrorKind::UnreadableMedia);
        }
        let text: usize = messages.iter().map(|m| m.text().len()).sum();
        if text > MOST_TEXT || media.len() > MOST_MEDIA {
            return Err(ProviderErrorKind::ContextOverflow);
        }
        let asked = messages.iter().rfind(|m| m.role == Role::User).unwrap();
        let turn = asked.id.as_deref().expect("a message keeps its id");
        let calls = self.turns.get(turn.parse::<usize>().unwrap()).map_or(0, |t| t.results.len());
        if messages.last().unwrap().role == Role::Tool || calls == 0 {
            return Ok((vec![Block::text("answer")], StopReason::EndTurn));
        }
        let call = |i| {
            let id = format!("{turn}-{i}");
            Block::ToolUse(ToolUse { input: json!({"id": id}), id, name: "fetch".into() })
        };
        Ok(((0..calls).map(call).collect(), StopReason::ToolUse))
    }
}

impl Provider for Picky {
    fn model(&self) -> &str {
        "picky"
    }

    fn complete(&self, request: ModelRequest) -> BoxStream<'static, ProviderEvent> {
        let event = match self.reply(&request.messages) {
            Ok((content, stop)) => ProviderEvent::Done { content, stop, usage: Usage::default() },
            Err(kind) => {
                self.refused.fetch_add(1, Ordering::SeqCst);
                ProviderEvent::Error(ProviderError::new(kind, "refused"))
            }
        };
        self.requests.lock().unwrap().push(request);
        futures::stream::iter([event]).boxed()
    }
}

/// Returns the item of its call, also to an agent that was resumed before it had.
struct Fetch(HashMap<String, Block>);

impl Fetch {
    fn of(turns: &[Turn]) -> Self {
        let results = turns.iter().enumerate().flat_map(|(t, turn)| {
            let named = turn.results.iter().enumerate();
            named.map(move |(i, item)| (format!("{t}-{i}"), item.block(&format!("{t}-{i}"))))
        });
        Self(results.collect())
    }

    fn result(&self, input: &Value) -> ToolValue {
        ToolValue::Block(self.0[input["id"].as_str().unwrap()].clone())
    }
}

#[async_trait]
impl DynTool for Fetch {
    fn spec(&self) -> ToolSpec {
        let input_schema = json!({"type": "object"});
        ToolSpec { name: "fetch".into(), description: "Fetch.".into(), input_schema }
    }

    fn output_schema(&self) -> Value {
        json!({})
    }

    async fn invoke(&self, input: Value, _: Cx) -> Result<ToolValue, ToolError> {
        Ok(self.result(&input))
    }

    async fn recover(&self, call: UnansweredCall) -> Option<Result<ToolValue, ToolError>> {
        Some(Ok(self.result(&call.tool_use().input)))
    }
}

/// The journal of a process that stops at its `stops_at`th append, which is `kept` or not.
struct Stops {
    kept: bool,
    stops_at: usize,
    appends: AtomicUsize,
    inner: Arc<MemoryJournal>,
}

#[async_trait]
impl Journal for Stops {
    async fn append(&self, events: &[Arc<Event>]) -> Result<()> {
        let append = self.appends.fetch_add(1, Ordering::SeqCst);
        if append < self.stops_at || append == self.stops_at && self.kept {
            self.inner.append(events).await?;
        }
        if append < self.stops_at { Ok(()) } else { Err(Error::Journal("stopped".into())) }
    }

    fn load(&self, agent: AgentId) -> BoxStream<'static, Result<Record>> {
        self.inner.load(agent)
    }

    fn agents(&self) -> BoxStream<'static, Result<AgentId>> {
        self.inner.agents()
    }
}

/// How a conversation ended.
struct Talked {
    history: Vec<Arc<Message>>,
    appends: usize,
    /// How many requests of the last turn were refused.
    refused_last: usize,
}

fn prompt(turn: usize, sent: &[Item]) -> Arc<Message> {
    let blocks = sent.iter().enumerate().map(|(i, item)| item.block(&format!("{turn}.{i}")));
    Arc::new(Message::new(Role::User, blocks.collect()).with_id(turn.to_string()))
}

/// Has `turns` with an agent, each in a run of its own. The process stops at the append `stops`
/// gives, kept or not, and another goes on.
async fn talk(turns: &Arc<Vec<Turn>>, stops: Option<(usize, bool)>) -> Talked {
    let (inner, id) = (Arc::new(MemoryJournal::new()), AgentId::new());
    let process = |(stops_at, kept)| {
        let appends = AtomicUsize::new(0);
        let journal = Arc::new(Stops { kept, stops_at, appends, inner: inner.clone() });
        (Harness::builder(journal.clone()).build(), journal)
    };
    let (mut harness, mut journal) = process(stops.unwrap_or((usize::MAX, false)));
    let model = Picky::new(turns);
    let tool = Arc::new(Fetch::of(turns));
    let (mut history, mut refused_last) = (Vec::new(), 0);
    for (t, turn) in turns.iter().enumerate() {
        let before = model.refused.load(Ordering::SeqCst);
        loop {
            let provider = Arc::new(PreservedThinking::new(model.clone()));
            let agent = Agent::new(provider, Arc::new(Chat::new(leaving_out()))).tool(tool.clone());
            let events = inner.events_of(id);
            let is_sent = |e: &Arc<Event>| {
                matches!(&**e, Event::MessageAppended(m)
                    if m.message.id.as_deref() == Some(&*t.to_string()))
            };
            let seed = match events.iter().any(is_sent) {
                true => vec![],
                false => vec![prompt(t, &turn.sent)],
            };
            let started = if events.is_empty() {
                let inbox = harness.reserve_inbox_at(id).unwrap();
                harness.spawn(agent).inbox(&inbox).seed(seed).execute().await
            } else {
                harness.resume(id, agent).seed(seed).execute().await
            };
            let ended = match started {
                Ok(handle) => {
                    let ended = handle.join().await;
                    history = handle.snapshot().history.to_vec();
                    ended.map(drop)
                }
                Err(e) => Err(e),
            };
            match ended {
                Ok(()) => break,
                Err(Error::Journal(_))
                    if journal.appends.load(Ordering::SeqCst) > journal.stops_at =>
                {
                    harness.shutdown().await;
                    (harness, journal) = process((usize::MAX, false));
                }
                Err(e) => panic!("turn {t}: {e}"),
            }
        }
        refused_last = model.refused.load(Ordering::SeqCst) - before;
    }
    harness.shutdown().await;
    Talked { history, appends: journal.appends.load(Ordering::SeqCst), refused_last }
}

/// The references of the images and documents in `messages`.
fn media(messages: &[Arc<Message>]) -> Vec<String> {
    fn of(block: &Block) -> Vec<String> {
        match block {
            Block::ToolResult(result) => result.content.iter().flat_map(of).collect(),
            Block::Image(Image { source }) | Block::Document(Document { source, .. }) => {
                let Source::Reference { reference } = source else { panic!("{source:?}") };
                vec![reference.clone()]
            }
            _ => vec![],
        }
    }
    messages.iter().flat_map(|m| &m.content).flat_map(of).collect()
}

/// Everything in `history` but the reasoning, however it is split into messages.
fn said(history: &[Arc<Message>]) -> Vec<(Role, Block)> {
    let blocks = history.iter().flat_map(|m| m.content.iter().map(|b| (m.role, b.clone())));
    blocks.filter(|(_, b)| !matches!(b, Block::Thinking(_) | Block::RedactedThinking(_))).collect()
}

/// What `turns` leave in the history: every small item, no giant and no damaged file. If nothing
/// was too long, also every good file but those the model first saw together with a damaged one.
fn check(turns: &[Turn], talked: &Talked) {
    assert_eq!(talked.refused_last, 0, "what was left out stays out");
    let text: String = talked.history.iter().map(|m| m.text() + "\n").collect();
    let media = media(&talked.history);
    let too_long = turns.iter().any(|t| t.sent.iter().chain(&t.results).any(|i| *i == Item::Giant));
    for (t, turn) in turns.iter().enumerate() {
        for (items, dot) in [(&turn.sent, '.'), (&turn.results, '-')] {
            let damaged = items.contains(&Item::Damaged);
            for (i, item) in items.iter().enumerate() {
                let name = format!("{t}{dot}{i}");
                match item {
                    Item::Small => assert!(text.contains(&format!("small {name} ")), "{name}"),
                    Item::Giant => assert!(!text.contains(&format!("giant {name} ")), "{name}"),
                    Item::Good if !too_long => {
                        assert_eq!(media.contains(&format!("good {name}")), !damaged, "{name}");
                    }
                    Item::Good => {}
                    Item::Damaged => assert!(!media.contains(&format!("damaged {name}")), "{name}"),
                }
            }
        }
    }
}

#[hegel::test(test_cases = 40)]
fn what_the_model_refuses_goes_and_the_rest_stays(tc: TestCase) {
    let items = |least: usize| -> Vec<Item> {
        let many = tc.draw(gs::integers::<usize>().min_value(least).max_value(3));
        let kinds = vec![Item::Small, Item::Good, Item::Damaged, Item::Giant];
        (0..many).map(|_| tc.draw(gs::sampled_from(kinds.clone()).print_as_debug())).collect()
    };
    let many = tc.draw(gs::integers::<usize>().min_value(1).max_value(3));
    let mut turns: Vec<_> = (0..many).map(|_| Turn { sent: items(1), results: items(0) }).collect();
    turns.push(Turn { sent: vec![Item::Small], results: vec![] });
    let turns = Arc::new(turns);

    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    runtime.block_on(async {
        let whole = talk(&turns, None).await;
        check(&turns, &whole);
        for stops_at in 0..whole.appends {
            for kept in [false, true] {
                let stopped = talk(&turns, Some((stops_at, kept))).await;
                let at = format!("stopped at {stops_at}, kept: {kept}");
                assert_eq!(said(&stopped.history), said(&whole.history), "{at}");
            }
        }
    });
}

/// Runs `policy` on `seed` against a model that refuses as [`Picky`] does.
async fn run(policy: Arc<dyn Policy>, seed: Vec<Message>) -> (Result<Arc<Message>>, Arc<Picky>) {
    let model = Picky::new(&Arc::new(vec![]));
    let harness = Harness::builder(Arc::new(MemoryJournal::new())).build();
    let agent = Agent::new(model.clone(), policy);
    let seed = seed.into_iter().map(Arc::new).collect::<Vec<_>>();
    let handle = harness.spawn(agent).seed(seed).execute().await.unwrap();
    handle.close_inbox();
    let result = handle.join().await;
    harness.shutdown().await;
    (result, model)
}

fn user(blocks: Vec<Block>) -> Message {
    Message::new(Role::User, blocks).with_id("0")
}

#[tokio::test]
async fn a_policy_told_to_fail_does() {
    let (result, model) =
        run(Arc::new(Chat::new(turns())), vec![user(vec![Item::Giant.block("a")])]).await;
    let kind = result.unwrap_err().kind();
    assert_eq!(kind, ErrorKind::Provider(ProviderErrorKind::ContextOverflow));
    assert_eq!(model.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_collaborative_agent_goes_on_too() {
    let seed = vec![user(vec![Item::Giant.block("a"), Item::Damaged.block("b")])];
    let (result, model) = run(Arc::new(Collaborative::new(leaving_out())), seed).await;
    assert_eq!(result.unwrap().text(), "answer");
    assert_eq!(model.refused.load(Ordering::SeqCst), 2);
}

/// On an overflow, files the model has read go before those it has not, and both before any text.
#[tokio::test]
async fn files_go_before_text_and_what_was_read_goes_first() {
    let many = |what: &str| (0..15).map(|i| Item::Good.block(&format!("{what}{i}"))).collect();
    let seed = vec![user(many("old")), Message::assistant("seen"), user(many("new"))];
    let (result, model) = run(Arc::new(Chat::new(leaving_out())), seed).await;
    result.unwrap();
    let requests = model.requests.lock().unwrap();
    let held: Vec<usize> = requests.iter().map(|r| media(&r.messages).len()).collect();
    assert_eq!(held, [30, 15]);
    assert!(media(&requests[1].messages).iter().all(|name| name.starts_with("good new")));
}

/// With only the model's own words left, nothing more goes and its error is returned.
#[tokio::test]
async fn what_cannot_be_left_out_is_an_error() {
    let long = "w".repeat(MOST_TEXT);
    let seed = vec![
        Message::system("Be brief, and answer in English."),
        user(vec![Item::Small.block("a")]),
        Message::assistant(long),
        user(vec![Block::text("go on")]),
    ];
    let (result, model) = run(Arc::new(Chat::new(leaving_out())), seed).await;
    let kind = result.unwrap_err().kind();
    assert_eq!(kind, ErrorKind::Provider(ProviderErrorKind::ContextOverflow));
    let requests = model.requests.lock().unwrap();
    let texts: Vec<_> = requests.last().unwrap().messages.iter().map(|m| m.text()).collect();
    assert_eq!(
        (&*texts[0], &*texts[1], &*texts[3]),
        ("Be brief, and answer in English.", LEFT_OUT, "go on")
    );
}

/// A history many times too long is not refused once for each message.
#[tokio::test]
async fn many_texts_go_in_few_refusals() {
    let text = |i: usize| user(vec![Block::text(format!("{i:03}").repeat(20))]);
    let (result, model) =
        run(Arc::new(Chat::new(leaving_out())), (0..100).map(text).collect()).await;
    result.unwrap();
    let refused = model.refused.load(Ordering::SeqCst);
    assert!(refused <= 20, "refused {refused} times");
}

#[tokio::test]
async fn a_notice_is_worded_for_its_block_and_reason() {
    let notice = Notice::new(|block, kind| match block {
        Block::Document(document) => format!("{:?} {kind:?}", document.title.as_deref()),
        _ => format!("{} {kind:?}", block.tag()),
    });
    let turns = Turns { on_refused: OnRefused::LeaveOut(notice), ..turns() };
    let source = Source::Reference { reference: "damaged".into() };
    let titled = Block::Document(Document { title: Some("a.pdf".into()), source });
    let seed = vec![user(vec![titled, Item::Giant.block("a")])];
    let (result, model) = run(Arc::new(Chat::new(turns)), seed).await;
    result.unwrap();
    let requests = model.requests.lock().unwrap();
    let text = requests.last().unwrap().messages[0].text();
    assert_eq!(text, "Some(\"a.pdf\") UnreadableMedia\ntext ContextOverflow");
}
