//! An attempt of a model call, from its start to what the journal says of it.

use std::sync::Arc;

use crate::content::Content;
use crate::content::Message;
use crate::content::Role;
use crate::cx::CallState;
use crate::cx::Cx;
use crate::driver::Driver;
use crate::error::Error;
use crate::error::Result;
use crate::event::ModelAttemptDiscarded;
use crate::event::ModelAttemptFailed;
use crate::event::ModelAttemptStarted;
use crate::event::TextDelta;
use crate::event::ThinkingDelta;
use crate::event::ToolInputDelta;
use crate::id::AgentId;
use crate::provider::Delta;
use crate::provider::ProviderErrorKind;
use crate::provider::StopReason;
use crate::provider::Usage;
use crate::session::Outcome;
use crate::subscription::Event;
use crate::watched::Stop;

/// Names one attempt. An [`Outcome`] holds that of the attempt that made it.
pub(crate) struct Attempt {
    agent: AgentId,
    /// 0 for one made outside a model call.
    pub(crate) call: u64,
    turn: Option<u32>,
    pub(crate) number: u32,
    pub(crate) model: String,
}

impl Attempt {
    fn discarded(&self, usage: Usage, partial: bool) -> ModelAttemptDiscarded {
        ModelAttemptDiscarded {
            agent: self.agent,
            call: self.call,
            turn: self.turn,
            attempt: self.number,
            model: self.model.clone(),
            usage,
            partial,
            error: None,
            error_kind: None,
        }
    }
}

/// An attempt that replied, and what its reply used.
pub(crate) struct Replied {
    pub(crate) attempt: Arc<Attempt>,
    usage: Usage,
}

impl Replied {
    pub(crate) fn discarded(&self) -> ModelAttemptDiscarded {
        self.attempt.discarded(self.usage, false)
    }
}

/// An attempt in progress. Dropping it discards the attempt, which was stopped or given up, and
/// forgets what it streamed unless its call was stopped: then that is what an interrupt keeps.
pub(crate) struct Running {
    driver: Arc<Driver>,
    attempt: Arc<Attempt>,
    /// The call it is an attempt of.
    call: Option<Arc<CallState>>,
    stop: Arc<Stop>,
    /// What the provider last said it used.
    usage: Usage,
    /// The provider has streamed something.
    begun: bool,
    /// It has replied or failed.
    ended: bool,
}

impl Running {
    /// Start an attempt that requests `model`, for the call `cx` was handed to. Fails if that has
    /// been stopped.
    pub(crate) fn start(cx: &Cx, model: String) -> Result<Self> {
        let agent = cx.agent_id();
        let driver = cx.driver().clone();
        let started = driver.start_in(cx.scope(), || {
            let (call, turn, number) = cx.next_attempt();
            let started =
                ModelAttemptStarted { agent, call, attempt: number, model: model.clone() };
            (Attempt { agent, call, turn, number, model }, started.into())
        });
        let attempt = Arc::new(started.map_err(|_| Error::Cancelled)?);
        Ok(Self {
            driver,
            attempt,
            call: cx.call_state().cloned(),
            stop: cx.stop().clone(),
            usage: Usage::default(),
            begun: false,
            ended: false,
        })
    }

    pub(crate) fn stop(&self) -> &Stop {
        &self.stop
    }

    pub(crate) fn used(&mut self, usage: Usage) {
        self.begun = true;
        self.usage = usage;
    }

    pub(crate) fn streamed(&mut self, delta: Delta) {
        self.begun = true;
        let Attempt { agent, call, number, .. } = *self.attempt;
        let event = match delta {
            Delta::Text(text) => {
                if let Some(state) = &self.call {
                    state.streamed(number, &text);
                }
                Event::from(TextDelta { agent, call, text })
            }
            Delta::Thinking(text) => Event::from(ThinkingDelta { agent, call, text }),
            Delta::ToolInput { tool_use, name, json } => {
                Event::from(ToolInputDelta { agent, call, tool_use, name, json })
            }
        };
        self.driver.publish(event);
    }

    /// The provider replied. Whether the call completes with the reply shows once it ends.
    pub(crate) fn replied(mut self, content: Content, stop: StopReason, usage: Usage) -> Outcome {
        self.ended = true;
        let attempt = self.attempt.clone();
        self.driver.attempt_replied(Replied { attempt: attempt.clone(), usage });
        let message = Arc::new(Message::new(Role::Assistant, content));
        Outcome { attempt: Some(attempt), ..Outcome::new(message, stop, usage) }
    }

    pub(crate) fn failed(mut self, error: &Error) {
        self.ended = true;
        self.forget();
        let (text, kind) = (error.to_string(), error.kind());
        let Attempt { agent, call, number, .. } = *self.attempt;
        self.driver.publish(ModelAttemptFailed {
            agent,
            call,
            attempt: number,
            error: text.clone(),
        });
        // A provider that refuses a request answers before it streams anything, and charges
        // nothing.
        let refused = !self.begun
            && matches!(
                error,
                Error::Provider(error) if matches!(
                    error.kind,
                    ProviderErrorKind::RateLimited
                        | ProviderErrorKind::Overloaded
                        | ProviderErrorKind::Auth
                        | ProviderErrorKind::InvalidRequest
                        | ProviderErrorKind::ContextOverflow
                        | ProviderErrorKind::UnreadableMedia
                )
            );
        self.driver.attempt_discarded(ModelAttemptDiscarded {
            error: Some(text),
            error_kind: Some(kind),
            ..self.attempt.discarded(self.usage, !refused)
        });
    }

    /// Forget what it streamed, which is part of no reply.
    fn forget(&self) {
        if let Some(call) = &self.call {
            call.forget(self.attempt.number);
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if self.ended {
            return;
        }
        if !self.stop.signal().is_fired() {
            self.forget();
        }
        self.driver.attempt_discarded(self.attempt.discarded(self.usage, true));
    }
}
