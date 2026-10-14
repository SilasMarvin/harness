//! Fan-out / fan-in: a leader agent sends every message it gets to N sub-agents at once, waits for
//! all of them, and answers from their N replies. Define one sub-agent, set N.
//!
//! [`FanOut`] is the leader's policy. [`ask`] and [`code`] are two sub-agent templates: read-only
//! engineers answering a question, and engineers each changing the code in a git worktree of
//! their own.

pub mod ask;
pub mod code;

use std::sync::Arc;

use async_trait::async_trait;
use harness_core::Agent;
use harness_core::Error;
use harness_core::Message;
use harness_core::ModelParams;
use harness_core::Policy;
use harness_core::Provider;
use harness_core::Result;
use harness_core::Session;

/// The model the i-th sub-agent runs on.
#[derive(Clone)]
pub struct Seat {
    pub provider: Arc<dyn Provider>,
    pub params: ModelParams,
}

/// The leader's policy. It serves its inbox one message at a time: the message goes, as the
/// prompt, to `n` sub-agents that `subagent(0..n)` builds, spawned as the leader's children so
/// they run at once and are cancelled with it. When all have finished, the message and their
/// replies are appended to the leader's history as one user message, and `fan_in` runs on the
/// session to answer it. A request is answered with that answer, or with an error.
///
/// From the second message on, the sub-agents' prompt also holds the leader's previous answer.
/// It ends when its inbox closes; its result is its last answer.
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

    async fn answer(&self, session: &mut Session, message: &str) -> Result<Arc<Message>> {
        let prompt = match session.last_reply() {
            Some(previous) => format!(
                "Earlier in this conversation, the previous message was answered with:\n\n{}\n\n\
                 The message now:\n\n{message}",
                previous.outcome.message.text().trim()
            ),
            None => message.to_string(),
        };
        let agents = (0..self.n).map(&self.subagent).collect::<Result<Vec<_>>>()?;
        let cx = session.cx().clone();
        let mut handles = Vec::new();
        for agent in agents {
            handles.push(cx.spawn(agent).prompt(&prompt).execute().await?);
        }
        let n = self.n;
        let mut brief = format!(
            "{message}\n\n---\n{n} sub-agents were given this message independently. Their \
             replies:\n"
        );
        for (i, handle) in handles.iter_mut().enumerate() {
            let reply = match handle.join().await {
                Ok(reply) => reply.text(),
                Err(e) if cx.cancel_token().is_cancelled() => return Err(e),
                Err(e) => format!("(failed: {e})"),
            };
            brief += &format!("\n## Reply {}\n\n{}\n", i + 1, reply.trim());
        }
        session.push(Message::user(brief)).await?;
        self.fan_in.run(session).await
    }
}

#[async_trait]
impl<P: Policy> Policy for FanOut<P> {
    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        let mut last = None;
        loop {
            let delivery = match session.recv().await {
                Ok(delivery) => delivery,
                Err(Error::Closed) => break,
                Err(e) => return Err(e),
            };
            let result = self.answer(session, &delivery.text()).await;
            if delivery.reply_to().is_some() {
                let cx = session.cx();
                let _ = match &result {
                    Ok(answer) => cx.reply(&delivery, harness_core::clone_content(&answer.content)),
                    Err(e) => cx.reply_error(&delivery, e.to_string()),
                };
            }
            match result {
                Ok(answer) => last = Some(answer),
                Err(e @ (Error::Cancelled | Error::ShutDown | Error::Journal(_))) => return Err(e),
                Err(_) => {}
            }
        }
        Ok(last.unwrap_or_else(|| Arc::new(Message::assistant(""))))
    }
}
