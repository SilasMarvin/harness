//! What a client is shown when a model call fails with part of its reply streamed, and what a
//! session whose agent finished still does.

#[allow(dead_code)]
#[path = "../src/follow.rs"]
mod follow;
#[allow(dead_code)]
#[path = "../src/server.rs"]
mod server;
#[allow(dead_code)]
#[path = "../src/session.rs"]
mod session;

use std::borrow::Cow;
use std::num::NonZeroU32;
use std::num::NonZeroUsize;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use acp::Client;
use acp::v1::ConnectionTo;
use acp::v1::schema as wire;
use acp::v1::schema::StopReason;
use agent_client_protocol as acp;
use async_trait::async_trait;
use futures::StreamExt;
use futures::stream::BoxStream;
use harness_core::Agent;
use harness_core::Block;
use harness_core::Delta;
use harness_core::Error;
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
use harness_journal_sqlite::SqliteJournal;
use harness_policies::Chat;
use harness_policies::OnMaxTokens;
use harness_policies::Service;
use harness_policies::Turns;
use harness_testing::EchoTool;
use harness_testing::ScriptedProvider;
use harness_testing::Step;
use tempfile::TempDir;
use tokio::sync::watch;

use crate::server::Config;
use crate::server::serve;
use crate::session::ALLOW;
use crate::session::REJECT;

/// What the client saw, in order.
#[derive(Clone, Default)]
struct Log(watch::Sender<Vec<String>>);

impl Log {
    fn push(&self, line: impl Into<String>) {
        self.0.send_modify(|lines| lines.push(line.into()));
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
#[allow(dead_code)]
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
    let result = tokio::time::timeout(Duration::from_secs(20), client).await;
    tokio::time::timeout(Duration::from_secs(10), agent).await.unwrap().unwrap().unwrap();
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
        max_tool_concurrency: NonZeroUsize::new(4).unwrap(),
    };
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

/// Streams part of a reply and fails, then replies. A moment passes before each event, as over a
/// network.
struct FailsOnce(std::sync::atomic::AtomicUsize);

impl Provider for FailsOnce {
    fn model(&self) -> &str {
        "fails once"
    }

    fn complete(&self, _: ModelRequest) -> BoxStream<'static, ProviderEvent> {
        let text = |text: &str| ProviderEvent::Delta(Delta::Text(text.into()));
        let events = match self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
            0 => {
                let error = ProviderError::new(ProviderErrorKind::Other, "the stream broke");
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
    let provider = Arc::new(FailsOnce(Default::default()));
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

/// Fails as soon as it is given a prompt, as an agent does whose journal cannot be written.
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
    let failed = std::sync::atomic::AtomicBool::new(false);
    config.agent = Box::new(move |_: &Path| {
        if !failed.swap(true, std::sync::atomic::Ordering::SeqCst) {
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
