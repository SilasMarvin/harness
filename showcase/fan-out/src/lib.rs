//! Fan-out / fan-in: a leader agent sends every message it gets to N sub-agents at once, waits for
//! all of them, and answers from their N replies. Define one sub-agent, set N.
//!
//! [`FanOut`] is the leader's policy; serve it with [`Service`](harness_policies::Service) to fan
//! out every delivery. [`ask`] and [`code`] are two sub-agent templates: read-only engineers
//! answering a question, and engineers each changing the code in a git worktree of their own.

pub mod ask;
pub mod code;

use std::borrow::Cow;
use std::num::NonZeroUsize;
use std::sync::Arc;

use async_trait::async_trait;
use harness_core::Agent;
use harness_core::Error;
use harness_core::Lifetime;
use harness_core::Message;
use harness_core::ModelParams;
use harness_core::Policy;
use harness_core::Provider;
use harness_core::Result;
use harness_core::Role;
use harness_core::Session;
use harness_policies::OnMaxTokens;
use harness_policies::OnRefused;
use harness_policies::Turns;

/// The model the i-th sub-agent runs on.
#[derive(Clone)]
pub struct Seat {
    pub provider: Arc<dyn Provider>,
    pub params: ModelParams,
}

/// How the agents here step the model: a reply cut off at the output limit fails, and turns are
/// capped only by the sub-agents' `TurnLimit`.
pub fn turns() -> Turns {
    Turns {
        on_max_tokens: OnMaxTokens::Fail,
        max_turns: None,
        on_refused: OnRefused::Fail,
        max_tool_concurrency: NonZeroUsize::new(8).expect("nonzero"),
    }
}

/// Answers the history's last message, which must be a user message: it goes, as the prompt, to
/// `n` sub-agents that `subagent(0..n)` builds, spawned as the agent's children so they run at
/// once and are cancelled with it. When all have finished, their replies are appended as one user
/// message, and `fan_in` runs on the session to answer. When the session already holds an answer,
/// the sub-agents' prompt also holds it.
pub struct FanOut<P> {
    n: usize,
    subagent: Box<dyn Fn(usize) -> Result<Agent> + Send + Sync>,
    fan_in: P,
}

impl<P: Policy> FanOut<P> {
    pub fn new(
        n: usize,
        subagent: impl Fn(usize) -> Result<Agent> + Send + Sync + 'static,
        fan_in: P,
    ) -> Self {
        Self { n, subagent: Box::new(subagent), fan_in }
    }
}

#[async_trait]
impl<P: Policy> Policy for FanOut<P> {
    fn name(&self) -> Cow<'static, str> {
        "FanOut".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        let message = match session.history().last() {
            Some(last) if last.role == Role::User => last.text(),
            _ => return Err(Error::Failed("fan-out needs a user message to answer".into())),
        };
        let prompt = match session.last_reply() {
            Some(previous) => format!(
                "Earlier in this conversation, the previous message was answered with:\n\n{}\n\n\
                 The message now:\n\n{message}",
                previous.outcome.message.text().trim()
            ),
            None => message,
        };
        let agents = (0..self.n).map(&self.subagent).collect::<Result<Vec<_>>>()?;
        let cx = session.cx().clone();
        let mut handles = Vec::new();
        for agent in agents {
            handles.push(cx.spawn(agent, Lifetime::Agent).prompt(&prompt).execute().await?);
        }
        let n = self.n;
        let mut brief =
            format!("{n} sub-agents were given this message independently. Their replies:\n");
        for (i, handle) in handles.iter().enumerate() {
            let reply = match handle.join().await {
                Ok(reply) => reply.text(),
                Err(e) if cx.cancel_cause().is_some() => return Err(e),
                Err(e) => format!("(failed: {e})"),
            };
            brief += &format!("\n## Reply {}\n\n{}\n", i + 1, reply.trim());
        }
        session.push(Message::user(brief)).await?;
        self.fan_in.run(session).await
    }
}
