use std::any::Any;
use std::sync::Arc;

use serde::Deserialize;
use serde::Serialize;

use crate::content::Message;
use crate::id::AgentId;

#[typetag::serde(tag = "event")]
pub trait Event: std::fmt::Debug + Send + Sync + 'static {
    fn agent(&self) -> AgentId;
    fn as_any(&self) -> &dyn Any;
}

#[derive(Debug, Serialize, Deserialize)]
pub struct AgentSpawned {
    pub agent: AgentId,
    pub parent: Option<AgentId>,
    pub policy: String,
}

#[typetag::serde(name = "agent_spawned")]
impl Event for AgentSpawned {
    fn agent(&self) -> AgentId {
        self.agent
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct AgentFinished {
    pub agent: AgentId,
    pub error: Option<String>,
}

#[typetag::serde(name = "agent_finished")]
impl Event for AgentFinished {
    fn agent(&self) -> AgentId {
        self.agent
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct TurnStarted {
    pub agent: AgentId,
    pub turn: u32,
}

#[typetag::serde(name = "turn_started")]
impl Event for TurnStarted {
    fn agent(&self) -> AgentId {
        self.agent
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct TextDelta {
    pub agent: AgentId,
    pub text: String,
}

#[typetag::serde(name = "text_delta")]
impl Event for TextDelta {
    fn agent(&self) -> AgentId {
        self.agent
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Live reasoning delta. Mirrors [`TextDelta`] shape for the reasoning
/// content kind so UI subscribers (e.g. [`ConversationPanel`]) can show
/// reasoning as it streams. Reasoning must NEVER be delivered via
/// [`TextDelta`] — the consumer's `run_provider_stream` routes
/// `Delta::Reasoning` to a dedicated `on_reasoning` callback that fires
/// this event, keeping reasoning visually distinct from assistant
/// prose.
#[derive(Debug, Serialize, Deserialize)]
pub struct ReasoningDelta {
    pub agent: AgentId,
    pub text: String,
}

#[typetag::serde(name = "reasoning_delta")]
impl Event for ReasoningDelta {
    fn agent(&self) -> AgentId {
        self.agent
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct MessageAppended {
    pub agent: AgentId,
    pub message: Arc<Message>,
}

#[typetag::serde(name = "message_appended")]
impl Event for MessageAppended {
    fn agent(&self) -> AgentId {
        self.agent
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ToolCallRequested {
    pub agent: AgentId,
    pub id: String,
    pub name: String,
}

#[typetag::serde(name = "tool_call_requested")]
impl Event for ToolCallRequested {
    fn agent(&self) -> AgentId {
        self.agent
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ToolCallCompleted {
    pub agent: AgentId,
    pub id: String,
    pub is_error: bool,
}

#[typetag::serde(name = "tool_call_completed")]
impl Event for ToolCallCompleted {
    fn agent(&self) -> AgentId {
        self.agent
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct TurnCompleted {
    pub agent: AgentId,
    pub turn: u32,
    pub stop: String,
}

#[typetag::serde(name = "turn_completed")]
impl Event for TurnCompleted {
    fn agent(&self) -> AgentId {
        self.agent
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Plugin-defined event carrying arbitrary JSON.
#[derive(Debug, Serialize, Deserialize)]
pub struct Custom {
    pub agent: AgentId,
    pub kind: String,
    pub data: serde_json::Value,
}

#[typetag::serde(name = "custom")]
impl Event for Custom {
    fn agent(&self) -> AgentId {
        self.agent
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Fallback for events whose tag is no longer registered.
#[derive(Debug, Serialize, Deserialize)]
pub struct Unknown {
    pub agent: AgentId,
    pub tag: String,
    pub data: serde_json::Value,
}

#[typetag::serde(name = "unknown")]
impl Event for Unknown {
    fn agent(&self) -> AgentId {
        self.agent
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

pub fn emit<E: Event>(cx: &crate::context::Cx, event: E) {
    cx.emit(event);
}
