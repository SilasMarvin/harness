//! What a session's agent does, as the updates its client gets.
//!
//! The journal holds everything but the text of a reply as it streams, so a [`Follower`] sends what
//! the journal says, in its order, and takes from its subscription only that text and when to read
//! on. An event a slow follower loses is then one it reads a little later.

use std::pin::pin;
use std::sync::Arc;

use acp::Client;
use acp::v1::ConnectionTo;
use acp::v1::schema as wire;
use agent_client_protocol as acp;
use futures::StreamExt;
use harness_core::AgentId;
use harness_core::Block;
use harness_core::Event;
use harness_core::Events;
use harness_core::Journal;
use harness_core::JournalRead;
use harness_core::Message;
use harness_core::Record;
use harness_core::Role;
use harness_core::render_text;
use harness_journal_sqlite::SqliteJournal;
use harness_policies::Served;

use crate::server::failed;
use crate::session::ALLOW;
use crate::session::PermissionAsked;
use crate::session::REJECT;
use crate::session::Session;

/// How much of an agent's conversation the client has.
#[derive(Default)]
pub struct Position {
    /// The first journal record to read next.
    next: u64,
    /// How many replies came before it.
    turns: u32,
}

/// Send `client` the conversation of `agent` so far.
pub async fn replay(
    client: &ConnectionTo<Client>,
    journal: &SqliteJournal,
    agent: AgentId,
) -> acp::Result<Position> {
    let mut position = Position::default();
    let mut records = journal.load(agent);
    while let Some(record) = records.next().await {
        let record = record.map_err(failed)?;
        position.next = record.seq + 1;
        if let Event::MessageAppended(appended) = &*record.event {
            position.turns += u32::from(appended.message.role == Role::Assistant);
            for update in updates(&appended.message, "") {
                send(client, agent, update)?;
            }
        }
    }
    Ok(position)
}

/// Sends the client what a session's agent does.
pub struct Follower {
    pub session: Arc<Session>,
    pub client: ConnectionTo<Client>,
    pub journal: Arc<SqliteJournal>,
    pub position: Position,
    /// The model call whose text is being streamed.
    pub streaming: Option<u64>,
    /// What the client has of the text of the attempt being streamed.
    pub streamed: String,
}

impl Follower {
    /// Follow the agent until it finishes. `events` began before the agent did anything the client
    /// does not have.
    pub async fn run(mut self, mut events: Events) -> acp::Result<()> {
        let session = self.session.clone();
        let agent = session.agent();
        // An agent whose journal failed publishes no event as it finishes.
        let mut finished = pin!(session.finished());
        loop {
            let event = tokio::select! {
                Some(event) = events.next() => event,
                _ = &mut finished => break,
            };
            if event.agent().is_some_and(|of| of != agent) {
                continue;
            }
            match &*event {
                Event::Lagged(_) => {
                    // The text would have a hole. The journal has the whole reply once it is over.
                    self.streaming = None;
                    self.read_on().await?;
                }
                Event::ModelCallStarted(call) => {
                    // The journal is ahead of the events: it may have had this call's reply.
                    let ahead = call.turn.is_none_or(|turn| turn <= self.position.turns);
                    self.streaming = (!ahead).then_some(call.call);
                }
                // The reply is this attempt's, whatever one that failed streamed.
                Event::ModelAttemptStarted(attempt) if self.streaming == Some(attempt.call) => {
                    self.streamed.clear();
                }
                Event::TextDelta(delta) if self.streaming == Some(delta.call) => {
                    self.streamed.push_str(&delta.text);
                    self.send(agent_text(&delta.text))?;
                }
                event if event.is_durable() => self.read_on().await?,
                _ => {}
            }
        }
        self.read_on().await
    }

    /// Send what the journal has gained.
    async fn read_on(&mut self) -> acp::Result<()> {
        let mut records = self.journal.scan(self.position.next);
        while let Some(record) = records.next().await {
            let record = record.map_err(failed)?;
            self.position.next = record.seq + 1;
            if record.event.agent() == Some(self.session.agent()) {
                self.show(&record)?;
            }
        }
        Ok(())
    }

    fn show(&mut self, record: &Record) -> acp::Result<()> {
        match &*record.event {
            // The client has the prompt it sent.
            Event::MessageAppended(appended) if appended.message.role != Role::User => {
                for update in updates(&appended.message, &self.streamed) {
                    self.send(update)?;
                }
                if appended.message.role == Role::Assistant {
                    self.position.turns += 1;
                    self.streaming = None;
                    self.streamed.clear();
                }
                Ok(())
            }
            _ => {
                if let Some(asked) = record.custom::<PermissionAsked>() {
                    self.ask(&asked.map_err(failed)?.tool_use)
                } else if let Some(served) = record.custom::<Served>() {
                    self.session.served(served.map_err(failed)?)
                } else {
                    Ok(())
                }
            }
        }
    }

    /// Ask the user whether the call `tool_use` may run, unless it was stopped since.
    fn ask(&self, tool_use: &str) -> acp::Result<()> {
        let Some(answer) = self.session.ask(tool_use) else { return Ok(()) };
        let call = |fields| wire::ToolCallUpdate::new(tool_use.to_owned(), fields);
        let request = wire::RequestPermissionRequest::new(
            self.session.id(),
            call(wire::ToolCallUpdateFields::new()),
            vec![
                wire::PermissionOption::new(ALLOW, "Allow", wire::PermissionOptionKind::AllowOnce),
                wire::PermissionOption::new(
                    REJECT,
                    "Reject",
                    wire::PermissionOptionKind::RejectOnce,
                ),
            ],
        );
        let running =
            call(wire::ToolCallUpdateFields::new().status(wire::ToolCallStatus::InProgress));
        let (client, agent) = (self.client.clone(), self.session.agent());
        let asked = self.client.send_request(request);
        self.client.spawn(async move {
            let allowed = match asked.block_task().await.map(|response| response.outcome) {
                Ok(wire::RequestPermissionOutcome::Selected(option)) => {
                    &*option.option_id.0 == ALLOW
                }
                Ok(_) => false,
                Err(e) if disconnected(&e) => return Ok(()),
                Err(_) => false,
            };
            if allowed && !answer.is_closed() {
                send(&client, agent, wire::SessionUpdate::ToolCallUpdate(running))?;
            }
            // The call was stopped if nothing receives this.
            let _ = answer.send(allowed);
            Ok(())
        })
    }

    fn send(&self, update: wire::SessionUpdate) -> acp::Result<()> {
        send(&self.client, self.session.agent(), update)
    }
}

/// Whether a request failed because the client left, rather than because it refused.
fn disconnected(error: &acp::Error) -> bool {
    acp::is_incoming_transport_closed(error) || acp::is_connection_terminated(error)
}

fn send(
    client: &ConnectionTo<Client>,
    agent: AgentId,
    update: wire::SessionUpdate,
) -> acp::Result<()> {
    client.send_notification(wire::SessionNotification::new(agent.to_string(), update))
}

/// The updates that show `message` to a client that has `streamed` of its text.
fn updates(message: &Message, streamed: &str) -> Vec<wire::SessionUpdate> {
    match message.role {
        Role::System => Vec::new(),
        Role::User => {
            let chunk = wire::ContentChunk::new(message.text().into());
            vec![wire::SessionUpdate::UserMessageChunk(chunk)]
        }
        Role::Assistant => {
            // As it streams, with nothing between the blocks.
            let text: String =
                message.content.iter().filter_map(Block::as_text).map(|t| &*t.text).collect();
            let rest = text.strip_prefix(streamed).unwrap_or(&text);
            let said = (!rest.is_empty()).then(|| agent_text(rest));
            let calls = message.tool_uses().into_iter().map(|call| {
                wire::SessionUpdate::ToolCall(
                    wire::ToolCall::new(call.id.clone(), call.name.clone())
                        .kind(kind(&call.name))
                        .raw_input(call.input.clone()),
                )
            });
            said.into_iter().chain(calls).collect()
        }
        Role::Tool => {
            let results = message.content.iter().filter_map(Block::as_tool_result);
            results
                .map(|result| {
                    let fields = wire::ToolCallUpdateFields::new()
                        .status(match result.is_error {
                            true => wire::ToolCallStatus::Failed,
                            false => wire::ToolCallStatus::Completed,
                        })
                        .content(vec![render_text(&result.content).into()]);
                    wire::SessionUpdate::ToolCallUpdate(wire::ToolCallUpdate::new(
                        result.id.clone(),
                        fields,
                    ))
                })
                .collect()
        }
    }
}

fn agent_text(text: &str) -> wire::SessionUpdate {
    wire::SessionUpdate::AgentMessageChunk(wire::ContentChunk::new(text.into()))
}

fn kind(tool: &str) -> wire::ToolKind {
    match tool {
        "read_file" => wire::ToolKind::Read,
        "write_file" | "edit" => wire::ToolKind::Edit,
        "bash" => wire::ToolKind::Execute,
        _ => wire::ToolKind::Other,
    }
}
