//! What a session's agent does, as the updates its client gets.
//!
//! [`Follow`] yields the agent's records and the text of a reply as it streams, and a [`Follower`]
//! turns each into the updates that show it.

use std::sync::Arc;

use acp::Client;
use acp::v1::ConnectionTo;
use acp::v1::schema as wire;
use agent_client_protocol as acp;
use futures::StreamExt;
use harness_core::AgentId;
use harness_core::Block;
use harness_core::Delta;
use harness_core::Event;
use harness_core::Journal;
use harness_core::Message;
use harness_core::Record;
use harness_core::Role;
use harness_core::render_text;
use harness_follow::Follow;
use harness_follow::Followed;
use harness_journal_sqlite::SqliteJournal;
use harness_policies::Served;

use crate::server::failed;
use crate::session::ALLOW;
use crate::session::PermissionAsked;
use crate::session::REJECT;
use crate::session::Session;

/// Send `client` the conversation of `agent` so far. Returns the sequence its next record has at
/// least.
pub async fn replay(
    client: &ConnectionTo<Client>,
    journal: &SqliteJournal,
    agent: AgentId,
) -> acp::Result<u64> {
    let mut next = 0;
    let mut records = journal.load(agent);
    while let Some(record) = records.next().await {
        let record = record.map_err(failed)?;
        next = record.seq + 1;
        if let Event::MessageAppended(appended) = &*record.event {
            for update in updates(&appended.message, "") {
                send(client, agent, update)?;
            }
        }
    }
    Ok(next)
}

/// Sends the client what a session's agent does.
pub struct Follower {
    pub session: Arc<Session>,
    pub client: ConnectionTo<Client>,
}

impl Follower {
    /// Send what `follow` yields, until the agent finishes.
    pub async fn run(self, follow: Follow) -> acp::Result<()> {
        // An agent whose journal failed publishes no event as it finishes.
        let session = self.session.clone();
        let mut followed = follow.until(async move { _ = session.finished().await }).stream();
        // What the client has of the text of the reply being streamed.
        let mut streamed = String::new();
        while let Some(followed) = followed.next().await {
            match followed.map_err(failed)? {
                Followed::Record(record) => self.show(&record, &streamed)?,
                Followed::Delta { delta: Delta::Text(text), .. } => {
                    streamed.push_str(&text);
                    self.send(agent_text(&text))?;
                }
                // The client cannot take back what it has, so the next attempt's text follows it.
                Followed::Void { .. } | Followed::CallEnded { .. } => streamed.clear(),
                _ => {}
            }
        }
        Ok(())
    }

    fn show(&self, record: &Record, streamed: &str) -> acp::Result<()> {
        if let Event::MessageAppended(appended) = &*record.event {
            // The client has the prompt it sent.
            if appended.message.role != Role::User {
                for update in updates(&appended.message, streamed) {
                    self.send(update)?;
                }
            }
        } else if let Some(asked) = record.custom::<PermissionAsked>() {
            self.ask(&asked.map_err(failed)?.tool_use)?;
        } else if let Some(served) = record.custom::<Served>() {
            self.session.served(served.map_err(failed)?)?;
        }
        Ok(())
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
