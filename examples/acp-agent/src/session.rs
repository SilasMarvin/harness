//! One session: its agent, the prompt being answered, and the tool calls that wait for permission.

use std::collections::HashMap;
use std::sync::Arc;

use acp::v1::Responder;
use acp::v1::schema as wire;
use agent_client_protocol as acp;
use async_trait::async_trait;
use harness_core::AgentHandle;
use harness_core::AgentId;
use harness_core::Content;
use harness_core::DeliveryId;
use harness_core::Endpoint;
use harness_core::Error;
use harness_core::Limit;
use harness_core::StopReason;
use harness_core::ToolError;
use harness_core::ToolValue;
use harness_core::event::CustomEvent;
use harness_core::middleware::Middleware;
use harness_core::middleware::Next;
use harness_core::middleware::ToolCall;
use harness_core::middleware::ToolCallReq;
use harness_policies::ServeEnd;
use harness_policies::Served;
use parking_lot::Mutex;
use serde::Deserialize;
use serde::Serialize;
use tokio::sync::oneshot;

use crate::server::failed;

/// The ids of the two answers a user is offered about a call.
pub const ALLOW: &str = "allow";
pub const REJECT: &str = "reject";

/// Where to send the user's answer about a call, by the id of its tool use.
type Asks = Arc<Mutex<HashMap<String, oneshot::Sender<bool>>>>;

pub struct Session {
    handle: AgentHandle,
    asks: Asks,
    prompt: Mutex<Option<Prompt>>,
}

struct Prompt {
    delivery: DeliveryId,
    responder: Responder<wire::PromptResponse>,
    cancelled: bool,
}

impl Session {
    pub fn new(handle: AgentHandle, asks: Asks) -> Self {
        Self { handle, asks, prompt: Mutex::default() }
    }

    pub fn agent(&self) -> AgentId {
        self.handle.id()
    }

    /// The session's id, which is its agent's.
    pub fn id(&self) -> wire::SessionId {
        self.handle.id().to_string().into()
    }

    /// Send `content` to the agent, to answer `responder` once the agent has served it.
    pub fn prompt(
        &self,
        client: &Endpoint,
        content: Content,
        responder: Responder<wire::PromptResponse>,
    ) -> acp::Result<()> {
        // Held until the prompt is stored, so its end finds it.
        let mut prompt = self.prompt.lock();
        if prompt.is_some() {
            return responder.respond_with_error(failed("the session is answering a prompt"));
        }
        match client.send(self.handle.id(), content) {
            Ok(delivery) => *prompt = Some(Prompt { delivery, responder, cancelled: false }),
            Err(e) => return responder.respond_with_error(failed(e)),
        }
        Ok(())
    }

    /// Stop the session's turn.
    pub fn cancel(&self) {
        let mut prompt = self.prompt.lock();
        let delivery = prompt.as_mut().map(|prompt| {
            prompt.cancelled = true;
            prompt.delivery
        });
        stop(&self.handle, delivery);
    }

    /// Answer the prompt that `served` names, if one is waiting.
    pub fn served(&self, served: Served) -> acp::Result<()> {
        let mut prompt = self.prompt.lock();
        match prompt.take_if(|prompt| served.deliveries.contains(&prompt.delivery)) {
            Some(prompt) => prompt.answer(stop_reason(served.end)),
            None => Ok(()),
        }
    }

    /// Wait until the agent has finished, and return why it answers no more prompts.
    pub async fn finished(&self) -> String {
        match self.handle.join().await {
            Ok(_) => "the session has ended".into(),
            Err(error) => error.to_string(),
        }
    }

    /// Answer the prompt that is waiting, if one is, with `error`.
    pub fn fail(&self, error: String) -> acp::Result<()> {
        match self.prompt.lock().take() {
            Some(prompt) => prompt.answer(Err(error)),
            None => Ok(()),
        }
    }

    /// Where to send the user's answer about the call `tool_use`; `None` if it no longer waits.
    pub fn ask(&self, tool_use: &str) -> Option<oneshot::Sender<bool>> {
        self.asks.lock().remove(tool_use).filter(|answer| !answer.is_closed())
    }
}

impl Prompt {
    fn answer(self, end: Result<wire::StopReason, String>) -> acp::Result<()> {
        match end {
            // The protocol asks for this answer to a prompt it cancelled, however its turn ended.
            _ if self.cancelled => {
                self.responder.respond(wire::PromptResponse::new(wire::StopReason::Cancelled))
            }
            Ok(stop) => self.responder.respond(wire::PromptResponse::new(stop)),
            Err(error) => self.responder.respond_with_error(failed(error)),
        }
    }
}

/// Stop the turn of `delivery`, even if the agent has yet to receive it, and any other the agent is
/// working on: one that a resumed agent goes on with is no delivery of this run.
pub fn stop(handle: &AgentHandle, delivery: Option<DeliveryId>) {
    if let Some(delivery) = delivery {
        // Refused for a delivery to an earlier run of the agent, whose turn is over unless the
        // agent goes on with it, which the interrupt below stops.
        let _ = handle.interrupt_delivery(delivery, None);
    }
    handle.interrupt(None).expect("an interrupt without a note is never refused");
}

/// The stop reason for how a turn ended, or the error its prompt fails with.
fn stop_reason(end: ServeEnd) -> Result<wire::StopReason, String> {
    match end {
        ServeEnd::Answered { .. } => Ok(wire::StopReason::EndTurn),
        ServeEnd::Interrupted => Ok(wire::StopReason::Cancelled),
        ServeEnd::Failed { stop: Some(StopReason::MaxTokens), .. } => {
            Ok(wire::StopReason::MaxTokens)
        }
        ServeEnd::Failed { stop: Some(StopReason::Refusal), .. } => Ok(wire::StopReason::Refusal),
        ServeEnd::Failed { limit: Some(Limit::Turns | Limit::TurnsPerLoop), .. } => {
            Ok(wire::StopReason::MaxTurnRequests)
        }
        ServeEnd::Failed { error, .. } => Err(error),
        ServeEnd::Skipped => Err("the turn was skipped".into()),
    }
}

/// A call waits for the user's permission. The session's `Follower` asks when it reads this, by
/// when it has sent the client what came before.
#[derive(Serialize, Deserialize)]
pub struct PermissionAsked {
    pub tool_use: String,
}

impl CustomEvent for PermissionAsked {
    const KIND: &'static str = "acp_agent.permission_asked";
}

/// Runs a tool call once the user allows it.
#[derive(Default)]
pub struct Permission {
    pub asks: Asks,
}

#[async_trait]
impl Middleware<ToolCall> for Permission {
    async fn handle(&self, req: ToolCallReq, next: Next<ToolCall>) -> Result<ToolValue, ToolError> {
        if req.name == "read_file" {
            return next.run(req).await;
        }
        let (answer, answered) = oneshot::channel();
        self.asks.lock().insert(req.id().into(), answer);
        // Asked inside the wait, since a resumed agent that runs a parked call again journals no
        // second `ToolCallParked`.
        let allowed = req.cx.parked(async {
            req.cx.record(&PermissionAsked { tool_use: req.id().into() }).await?;
            match answered.await {
                Ok(allowed) => Ok::<_, Error>(allowed),
                // The client left without an answer: the call stays parked, for a resumed agent to
                // ask again.
                Err(_) => std::future::pending().await,
            }
        });
        if !allowed.await?? {
            return Err(ToolError::message("the user did not allow this call"));
        }
        next.run(req).await
    }
}
