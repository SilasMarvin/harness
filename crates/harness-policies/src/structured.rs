//! [`StructuredOutput`]: a policy whose result is a JSON value of a given type.

use std::borrow::Cow;
use std::marker::PhantomData;
use std::num::NonZeroU32;
use std::sync::Arc;

use async_trait::async_trait;
use harness_core::Error;
use harness_core::Message;
use harness_core::ModelRequest;
use harness_core::Policy;
use harness_core::Result;
use harness_core::Role;
use harness_core::Session;
use harness_core::input_schema_for;
use schemars::JsonSchema;
use serde::de::DeserializeOwned;

use crate::Start;
use crate::Turns;
use crate::needs_prompt;
use crate::run_until_end_turn;
use crate::start;

/// The system message [`StructuredOutput::new`] adds to every request, with `{schema}` replaced by
/// `T`'s JSON Schema.
pub const SCHEMA_INSTRUCTIONS: &str =
    "Your final reply must be only a JSON value that matches this JSON Schema: {schema}";

/// The user message that answers a rejected reply, with `{reason}` replaced by why it was rejected.
pub const REJECTED_PROMPT: &str =
    "Your reply could not be used: {reason}. Reply with only a JSON value of the required shape.";

type Check<T> = dyn Fn(&T, &Session) -> std::result::Result<(), String> + Send + Sync;

/// Runs like [`Chat`](crate::Chat), tools included, until the model answers, then requires
/// the reply's text to be a JSON value of type `T` that passes the optional
/// [`check`](Self::check). A reply wrapped in a single Markdown code fence is accepted. A reply
/// that fails is kept in history and answered with a user message, [`REJECTED_PROMPT`] with the
/// reason in it, and the agent continues. After `max_attempts` failed replies the agent fails with
/// [`Error::Failed`]. The attempts are counted per run: a resumed agent, or the next serve of a
/// [`Service`](crate::Service), has all of them again. An interrupt fails it with
/// [`Error::Interrupted`], and so does resuming it with no new input after one.
///
/// Built with [`new`](Self::new), it tells the model `T`'s JSON Schema in a system message,
/// [`SCHEMA_INSTRUCTIONS`] with the schema in it. Every request has it after the history's leading
/// system messages, the agent's instructions, and the history does not keep it. Built with
/// [`described_by_prompt`](Self::described_by_prompt), for a `T` with no schema, it tells the model
/// nothing: describe the shape `T` must have in the agent's instructions or prompt.
///
/// The agent's result is the accepted reply; read the value from it with
/// [`parse(&reply.text())`](Self::parse).
pub struct StructuredOutput<T> {
    check: Option<Box<Check<T>>>,
    max_attempts: NonZeroU32,
    turns: Turns,
    /// The system message added to every request, stating `T`'s schema.
    schema: Option<Arc<Message>>,
    _output: PhantomData<fn() -> T>,
}

impl<T: DeserializeOwned + JsonSchema> StructuredOutput<T> {
    /// A policy accepting any reply that parses as `T`, allowing `max_attempts` attempts, that
    /// tells the model `T`'s schema, as [`input_schema_for`] gives it, and runs each attempt under
    /// `turns`.
    pub fn new(turns: Turns, max_attempts: NonZeroU32) -> Self {
        let schema = input_schema_for::<T>().to_string();
        let note = SCHEMA_INSTRUCTIONS.replace("{schema}", &schema);
        Self::with_schema(Some(Arc::new(Message::system(note))), turns, max_attempts)
    }
}

impl<T: DeserializeOwned> StructuredOutput<T> {
    /// A policy accepting any reply that parses as `T`, allowing `max_attempts` attempts, that
    /// leaves the shape `T` must have to the agent's instructions or prompt, and runs each attempt
    /// under `turns`.
    pub fn described_by_prompt(turns: Turns, max_attempts: NonZeroU32) -> Self {
        Self::with_schema(None, turns, max_attempts)
    }

    fn with_schema(schema: Option<Arc<Message>>, turns: Turns, max_attempts: NonZeroU32) -> Self {
        Self { check: None, max_attempts, turns, schema, _output: PhantomData }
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

    /// The value in `text`, read as the policy reads a reply's text ([`Message::text`]): trimmed,
    /// and unwrapped from a single Markdown code fence. Pass `reply.text()` for an agent's result
    /// or `delivery.text()` for a request's reply.
    pub fn parse(text: &str) -> serde_json::Result<T> {
        serde_json::from_str(unfenced(text))
    }

    fn accept(&self, message: &Message, session: &Session) -> std::result::Result<(), String> {
        let value = Self::parse(&message.text())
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
        match start(session) {
            Start::NoInput => return Err(needs_prompt(session, "StructuredOutput")),
            Start::Interrupted => return Err(Error::Interrupted),
            Start::Answered(_) | Start::Failed(_) | Start::Pending { .. } => {}
        }
        let mut attempts = 0;
        loop {
            // At the same place in every request: the model's reasoning is bound to all before it.
            let add_schema = |request: &mut ModelRequest| {
                let messages = &mut request.messages;
                let instructions = messages.iter().take_while(|m| m.role == Role::System).count();
                messages.splice(instructions..instructions, self.schema.clone());
            };
            let reply = run_until_end_turn(session, &self.turns, add_schema).await?;
            attempts += 1;
            let problem = match self.accept(&reply, session) {
                Ok(()) => return Ok(reply),
                Err(problem) => problem,
            };
            let problem = problem.trim_end_matches('.');
            if attempts >= self.max_attempts.get() {
                return Err(Error::Failed(format!(
                    "no acceptable reply in {attempts} attempts; the last was rejected: {problem}"
                )));
            }
            session.push(Message::user(REJECTED_PROMPT.replace("{reason}", problem))).await?;
        }
    }
}

/// `text` without surrounding whitespace and, if it is wrapped in one Markdown code fence, without
/// the fence and its info string. A model may put the JSON on the fence's own line, where nothing
/// but the JSON itself tells where the info string ends.
fn unfenced(text: &str) -> &str {
    let text = text.trim();
    let Some(body) = ['`', '~'].into_iter().find_map(|mark| fenced(text, mark)) else {
        return text;
    };
    let below = body.split_once('\n').filter(|(info, _)| !info.contains(['{', '[']));
    let candidates = [
        Some(body),
        below.map(|(_, rest)| rest),
        body.split_once(char::is_whitespace).map(|(_, rest)| rest),
        body.find(['{', '[', '"']).map(|start| &body[start..]),
    ];
    let mut candidates = candidates.into_iter().flatten().map(str::trim);
    let json = candidates.find(|json| serde_json::from_str::<serde::de::IgnoredAny>(json).is_ok());
    json.or(below.map(|(_, rest)| rest.trim())).unwrap_or(body)
}

/// What is between an opening and a closing fence of at least three `mark`s, if that is all of
/// `text`.
fn fenced(text: &str, mark: char) -> Option<&str> {
    let fence: String = [mark; 3].iter().collect();
    let body = text.strip_prefix(&fence)?.strip_suffix(&fence)?;
    Some(body.trim_matches(mark).trim())
}

#[cfg(test)]
mod tests {
    use hegel::Generator as _;
    use hegel::generators as gs;
    use serde_json::Value;
    use serde_json::json;

    use super::*;

    #[test]
    fn a_fence_and_its_info_string_are_removed() {
        for (text, json) in [
            (" {\"a\": 1} ", "{\"a\": 1}"),
            ("```json\n{\"a\": 1}\n```", "{\"a\": 1}"),
            ("```\n[1]\n```", "[1]"),
            ("```json {\"a\": 1}```", "{\"a\": 1}"),
            ("```json{\"a\": 1}```", "{\"a\": 1}"),
            ("```{\"a\": 1}```", "{\"a\": 1}"),
            ("```json {\n\"a\": 1\n}\n```", "{\n\"a\": 1\n}"),
            ("```json title=\"a.json\"\n[1]\n```", "[1]"),
            ("````json\n\"```\"\n````", "\"```\""),
            ("~~~json\ntrue\n~~~", "true"),
            // A reply that is no JSON is what the error describes.
            ("text ```x``` more", "text ```x``` more"),
            ("```json\n{\"a\": \n```", "{\"a\":"),
            // The last line of an unfinished value is not the reply.
            ("```json [1,\n2```", "json [1,\n2"),
            ("```", "```"),
            ("``````", ""),
        ] {
            assert_eq!(unfenced(text), json, "{text:?}");
        }
    }

    fn json_value() -> impl gs::Generator<Value> {
        let leaf = hegel::one_of!(
            gs::sampled_from(vec![json!(null), json!(true), json!(-1.5e3)]),
            gs::integers::<i64>().map(Value::from),
            gs::text().alphabet("ab1`~{}[]\"\\\n é").max_size(8).map(Value::from),
        );
        gs::recursive(leaf, |inner| {
            let key = gs::text().alphabet("ab`\n").max_size(3);
            hegel::one_of!(
                gs::vecs(inner.clone()).max_size(4).map(Value::from),
                gs::vecs(hegel::tuples!(key, inner))
                    .max_size(4)
                    .map(|fields| Value::Object(fields.into_iter().collect())),
            )
        })
    }

    #[hegel::test(test_cases = 1000)]
    fn a_fenced_value_reads_as_itself(tc: hegel::TestCase) {
        let value = tc.draw_silent(json_value());
        let json = if tc.draw(gs::booleans()) {
            serde_json::to_string_pretty(&value).unwrap()
        } else {
            value.to_string()
        };
        let fence = tc.draw(gs::sampled_from(vec!["", "```", "`````", "~~~"]));
        let text = if fence.is_empty() {
            json
        } else {
            let info = tc.draw(gs::sampled_from(vec!["", "json", "json5", "c++"]));
            // Next to a number or a word, an info string has no end.
            let ends = info.is_empty() || json.starts_with(['{', '[', '"']);
            let gaps = if ends { vec!["\n", "\r\n", " ", ""] } else { vec!["\n", "\r\n", " "] };
            let gap = tc.draw(gs::sampled_from(gaps));
            let end = tc.draw(gs::sampled_from(vec!["\n", ""]));
            format!("{fence}{info}{gap}{json}{end}{fence}")
        };
        assert_eq!(StructuredOutput::<Value>::parse(&text).unwrap(), value, "{text}");
    }
}
