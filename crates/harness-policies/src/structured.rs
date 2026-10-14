//! [`StructuredOutput`]: a policy whose result is a JSON value of a given type.

use std::borrow::Cow;
use std::marker::PhantomData;
use std::num::NonZeroUsize;
use std::sync::Arc;

use async_trait::async_trait;
use harness_core::Error;
use harness_core::Message;
use harness_core::Policy;
use harness_core::Result;
use harness_core::Session;
use harness_core::input_schema_for;
use schemars::JsonSchema;
use serde::de::DeserializeOwned;

use crate::DEFAULT_MAX_CONTINUATIONS;
use crate::Start;
use crate::needs_prompt;
use crate::run_until_end_turn;
use crate::start;

type Check<T> = dyn Fn(&T, &Session) -> std::result::Result<(), String> + Send + Sync;

/// Runs like [`Chat`](crate::Chat), tools included, until the model ends its turn, then requires
/// the reply's text to be a JSON value of type `T` that passes the optional
/// [`check`](Self::check). A reply wrapped in a single Markdown code fence is accepted. A reply
/// that fails is kept in history and answered with a user message saying why and asking for a JSON
/// value of the required shape, and the agent continues. After [`max_attempts`](Self::max_attempts)
/// failed replies (3 by default) the agent fails with [`Error::Policy`]. An interrupt fails it
/// with [`Error::Interrupted`].
///
/// Built with [`new`](Self::new), it tells the model `T`'s JSON Schema in a system message added
/// to every request; the history does not keep it. Built with
/// [`described_by_prompt`](Self::described_by_prompt), for a `T` with no schema, it tells the model
/// nothing: describe the shape `T` must have in the agent's instructions or prompt.
///
/// The agent's result is the accepted reply; read the value from it with
/// [`parse`](Self::parse).
pub struct StructuredOutput<T> {
    check: Option<Box<Check<T>>>,
    max_attempts: u32,
    max_continuations: u32,
    max_tool_concurrency: NonZeroUsize,
    /// The system message added to every request, stating `T`'s schema.
    schema: Option<Arc<Message>>,
    _output: PhantomData<fn() -> T>,
}

impl<T: DeserializeOwned + JsonSchema> StructuredOutput<T> {
    /// A policy accepting any reply that parses as `T`, allowing 3 attempts, that tells the model
    /// `T`'s schema, as [`input_schema_for`] gives it, and runs at most `max_tool_concurrency`
    /// tool calls at a time.
    pub fn new(max_tool_concurrency: NonZeroUsize) -> Self {
        let schema = input_schema_for::<T>();
        let note = format!(
            "Your final reply must be only a JSON value that matches this JSON Schema: {schema}"
        );
        Self::with_schema(Some(Arc::new(Message::system(note))), max_tool_concurrency)
    }
}

impl<T: DeserializeOwned> StructuredOutput<T> {
    /// A policy accepting any reply that parses as `T`, allowing 3 attempts, that leaves the shape
    /// `T` must have to the agent's instructions or prompt, and runs at most
    /// `max_tool_concurrency` tool calls at a time.
    pub fn described_by_prompt(max_tool_concurrency: NonZeroUsize) -> Self {
        Self::with_schema(None, max_tool_concurrency)
    }

    fn with_schema(schema: Option<Arc<Message>>, max_tool_concurrency: NonZeroUsize) -> Self {
        Self {
            check: None,
            max_attempts: 3,
            max_continuations: DEFAULT_MAX_CONTINUATIONS,
            max_tool_concurrency,
            schema,
            _output: PhantomData,
        }
    }

    /// Also require `check` to accept the parsed value. It is given the agent's session, for data
    /// that differs between runs, such as the prompt in its history or the agent's
    /// [`Cx`](harness_core::Cx). Its error is shown to the model.
    pub fn check(
        mut self,
        check: impl Fn(&T, &Session) -> std::result::Result<(), String> + Send + Sync + 'static,
    ) -> Self {
        self.check = Some(Box::new(check));
        self
    }

    /// Fail after `max` replies that are not accepted. Fewer than one is treated as one.
    pub fn max_attempts(mut self, max: u32) -> Self {
        self.max_attempts = max.max(1);
        self
    }

    /// Continue at most `max` replies in a row cut off at the output token limit; see
    /// [`Continuations`](crate::Continuations). 0 fails at the first.
    pub fn max_continuations(mut self, max: u32) -> Self {
        self.max_continuations = max;
        self
    }

    /// The value in `message`'s text, read as the policy reads a reply.
    pub fn parse(message: &Message) -> serde_json::Result<T> {
        serde_json::from_str(unfenced(&message.text()))
    }

    fn accept(&self, message: &Message, session: &Session) -> std::result::Result<(), String> {
        let value = Self::parse(message)
            .map_err(|e| format!("it is not valid JSON of the required shape ({e})"))?;
        match &self.check {
            Some(check) => check(&value, session),
            None => Ok(()),
        }
    }
}

#[async_trait]
impl<T: DeserializeOwned + 'static> Policy for StructuredOutput<T> {
    fn name(&self) -> Cow<'static, str> {
        "StructuredOutput".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        let mut reply = match start(session) {
            Start::NoInput => return Err(needs_prompt(session, "StructuredOutput")),
            Start::Answered(answer) => Some(answer),
            Start::Failed(stop) => return Err(Error::UnexpectedStop(stop)),
            Start::Pending { .. } => None,
        };
        let mut attempts = 0;
        loop {
            let reply = match reply.take() {
                Some(reply) => reply,
                None => {
                    let (max, concurrency) = (self.max_continuations, self.max_tool_concurrency);
                    run_until_end_turn(session, max, concurrency, |request| {
                        request.messages.extend(self.schema.clone())
                    })
                    .await?
                }
            };
            attempts += 1;
            let problem = match self.accept(&reply, session) {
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
