//! The protocol's requests, each answered from the session it names.

use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::path::Path;
use std::sync::Arc;

use acp::Client;
use acp::v1::ConnectionTo;
use acp::v1::Responder;
use acp::v1::schema as wire;
use agent_client_protocol as acp;
use harness_core::Agent;
use harness_core::AgentId;
use harness_core::Block;
use harness_core::Content;
use harness_core::Endpoint;
use harness_core::Events;
use harness_core::Harness;
use harness_journal_sqlite::SqliteJournal;
use parking_lot::Mutex;

use crate::follow::Follower;
use crate::follow::replay;
use crate::session::Permission;
use crate::session::Session;

/// Makes the agent of a session in a directory. Its policy is a
/// [`Service`](harness_policies::Service).
pub type MakeAgent = Box<dyn Fn(&Path) -> anyhow::Result<Agent> + Send + Sync>;

pub struct Config {
    pub journal: Arc<SqliteJournal>,
    pub agent: MakeAgent,
    /// How many events may wait for a session's [`Follower`] before it lags.
    pub events: NonZeroUsize,
}

struct Server {
    config: Config,
    harness: Harness,
    /// Sends the prompts.
    client: Endpoint,
    sessions: Mutex<HashMap<wire::SessionId, Arc<Session>>>,
}

/// Serve ACP on `transport` until the client disconnects.
pub async fn serve(config: Config, transport: impl acp::ConnectTo<acp::Agent>) -> acp::Result<()> {
    let harness = Harness::builder(config.journal.clone()).build();
    let client = harness.endpoint();
    let server = Arc::new(Server { config, harness, client, sessions: Mutex::default() });
    let (new, load, prompt, cancel) =
        (server.clone(), server.clone(), server.clone(), server.clone());
    let served = acp::Agent
        .v1()
        .on_receive_request(
            async move |_: wire::InitializeRequest, responder, _| {
                let capabilities = wire::AgentCapabilities::new().load_session(true);
                let version = acp::schema::ProtocolVersion::V1;
                responder.respond(
                    wire::InitializeResponse::new(version).agent_capabilities(capabilities),
                )
            },
            acp::on_receive_request!(),
        )
        .on_receive_request(
            async move |req: wire::NewSessionRequest, responder, client: ConnectionTo<Client>| {
                match new.open(&client, None, &req.cwd, &req.mcp_servers).await {
                    Ok((follower, events)) => {
                        responder.respond(wire::NewSessionResponse::new(follower.session.id()))?;
                        client.spawn(new.clone().follow(follower, events))
                    }
                    Err(e) => responder.respond_with_error(e),
                }
            },
            acp::on_receive_request!(),
        )
        .on_receive_request(
            async move |req: wire::LoadSessionRequest, responder, client: ConnectionTo<Client>| {
                match load.open(&client, Some(req.session_id), &req.cwd, &req.mcp_servers).await {
                    // The client knows the session once it has the response, so what the agent does
                    // next follows it.
                    Ok((follower, events)) => {
                        responder.respond(wire::LoadSessionResponse::new())?;
                        client.spawn(load.clone().follow(follower, events))
                    }
                    Err(e) => responder.respond_with_error(e),
                }
            },
            acp::on_receive_request!(),
        )
        .on_receive_request(
            async move |req: wire::PromptRequest, responder, _| prompt.prompt(req, responder),
            acp::on_receive_request!(),
        )
        .on_receive_notification(
            async move |notification: wire::CancelNotification, _| {
                if let Ok(session) = cancel.session(&notification.session_id) {
                    session.cancel();
                }
                Ok(())
            },
            acp::on_receive_notification!(),
        )
        .connect_to(transport)
        .await;
    server.harness.shutdown().await;
    served
}

impl Server {
    /// Start the agent of a new session, or replay the session `load` and resume its agent.
    /// Returns what follows the agent, and the events to follow.
    async fn open(
        &self,
        client: &ConnectionTo<Client>,
        load: Option<wire::SessionId>,
        cwd: &Path,
        mcp_servers: &[wire::McpServer],
    ) -> acp::Result<(Follower, Events)> {
        if !mcp_servers.is_empty() {
            return Err(acp::Error::invalid_params().data("MCP servers are not supported"));
        }
        let permission = Permission::default();
        let asks = permission.asks.clone();
        let agent = (self.config.agent)(cwd)
            .map_err(failed)?
            .layer_tool(Arc::new(permission))
            .keep_parked_calls();
        let journal = self.config.journal.clone();
        let events = self.harness.subscribe(self.config.events);
        let (handle, position) = match load {
            None => {
                let handle = self.harness.spawn(agent).execute().await.map_err(failed)?;
                let position = replay(client, &journal, handle.id()).await?;
                (handle, position)
            }
            Some(session) => {
                if self.session(&session).is_ok() {
                    return Err(acp::Error::invalid_params().data("the session is open"));
                }
                let id: AgentId = session.0.parse().map_err(|_| unknown_session())?;
                let position = replay(client, &journal, id).await?;
                (self.harness.resume(id, agent).execute().await.map_err(failed)?, position)
            }
        };
        let session = Arc::new(Session::new(handle, asks));
        self.sessions.lock().insert(session.id(), session.clone());
        let client = client.clone();
        let (streaming, streamed) = (None, String::new());
        Ok((Follower { session, client, journal, position, streaming, streamed }, events))
    }

    /// Follow a session's agent until it finishes. The session is then closed, so that it can be
    /// loaded again.
    async fn follow(self: Arc<Self>, follower: Follower, events: Events) -> acp::Result<()> {
        let session = follower.session.clone();
        follower.run(events).await?;
        let error = session.finished().await;
        // Before the client learns that the agent finished.
        self.sessions.lock().remove(&session.id());
        session.fail(error)
    }

    fn session(&self, id: &wire::SessionId) -> acp::Result<Arc<Session>> {
        self.sessions.lock().get(id).cloned().ok_or_else(unknown_session)
    }

    /// Send a prompt to its session's agent. The session's [`Follower`] answers it.
    fn prompt(
        &self,
        req: wire::PromptRequest,
        responder: Responder<wire::PromptResponse>,
    ) -> acp::Result<()> {
        let sent = self.session(&req.session_id).and_then(|s| Ok((s, content(req.prompt)?)));
        match sent {
            Ok((session, content)) => session.prompt(&self.client, content, responder),
            Err(e) => responder.respond_with_error(e),
        }
    }
}

fn content(prompt: Vec<wire::ContentBlock>) -> acp::Result<Content> {
    let block = |block| match block {
        wire::ContentBlock::Text(text) => Ok(Block::text(text.text)),
        wire::ContentBlock::ResourceLink(link) => {
            Ok(Block::text(format!("[{}]({})", link.name, link.uri)))
        }
        _ => Err(acp::Error::invalid_params().data("only text and resource links are supported")),
    };
    prompt.into_iter().map(block).collect()
}

fn unknown_session() -> acp::Error {
    acp::Error::invalid_params().data("unknown session")
}

pub fn failed(error: impl std::fmt::Display) -> acp::Error {
    acp::Error::internal_error().data(error.to_string())
}
