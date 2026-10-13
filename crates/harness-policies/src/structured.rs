//! [`StructuredOutput`]: a policy whose result is a JSON value of a given type.

use std::marker::PhantomData;
use std::sync::Arc;

use async_trait::async_trait;
use harness_core::Error;
use harness_core::Message;
use harness_core::Policy;
use harness_core::Result;
use harness_core::Session;
use serde::de::DeserializeOwned;

use crate::Seed;
use crate::needs_prompt;
use crate::run_until_end_turn;
use crate::seed;

type Check<T> = dyn Fn(&T) -> std::result::Result<(), String> + Send + Sync;

/// Runs like [`Chat`](crate::Chat), tools included, until the model ends its turn, then requires
/// the reply's text to be a JSON value of type `T` that passes the optional
/// [`check`](Self::check). A reply wrapped in a single Markdown code fence is accepted. A reply
/// that fails is kept in history and answered with a user message saying why and asking for a JSON
/// value of the required shape, and the agent continues. After [`max_attempts`](Self::max_attempts)
/// failed replies (3 by default) the agent fails with [`Error::Policy`].
///
/// The agent's result is the accepted reply; read the value from it with
/// [`parse`](Self::parse). Describe the shape `T` must have in the agent's instructions or prompt:
/// the policy only checks it.
pub struct StructuredOutput<T> {
    check: Option<Box<Check<T>>>,
    max_attempts: u32,
    _output: PhantomData<fn() -> T>,
}

impl<T: DeserializeOwned> StructuredOutput<T> {
    /// A policy accepting any reply that parses as `T`, allowing 3 attempts.
    pub fn new() -> Self {
        Self { check: None, max_attempts: 3, _output: PhantomData }
    }

    /// Also require `check` to accept the parsed value. Its error is shown to the model.
    pub fn check(
        mut self,
        check: impl Fn(&T) -> std::result::Result<(), String> + Send + Sync + 'static,
    ) -> Self {
        self.check = Some(Box::new(check));
        self
    }

    /// Fail after `max` replies that are not accepted. Fewer than one is treated as one.
    pub fn max_attempts(mut self, max: u32) -> Self {
        self.max_attempts = max.max(1);
        self
    }

    /// The value in `message`'s text, read as the policy reads a reply.
    pub fn parse(message: &Message) -> serde_json::Result<T> {
        serde_json::from_str(unfenced(&message.text()))
    }

    fn accept(&self, message: &Message) -> std::result::Result<(), String> {
        let value = Self::parse(message)
            .map_err(|e| format!("it is not valid JSON of the required shape ({e})"))?;
        match &self.check {
            Some(check) => check(&value),
            None => Ok(()),
        }
    }
}

impl<T: DeserializeOwned> Default for StructuredOutput<T> {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl<T: DeserializeOwned + 'static> Policy for StructuredOutput<T> {
    async fn run(&self, mut session: Session) -> Result<Arc<Message>> {
        let mut reply = match seed(&session) {
            Seed::Nothing => return Err(needs_prompt(&session, "StructuredOutput")),
            Seed::Answered(answer) => Some(answer),
            Seed::StoppedShort(stop) => return Err(Error::UnexpectedStop(stop)),
            Seed::Unanswered { .. } => None,
        };
        let mut attempts = 0;
        loop {
            let reply = match reply.take() {
                Some(reply) => reply,
                None => run_until_end_turn(&mut session).await?,
            };
            attempts += 1;
            let problem = match self.accept(&reply) {
                Ok(()) => return Ok(reply),
                Err(problem) => problem,
            };
            let problem = problem.trim_end_matches('.');
            if attempts >= self.max_attempts {
                return Err(Error::Policy(format!(
                    "no acceptable reply in {attempts} attempts; the last was rejected: {problem}"
                )));
            }
            session
                .push(Message::user(format!(
                    "Your reply could not be used: {problem}. Reply with only a JSON value of the \
                     required shape."
                )))
                .await?;
        }
    }
}

/// `text` without surrounding whitespace and, if it is wrapped in one Markdown code fence, without
/// the fence and its info string.
fn unfenced(text: &str) -> &str {
    let text = text.trim();
    let Some(body) = text.strip_prefix("```").and_then(|t| t.strip_suffix("```")) else {
        return text;
    };
    let (info, inner) = match body.split_once('\n') {
        Some(split) => split,
        None => body.split_once(char::is_whitespace).unwrap_or(("", body)),
    };
    if info.chars().all(|c| c.is_alphanumeric() || c == '_' || c == '-') {
        inner.trim()
    } else {
        body.trim()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fence_and_its_info_string_are_removed() {
        assert_eq!(unfenced(" {\"a\": 1} "), "{\"a\": 1}");
        assert_eq!(unfenced("```json\n{\"a\": 1}\n```"), "{\"a\": 1}");
        assert_eq!(unfenced("```\n[1]\n```"), "[1]");
        assert_eq!(unfenced("text ```x``` more"), "text ```x``` more");
        assert_eq!(unfenced("```json {\"a\": 1}```"), "{\"a\": 1}");
        assert_eq!(unfenced("```{\"a\": 1}```"), "{\"a\": 1}");
    }
}
