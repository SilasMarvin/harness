//! The agent as a client sees it, over an in-memory pipe, with a scripted model.

use std::borrow::Cow;
use std::num::NonZeroU32;
use std::num::NonZeroUsize;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use acp::Client;
use acp::v1::ConnectionTo;
use acp::v1::schema as wire;
use acp::v1::schema::StopReason;
use agent_client_protocol as acp;
use async_trait::async_trait;
use futures::FutureExt;
use futures::StreamExt;
use futures::TryStreamExt;
use futures::stream::BoxStream;
use harness_core::Agent;
use harness_core::Block;
use harness_core::Delta;
use harness_core::Error;
use harness_core::Harness;
use harness_core::Journal;
use harness_core::Message;
use harness_core::ModelRequest;
use harness_core::Policy;
use harness_core::Provider;
use harness_core::ProviderError;
use harness_core::ProviderErrorKind;
use harness_core::ProviderEvent;
use harness_core::Role;
use harness_core::Session;
use harness_core::StopReason as ModelStop;
use harness_core::Usage;
use harness_core::text_content;
use harness_journal_sqlite::SqliteJournal;
use harness_middleware::Retry;
use harness_policies::Chat;
use harness_policies::OnMaxTokens;
use harness_policies::OnRefused;
use harness_policies::ServeEnd;
use harness_policies::Served;
use harness_policies::Service;
use harness_policies::Turns;
use harness_testing::EchoTool;
use harness_testing::PreservedThinking;
use harness_testing::ScriptedProvider;
use harness_testing::Step;
use serde_json::json;
use tempfile::TempDir;
use tokio::sync::oneshot;
use tokio::sync::watch;

use crate::server::Config;
use crate::server::serve;
use crate::session::ALLOW;
use crate::session::Permission;
use crate::session::REJECT;
use crate::session::stop;

/// What the client saw, in order.
#[derive(Clone, Default)]
struct Log(watch::Sender<Vec<String>>);

impl Log {
    fn push(&self, line: impl Into<String>) {
        self.0.send_modify(|lines| lines.push(line.into()));
    }

    /// Wait for a line that starts with `prefix`.
    async fn wait_for(&self, prefix: &str) {
        let seen = |lines: &Vec<String>| lines.iter().any(|line| line.starts_with(prefix));
        self.0.subscribe().wait_for(seen).await.unwrap();
    }

    /// The lines, with the pieces of streamed text joined.
    fn lines(&self) -> Vec<String> {
        let mut joined: Vec<String> = Vec::new();
        for line in self.0.borrow().iter() {
            match (joined.last_mut(), line.strip_prefix("agent: ")) {
                (Some(last), Some(more)) if last.starts_with("agent: ") => last.push_str(more),
                _ => joined.push(line.clone()),
            }
        }
        joined
    }
}

fn show(update: wire::SessionUpdate) -> String {
    let text = |content| match content {
        wire::ContentBlock::Text(text) => text.text,
        other => panic!("not text: {other:?}"),
    };
    match update {
        wire::SessionUpdate::UserMessageChunk(chunk) => format!("user: {}", text(chunk.content)),
        wire::SessionUpdate::AgentMessageChunk(chunk) => format!("agent: {}", text(chunk.content)),
        wire::SessionUpdate::ToolCall(call) => format!("{} {:?}", call.title, call.status),
        wire::SessionUpdate::ToolCallUpdate(call) => {
            let content = call.fields.content.unwrap_or_default().into_iter().map(|c| match c {
                wire::ToolCallContent::Content(content) => format!(": {}", text(content.content)),
                other => panic!("not content: {other:?}"),
            });
            format!("{:?}{}", call.fields.status.unwrap(), content.collect::<String>())
        }
        other => panic!("unexpected {other:?}"),
    }
}

/// How the user answers a permission request.
#[derive(Clone, Copy)]
enum User {
    Allows,
    Rejects,
    Dismisses,
    Refuses,
    Ignores,
}

type AgentConnection = ConnectionTo<acp::Agent>;

/// Serve `config` to a client that does `act` and then disconnects.
async fn client<T, F>(
    config: Config,
    user: User,
    log: &Log,
    act: impl FnOnce(AgentConnection) -> F + Send,
) -> T
where
    F: Future<Output = acp::Result<T>> + Send,
{
    let (ours, theirs) = acp::Channel::duplex();
    let agent = tokio::spawn(serve(config, theirs));
    let (updates, requests) = (log.clone(), log.clone());
    let client = Client
        .v1()
        .on_receive_notification(
            async move |notification: wire::SessionNotification, _| {
                updates.push(show(notification.update));
                Ok(())
            },
            acp::on_receive_notification!(),
        )
        .on_receive_request(
            async move |_: wire::RequestPermissionRequest, responder, cx: AgentConnection| {
                requests.push("permission?");
                let selected = |id: &'static str| {
                    wire::RequestPermissionOutcome::Selected(wire::SelectedPermissionOutcome::new(
                        id,
                    ))
                };
                let outcome = match user {
                    User::Allows => selected(ALLOW),
                    User::Rejects => selected(REJECT),
                    User::Dismisses => wire::RequestPermissionOutcome::Cancelled,
                    User::Refuses => {
                        return responder.respond_with_error(acp::Error::internal_error());
                    }
                    User::Ignores => {
                        return cx.spawn(async move {
                            let _unanswered = responder;
                            std::future::pending().await
                        });
                    }
                };
                responder.respond(wire::RequestPermissionResponse::new(outcome))
            },
            acp::on_receive_request!(),
        )
        .connect_with(ours, async |cx: AgentConnection| {
            let version = acp::schema::ProtocolVersion::V1;
            cx.send_request(wire::InitializeRequest::new(version)).block_task().await?;
            act(cx).await
        });
    // Far longer than a busy disk takes to sync what they write.
    let hang = Duration::from_secs(120);
    let result = tokio::time::timeout(hang, client).await;
    tokio::time::timeout(hang, agent).await.unwrap().unwrap().unwrap();
    result.expect("the client waits for something that never comes").unwrap()
}

async fn journal(dir: &TempDir) -> Arc<SqliteJournal> {
    let path = dir.path().join("journal.db");
    let second = Duration::from_secs(1);
    Arc::new(SqliteJournal::open(path, second, 5 * second).await.unwrap())
}

fn agent(provider: Arc<dyn Provider>) -> Agent {
    let turns = Turns {
        on_max_tokens: OnMaxTokens::Fail,
        max_turns: NonZeroU32::new(2),
        on_refused: OnRefused::Fail,
        max_tool_concurrency: NonZeroUsize::new(4).unwrap(),
    };
    let provider = Arc::new(PreservedThinking::new(provider));
    Agent::new(provider, Arc::new(Service::new(Arc::new(Chat::new(turns)))))
        .instructions("Be brief.")
        .tool(Arc::new(EchoTool))
}

/// Sessions on the journal in `dir`, whose model replies with `steps`.
async fn config(dir: &TempDir, steps: impl IntoIterator<Item = Step>) -> Config {
    let provider = Arc::new(ScriptedProvider::new(steps));
    Config {
        journal: journal(dir).await,
        agent: Box::new(move |_: &Path| Ok(agent(provider.clone()))),
        events: NonZeroUsize::new(4096).unwrap(),
    }
}

async fn new_session(cx: &AgentConnection) -> acp::Result<wire::SessionId> {
    let request = wire::NewSessionRequest::new("/work");
    Ok(cx.send_request(request).block_task().await?.session_id)
}

async fn load(cx: &AgentConnection, id: &wire::SessionId) -> acp::Result<()> {
    let request = wire::LoadSessionRequest::new(id.clone(), "/work");
    cx.send_request(request).block_task().await.map(drop)
}

async fn prompt(cx: &AgentConnection, id: &wire::SessionId, text: &str) -> acp::Result<StopReason> {
    let request = wire::PromptRequest::new(id.clone(), vec![text.into()]);
    Ok(cx.send_request(request).block_task().await?.stop_reason)
}

fn cancel(cx: &AgentConnection, id: &wire::SessionId) -> acp::Result<()> {
    cx.send_notification(wire::CancelNotification::new(id.clone()))
}

fn echo(text: &str) -> Step {
    Step::tool_use("t1", "echo", json!({ "text": text }))
}

#[tokio::test]
async fn a_turn_arrives_in_order_and_before_its_response() {
    let dir = tempfile::tempdir().unwrap();
    let steps = [
        echo("hi").text_before("Calling.").streamed(None),
        Step::text("It said hi.").streamed(None),
    ];
    let log = Log::default();
    client(config(&dir, steps).await, User::Allows, &log, |cx| async {
        let cx = cx;
        let id = new_session(&cx).await?;
        assert_eq!(prompt(&cx, &id, "call it").await?, StopReason::EndTurn);
        log.push("answered");
        Ok(())
    })
    .await;
    let turn = [
        "agent: Calling.",
        "echo Pending",
        "permission?",
        "InProgress",
        "Completed: echoed: hi",
        "agent: It said hi.",
        "answered",
    ];
    assert_eq!(log.lines(), turn);
}

#[tokio::test]
async fn a_call_the_user_does_not_allow_fails_and_the_turn_goes_on() {
    for user in [User::Rejects, User::Dismisses, User::Refuses] {
        let dir = tempfile::tempdir().unwrap();
        let log = Log::default();
        let steps = [echo("hi"), Step::text("As you wish.")];
        client(config(&dir, steps).await, user, &log, |cx| async move {
            let id = new_session(&cx).await?;
            assert_eq!(prompt(&cx, &id, "call it").await?, StopReason::EndTurn);
            Ok(())
        })
        .await;
        let failed = "Failed: the user did not allow this call";
        assert_eq!(log.lines(), ["echo Pending", "permission?", failed, "agent: As you wish."]);
    }
}

#[tokio::test]
async fn every_way_a_turn_ends_has_its_answer() {
    let dir = tempfile::tempdir().unwrap();
    let steps = [
        Step::text("Done."),
        Step::text("Cut").stop(ModelStop::MaxTokens),
        Step::text("No.").stop(ModelStop::Refusal),
        echo("one"),
        echo("two"),
        Step::error("overloaded"),
        Step::text("Back."),
    ];
    let log = Log::default();
    client(config(&dir, steps).await, User::Allows, &log, |cx| async move {
        let id = new_session(&cx).await?;
        assert_eq!(prompt(&cx, &id, "1").await?, StopReason::EndTurn);
        assert_eq!(prompt(&cx, &id, "2").await?, StopReason::MaxTokens);
        assert_eq!(prompt(&cx, &id, "3").await?, StopReason::Refusal);
        assert_eq!(prompt(&cx, &id, "4").await?, StopReason::MaxTurnRequests);
        let error = prompt(&cx, &id, "5").await.unwrap_err();
        assert!(error.data.unwrap().to_string().contains("overloaded"));
        assert_eq!(prompt(&cx, &id, "6").await?, StopReason::EndTurn);
        Ok(())
    })
    .await;
}

/// Asks the model once, and fails whatever comes of it.
struct GivesUp;

#[async_trait]
impl Policy for GivesUp {
    fn name(&self) -> Cow<'static, str> {
        "GivesUp".into()
    }

    async fn run(&self, session: &mut Session) -> harness_core::Result<Arc<Message>> {
        let delivery = session.recv().await?;
        session.push(Message::new(Role::User, delivery.content().to_vec())).await?;
        let request = session.build_request().await?;
        let _ = session.call(request).await;
        Err(Error::Failed("gave up".into()))
    }
}

#[tokio::test]
async fn a_prompt_whose_agent_finishes_fails_unless_it_was_cancelled() {
    for cancelled in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let reply = Step::text("Well");
        let reply = if cancelled { reply.stall_after(4) } else { reply };
        let provider = Arc::new(ScriptedProvider::new([reply]));
        let mut config = config(&dir, []).await;
        config.agent =
            Box::new(move |_: &Path| Ok(Agent::new(provider.clone(), Arc::new(GivesUp))));
        let log = Log::default();
        client(config, User::Allows, &log, |cx| async {
            let cx = cx;
            let id = new_session(&cx).await?;
            let turn = async { Ok(prompt(&cx, &id, "go").await) };
            let stop = async {
                log.wait_for("agent: ").await;
                if cancelled { cancel(&cx, &id) } else { Ok(()) }
            };
            match futures::try_join!(turn, stop)?.0 {
                Ok(stop) => assert_eq!((stop, cancelled), (StopReason::Cancelled, true)),
                Err(e) => assert!(!cancelled && e.data.unwrap().to_string().contains("gave up")),
            }
            prompt(&cx, &id, "go").await.expect_err("the agent has finished");
            Ok(())
        })
        .await;
    }
}

/// Fails as soon as it is given a prompt.
struct Fails;

#[async_trait]
impl Policy for Fails {
    fn name(&self) -> Cow<'static, str> {
        "Fails".into()
    }

    async fn run(&self, session: &mut Session) -> harness_core::Result<Arc<Message>> {
        let delivery = session.recv().await?;
        session.push(Message::new(Role::User, delivery.content().to_vec())).await?;
        Err(Error::Failed("no space left on the device".into()))
    }
}

#[tokio::test]
async fn a_session_whose_agent_failed_can_be_loaded_again() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = config(&dir, []).await;
    let failed = AtomicBool::new(false);
    config.agent = Box::new(move |_: &Path| {
        if !failed.swap(true, Ordering::SeqCst) {
            return Ok(Agent::new(Arc::new(ScriptedProvider::new([])), Arc::new(Fails)));
        }
        Ok(agent(Arc::new(ScriptedProvider::new([Step::text("Hello."), Step::text("Back.")]))))
    });
    let log = Log::default();
    let loaded = client(config, User::Allows, &log, |cx| async {
        let cx = cx;
        let id = new_session(&cx).await?;
        prompt(&cx, &id, "go").await.expect_err("the agent failed");
        prompt(&cx, &id, "again").await.expect_err("the agent has finished");
        Ok(load(&cx, &id).await)
    })
    .await;
    assert!(loaded.is_ok(), "{loaded:?}");
}

#[tokio::test]
async fn a_session_whose_journal_failed_ends_its_turn_and_can_be_loaded_again() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.db");
    let mut config = config(&dir, [Step::text("Back.")]).await;
    let (poll, busy) = (Duration::from_secs(1), Duration::from_millis(50));
    config.journal = Arc::new(SqliteJournal::open(&path, poll, busy).await.unwrap());
    let log = Log::default();
    client(config, User::Allows, &log, |cx| async {
        let cx = cx;
        let id = new_session(&cx).await?;
        let other = rusqlite::Connection::open(&path).unwrap();
        other.execute_batch("BEGIN IMMEDIATE").unwrap();
        prompt(&cx, &id, "go").await.expect_err("the journal cannot be written");
        other.execute_batch("ROLLBACK").unwrap();
        load(&cx, &id).await?;
        assert_eq!(prompt(&cx, &id, "again").await?, StopReason::EndTurn);
        Ok(())
    })
    .await;
    assert_eq!(log.lines(), ["agent: Back."]);
}

#[tokio::test]
async fn a_cancel_stops_the_turn_and_the_session_goes_on() {
    for (first, until) in
        [(Step::text("A long answer").stall_after(6), "agent: "), (echo("hi"), "permission?")]
    {
        let dir = tempfile::tempdir().unwrap();
        let log = Log::default();
        let steps = [first, Step::text("Again.")];
        client(config(&dir, steps).await, User::Ignores, &log, |cx| async {
            let cx = cx;
            let id = new_session(&cx).await?;
            let turn = async { prompt(&cx, &id, "go").await };
            let stop = async {
                log.wait_for(until).await;
                cancel(&cx, &id)
            };
            let (stopped, _) = futures::try_join!(turn, stop)?;
            assert_eq!(stopped, StopReason::Cancelled);
            log.push("cancelled");
            assert_eq!(prompt(&cx, &id, "again").await?, StopReason::EndTurn);
            Ok(())
        })
        .await;
        let lines = log.lines();
        assert_eq!(lines[lines.len() - 2..], ["cancelled", "agent: Again."]);
        if until == "permission?" {
            assert_eq!(lines[..3], ["echo Pending", "permission?", "Failed: cancelled"]);
        }
    }
}

/// Cancels at many points of the way a prompt takes to its agent, the first of them before the
/// agent can have received it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cancel_right_behind_its_prompt_is_not_lost() {
    const ROUNDS: usize = 24;
    let dir = tempfile::tempdir().unwrap();
    let steps = (0..ROUNDS).map(|_| Step::text("never finished").stall_after(2));
    let config = config(&dir, steps).await;
    client(config, User::Allows, &Log::default(), |cx| async move {
        let id = new_session(&cx).await?;
        for round in 0..ROUNDS {
            let request = wire::PromptRequest::new(id.clone(), vec!["go".into()]);
            let turn = cx.send_request(request);
            for _ in 0..round {
                tokio::task::yield_now().await;
            }
            cancel(&cx, &id)?;
            let stopped = turn.block_task().await?.stop_reason;
            assert_eq!(stopped, StopReason::Cancelled, "round {round}");
        }
        Ok(())
    })
    .await;
}

/// Streams [`WORDS`] a character at a time, as a reply of two blocks: the first with others running
/// in between, and the second all at once. After each it is quiet long enough for a follower to
/// handle what it was sent.
struct Trickles;

const WORDS: [&str; 2] = ["Many small pieces, ", "and many more of them at once."];

impl Provider for Trickles {
    fn model(&self) -> &str {
        "trickles"
    }

    fn complete(&self, _: ModelRequest) -> BoxStream<'static, ProviderEvent> {
        let quiet = || tokio::time::sleep(Duration::from_millis(20));
        let pieces = WORDS.iter().enumerate().flat_map(|(block, words)| {
            words.chars().enumerate().map(move |(i, piece)| (block, i, piece))
        });
        let pieces = futures::stream::iter(pieces).then(move |(block, i, piece)| async move {
            match (block, i) {
                (_, 0) => quiet().await,
                (0, _) => tokio::task::yield_now().await,
                _ => {}
            }
            ProviderEvent::Delta(Delta::Text(piece.into()))
        });
        let content = WORDS.map(Block::text).to_vec();
        let (stop, usage) = (ModelStop::EndTurn, Usage::default());
        let done = quiet().map(move |()| ProviderEvent::Done { content, stop, usage });
        pieces.chain(done.into_stream()).boxed()
    }
}

/// Every session's follower has room for few events or many, and the other sessions' agents fill
/// it.
#[tokio::test]
async fn a_follower_that_lags_loses_nothing() {
    const TURNS: usize = 2;
    for (sessions, room) in [(1, 8), (4, 1), (4, 4096)] {
        let dir = tempfile::tempdir().unwrap();
        let mut config = config(&dir, []).await;
        config.agent = Box::new(|_: &Path| Ok(agent(Arc::new(Trickles))));
        config.events = NonZeroUsize::new(room).unwrap();
        let log = Log::default();
        client(config, User::Allows, &log, |cx| async move {
            let session = async || {
                let id = new_session(&cx).await?;
                for _ in 0..TURNS {
                    assert_eq!(prompt(&cx, &id, "go").await?, StopReason::EndTurn);
                }
                acp::Result::Ok(())
            };
            futures::future::try_join_all((0..sessions).map(|_| session())).await
        })
        .await;
        let seen: usize = log.0.borrow().iter().map(|line| line.len() - "agent: ".len()).sum();
        assert_eq!(seen, sessions * TURNS * WORDS.concat().len(), "with room for {room} events");
    }
}

/// Streams part of a reply and fails, then replies. A moment passes before each event, as over a
/// network.
struct FailsOnce(AtomicUsize);

impl Provider for FailsOnce {
    fn model(&self) -> &str {
        "fails once"
    }

    fn complete(&self, _: ModelRequest) -> BoxStream<'static, ProviderEvent> {
        let text = |text: &str| ProviderEvent::Delta(Delta::Text(text.into()));
        let events = match self.0.fetch_add(1, Ordering::SeqCst) {
            0 => {
                let error = ProviderError::new(ProviderErrorKind::Overloaded, "the stream broke");
                vec![text("Par"), text("tial"), ProviderEvent::Error(error)]
            }
            _ => vec![
                text("Hello, "),
                text("world."),
                ProviderEvent::Done {
                    content: vec![Block::text("Hello, world.")],
                    stop: ModelStop::EndTurn,
                    usage: Usage::default(),
                },
            ],
        };
        futures::stream::iter(events)
            .then(|event| async {
                tokio::time::sleep(Duration::from_millis(100)).await;
                event
            })
            .boxed()
    }
}

#[tokio::test]
async fn a_reply_after_a_call_that_failed_midway_is_sent_once() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = config(&dir, []).await;
    let provider = Arc::new(FailsOnce(AtomicUsize::new(0)));
    config.agent = Box::new(move |_: &Path| Ok(agent(provider.clone())));
    let log = Log::default();
    client(config, User::Allows, &log, |cx| async {
        let cx = cx;
        let id = new_session(&cx).await?;
        assert!(prompt(&cx, &id, "go").await.is_err());
        log.push("failed");
        assert_eq!(prompt(&cx, &id, "again").await?, StopReason::EndTurn);
        Ok(())
    })
    .await;
    assert_eq!(log.lines(), ["agent: Partial", "failed", "agent: Hello, world."]);
}

#[tokio::test]
async fn a_reply_after_an_attempt_that_failed_midway_is_sent_once() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = config(&dir, []).await;
    let provider = Arc::new(FailsOnce(AtomicUsize::new(0)));
    config.agent = Box::new(move |_: &Path| {
        let (attempts, wait) = (NonZeroU32::new(2).unwrap(), Duration::from_millis(1));
        let retry = Retry::new(attempts, wait, wait);
        Ok(agent(provider.clone()).layer_model(Arc::new(retry)))
    });
    let log = Log::default();
    client(config, User::Allows, &log, |cx| async move {
        let id = new_session(&cx).await?;
        assert_eq!(prompt(&cx, &id, "go").await?, StopReason::EndTurn);
        Ok(())
    })
    .await;
    assert_eq!(log.lines(), ["agent: PartialHello, world."]);
}

#[tokio::test]
async fn a_loaded_session_replays_its_conversation_and_goes_on() {
    let dir = tempfile::tempdir().unwrap();
    let steps = [echo("hi").text_before("Calling."), Step::text("Done.")];
    let first = client(config(&dir, steps).await, User::Allows, &Log::default(), |cx| async move {
        let id = new_session(&cx).await?;
        prompt(&cx, &id, "call it").await?;
        Ok(id)
    })
    .await;

    let log = Log::default();
    client(config(&dir, [Step::text("More.")]).await, User::Allows, &log, |cx| async {
        let cx = cx;
        load(&cx, &first).await?;
        log.push("loaded");
        assert_eq!(prompt(&cx, &first, "and?").await?, StopReason::EndTurn);
        Ok(())
    })
    .await;
    let conversation = [
        "user: call it",
        "agent: Calling.",
        "echo Pending",
        "Completed: echoed: hi",
        "agent: Done.",
        "loaded",
        "agent: More.",
    ];
    assert_eq!(log.lines(), conversation);
}

/// A session whose client disconnected while its user was being asked about a call.
async fn left_asking(dir: &TempDir) -> wire::SessionId {
    let log = Log::default();
    client(config(dir, [echo("hi")]).await, User::Ignores, &log, |cx| async {
        let cx = cx;
        let id = new_session(&cx).await?;
        let request = wire::PromptRequest::new(id.clone(), vec!["call it".into()]);
        let _unanswered = cx.send_request(request);
        log.wait_for("permission?").await;
        Ok(id)
    })
    .await
}

#[tokio::test]
async fn a_permission_request_pending_at_a_disconnect_is_made_again() {
    let dir = tempfile::tempdir().unwrap();
    let id = left_asking(&dir).await;
    let log = Log::default();
    let steps = [Step::text("It said hi."), Step::text("More.")];
    client(config(&dir, steps).await, User::Allows, &log, |cx| async {
        let cx = cx;
        load(&cx, &id).await?;
        log.push("loaded");
        // Its answer waits for the turn it finds under way.
        assert_eq!(prompt(&cx, &id, "and?").await?, StopReason::EndTurn);
        log.push("answered");
        Ok(())
    })
    .await;
    let conversation = [
        "user: call it",
        "echo Pending",
        "loaded",
        "permission?",
        "InProgress",
        "Completed: echoed: hi",
        "agent: It said hi.More.",
        "answered",
    ];
    assert_eq!(log.lines(), conversation);
}

/// The turn a loaded session goes on with has no prompt in this process, and stops all the same,
/// with a prompt that waits behind it.
#[tokio::test]
async fn a_cancel_stops_the_turn_a_loaded_session_goes_on_with() {
    for behind in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let id = left_asking(&dir).await;
        let log = Log::default();
        let config = config(&dir, [Step::text("Again.")]).await;
        client(config, User::Ignores, &log, |cx| async {
            let cx = cx;
            load(&cx, &id).await?;
            log.wait_for("permission?").await;
            let request = wire::PromptRequest::new(id.clone(), vec!["and?".into()]);
            let waiting = behind.then(|| cx.send_request(request));
            cancel(&cx, &id)?;
            log.wait_for("Failed: cancelled").await;
            if let Some(waiting) = waiting {
                assert_eq!(waiting.block_task().await?.stop_reason, StopReason::Cancelled);
            }
            assert_eq!(prompt(&cx, &id, "again").await?, StopReason::EndTurn);
            Ok(())
        })
        .await;
        assert_eq!(log.lines().last().unwrap(), "agent: Again.");
    }
}

/// The harness refuses to interrupt a delivery to an earlier run, and `stop` still stops the turn
/// if the resumed agent goes on with it.
#[tokio::test]
async fn a_delivery_from_before_a_resume_cannot_be_interrupted_by_name() {
    let dir = tempfile::tempdir().unwrap();
    let journal = journal(&dir).await;
    let harness = Harness::builder(journal.clone()).build();
    let mut events = harness.subscribe(NonZeroUsize::new(64).unwrap());
    let stalls = || Arc::new(ScriptedProvider::new([Step::text("never").stall_after(2)]));
    let is_text = |event: &harness_core::Event| matches!(event, harness_core::Event::TextDelta(_));
    let handle = harness.spawn(agent(stalls())).execute().await.unwrap();
    let delivery = harness.endpoint().send(handle.id(), text_content("go")).unwrap();
    while !is_text(&events.next().await.unwrap()) {}
    harness.shutdown().await;

    let harness = Harness::builder(journal.clone()).build();
    let mut events = harness.subscribe(NonZeroUsize::new(64).unwrap());
    let handle = harness.resume(handle.id(), agent(stalls())).execute().await.unwrap();
    while !is_text(&events.next().await.unwrap()) {}
    let refused = handle.interrupt_delivery(delivery, None).await;
    assert!(matches!(refused, Err(Error::Failed(_))), "{refused:?}");
    stop(&handle, Some(delivery));
    handle.close_inbox();
    tokio::time::timeout(Duration::from_secs(10), handle.join()).await.unwrap().unwrap();
    harness.shutdown().await;

    let records: Vec<_> = journal.load(handle.id()).try_collect().await.unwrap();
    let served: Vec<Served> = records.iter().filter_map(|r| r.custom()?.ok()).collect();
    assert_eq!(served, [Served { deliveries: vec![delivery], end: ServeEnd::Interrupted }]);
}

#[tokio::test]
async fn the_user_is_not_asked_about_a_call_that_was_stopped() {
    let dir = tempfile::tempdir().unwrap();
    let harness = Harness::builder(journal(&dir).await).build();
    let agent = agent(Arc::new(ScriptedProvider::new([])));
    let handle = harness.spawn(agent).execute().await.unwrap();
    let asks = Permission::default().asks;
    let (waiting, _answered) = oneshot::channel();
    let (stopped, _) = oneshot::channel();
    asks.lock().extend([("waiting".to_owned(), waiting), ("stopped".to_owned(), stopped)]);
    let session = crate::session::Session::new(handle, asks);
    assert!(session.ask("waiting").is_some());
    assert!(session.ask("stopped").is_none());
    harness.shutdown().await;
}

#[tokio::test]
async fn what_the_agent_cannot_do_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let log = Log::default();
    client(config(&dir, [Step::text("Hi.")]).await, User::Allows, &log, |cx| async move {
        let id = new_session(&cx).await?;
        prompt(&cx, &id, "hello").await?;
        load(&cx, &id).await.expect_err("the session is open");
        load(&cx, &"none".to_owned().into()).await.expect_err("no such session");
        let unknown = harness_core::AgentId::new().to_string().into();
        load(&cx, &unknown).await.expect_err("no such session");
        prompt(&cx, &unknown, "go").await.expect_err("no such session");
        cancel(&cx, &unknown)?;

        let server = wire::McpServer::Stdio(wire::McpServerStdio::new("files", "files-mcp"));
        let request = wire::NewSessionRequest::new("/work").mcp_servers(vec![server]);
        cx.send_request(request).block_task().await.expect_err("an MCP server");
        let image = wire::ContentBlock::Image(wire::ImageContent::new("", "image/png"));
        let request = wire::PromptRequest::new(id.clone(), vec![image]);
        cx.send_request(request).block_task().await.expect_err("an image");
        Ok(())
    })
    .await;
    assert_eq!(log.lines(), ["agent: Hi."], "nothing is replayed to an open session");
}
