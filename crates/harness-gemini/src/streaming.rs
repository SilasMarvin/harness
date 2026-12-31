//! Assembles a reply from the events of an Interactions API stream.
//!
//! The reply is exactly what the events say, or an error. Events of an unknown type are skipped;
//! a step or a delta of an unknown type is an error, since the reply would lack it.

use harness_core::Block;
use harness_core::Content;
use harness_core::Delta;
use harness_core::ProviderError;
use harness_core::ProviderErrorKind;
use harness_core::ProviderEvent;
use harness_core::StopReason;
use harness_core::Thinking;
use harness_core::ToolUse;
use harness_provider_http::parse_tool_input;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::Gemini;
use crate::error::ApiError;
use crate::error::ended;
use crate::error::in_stream;

#[derive(Default)]
pub(crate) struct Reply {
    /// The steps so far, in the order they began.
    steps: Vec<Step>,
    usage: Option<Usage>,
}

/// A step being streamed.
struct Step {
    index: u64,
    body: Body,
    /// Whether `step.stop` was read for it.
    complete: bool,
}

enum Body {
    Output(String),
    Thought {
        summary: String,
        signature: Option<String>,
    },
    Call {
        id: String,
        name: String,
        /// What the step began with, which counts if no piece follows.
        arguments: Value,
        pieces: String,
    },
}

#[derive(Deserialize)]
#[serde(tag = "event_type")]
enum Event {
    #[serde(rename = "interaction.status_update")]
    StatusUpdate { usage: Option<Usage> },
    #[serde(rename = "step.start")]
    StepStart { index: u64, step: Value },
    #[serde(rename = "step.delta")]
    StepDelta { index: u64, delta: Value, metadata: Option<Metadata> },
    #[serde(rename = "step.stop")]
    StepStop { index: u64, usage: Option<Usage> },
    #[serde(rename = "interaction.completed")]
    Completed { interaction: Interaction },
    #[serde(rename = "error")]
    Error {
        #[serde(default)]
        error: Value,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Deserialize)]
struct Metadata {
    total_usage: Option<Usage>,
}

#[derive(Deserialize)]
struct Interaction {
    status: String,
    usage: Option<Usage>,
    /// Why it ended as it did.
    errors: Option<Vec<Value>>,
}

#[derive(Clone, Copy, Deserialize)]
struct Usage {
    #[serde(default)]
    total_input_tokens: u64,
    /// Part of `total_input_tokens`.
    #[serde(default)]
    total_cached_tokens: u64,
    #[serde(default)]
    total_output_tokens: u64,
    /// Beside `total_output_tokens`.
    #[serde(default)]
    total_thought_tokens: u64,
}

impl Usage {
    fn neutral(self) -> harness_core::Usage {
        harness_core::Usage {
            input_tokens: self.total_input_tokens.saturating_sub(self.total_cached_tokens),
            output_tokens: self.total_output_tokens.saturating_add(self.total_thought_tokens),
            cache_read_input_tokens: self.total_cached_tokens,
            ..harness_core::Usage::default()
        }
    }
}

impl harness_provider_http::Reply for Reply {
    fn read(
        &mut self,
        data: &str,
        deltas: &mut Vec<Delta>,
    ) -> Result<Option<ProviderEvent>, ProviderError> {
        if data.trim() == "[DONE]" {
            return Err(ProviderError::transport("the stream ended before the interaction did"));
        }
        let event = serde_json::from_str(data)
            .map_err(|e| ProviderError::stream("malformed event").with_detail(&e.to_string()))?;
        match event {
            Event::Unknown => {}
            Event::StatusUpdate { usage } => self.usage = usage.or(self.usage),
            Event::StepStart { index, step } => self.start(index, step, deltas)?,
            Event::StepDelta { index, delta, metadata } => {
                self.usage = metadata.and_then(|m| m.total_usage).or(self.usage);
                deltas.extend(self.open(index)?.body.apply(delta)?);
            }
            Event::StepStop { index, usage } => {
                self.usage = usage.or(self.usage);
                self.open(index)?.complete = true;
            }
            Event::Completed { interaction } => {
                self.usage = interaction.usage.or(self.usage);
                return self
                    .finish(interaction.status, &interaction.errors.unwrap_or_default())
                    .map(Some);
            }
            Event::Error { error } if ApiError::new(&error).is_blocked() => {
                return Ok(Some(self.cut_short(StopReason::Refusal)));
            }
            Event::Error { error } => return Err(in_stream(&error)),
        }
        Ok(None)
    }

    fn usage(&self) -> Option<harness_core::Usage> {
        self.usage.map(Usage::neutral)
    }
}

impl Reply {
    fn start(
        &mut self,
        index: u64,
        step: Value,
        deltas: &mut Vec<Delta>,
    ) -> Result<(), ProviderError> {
        if self.steps.iter().any(|step| step.index == index) {
            return Err(ProviderError::stream(format!("step {index} began twice")));
        }
        let body = Body::start(step, deltas)?;
        if let Body::Call { id, .. } = &body
            && self
                .steps
                .iter()
                .any(|s| matches!(&s.body, Body::Call { id: other, .. } if other == id))
        {
            return Err(ProviderError::stream(format!("two function calls have the id `{id}`")));
        }
        self.steps.push(Step { index, body, complete: false });
        Ok(())
    }

    /// The step `index`, unless it never began or is complete.
    fn open(&mut self, index: u64) -> Result<&mut Step, ProviderError> {
        match self.steps.iter_mut().find(|step| step.index == index) {
            Some(step) if !step.complete => Ok(step),
            Some(_) => Err(ProviderError::stream(format!("step {index} goes on after its end"))),
            None => Err(ProviderError::stream(format!("step {index} goes on before its start"))),
        }
    }

    /// The reply of an interaction that ended with `status`, for the reasons in `errors`.
    fn finish(&mut self, status: String, errors: &[Value]) -> Result<ProviderEvent, ProviderError> {
        let calls = self.steps.iter().any(|step| matches!(step.body, Body::Call { .. }));
        let stop = match status.as_str() {
            "completed" if !calls => StopReason::EndTurn,
            "completed" | "requires_action" => StopReason::ToolUse,
            "incomplete" => return Ok(self.cut_short(StopReason::MaxTokens)),
            "failed" | "cancelled" => {
                if errors.iter().any(|error| ApiError::new(error).is_blocked()) {
                    return Ok(self.cut_short(StopReason::Refusal));
                }
                return Err(ended(&status, errors));
            }
            "budget_exceeded" => {
                return Err(ProviderError::new(
                    ProviderErrorKind::Other,
                    "the interaction went over its budget",
                ));
            }
            "requires_continuation" => {
                return Err(ProviderError::unsupported(
                    "the reply has to be continued in another request, which the API asks for only \
                     with a higher output token limit than 65,536",
                ));
            }
            _ => return Ok(self.cut_short(StopReason::Other(status))),
        };
        if stop == StopReason::ToolUse && !calls {
            return Err(ProviderError::stream(
                "the interaction requires an action, but holds no function call",
            ));
        }
        if let Some(step) = self.steps.iter().find(|step| !step.complete) {
            return Err(ProviderError::stream(format!(
                "the interaction ended as `{status}` before step {} did",
                step.index
            )));
        }
        let content = std::mem::take(&mut self.steps).into_iter().filter_map(|s| s.body.finish());
        Ok(self.done(content.collect(), stop))
    }

    /// A reply the model did not finish. Its last call may lack arguments, so it keeps no calls,
    /// nor the reasoning that no text followed.
    fn cut_short(&mut self, stop: StopReason) -> ProviderEvent {
        let steps = std::mem::take(&mut self.steps).into_iter();
        let kept = steps.filter(|step| match step.body {
            Body::Output(_) => true,
            Body::Thought { .. } => step.complete,
            Body::Call { .. } => false,
        });
        let mut content: Content = kept.filter_map(|step| step.body.finish()).collect();
        while matches!(content.last(), Some(Block::Thinking(_))) {
            content.pop();
        }
        self.done(content, stop)
    }

    fn done(&self, content: Content, stop: StopReason) -> ProviderEvent {
        let usage = self.usage.map(Usage::neutral).unwrap_or_default();
        ProviderEvent::Done { content, stop, usage }
    }
}

impl Body {
    /// The body of `step` as it begins, pushing the text it already holds to `deltas`.
    fn start(step: Value, deltas: &mut Vec<Delta>) -> Result<Self, ProviderError> {
        #[derive(Deserialize)]
        struct Output {
            #[serde(default)]
            content: Vec<Value>,
            error: Option<Value>,
        }
        #[derive(Deserialize)]
        struct Thought {
            #[serde(default)]
            summary: Vec<Value>,
            signature: Option<String>,
        }
        #[derive(Deserialize)]
        struct Call {
            id: String,
            name: String,
            #[serde(default)]
            arguments: Value,
            signature: Option<String>,
        }
        match type_of(&step) {
            "model_output" => {
                let Output { content, error } = read(step, "step")?;
                if let Some(error) = error {
                    return Err(in_stream(&error));
                }
                let text = texts(content, "model output")?;
                deltas.extend((!text.is_empty()).then(|| Delta::Text(text.clone())));
                Ok(Self::Output(text))
            }
            "thought" => {
                let Thought { summary, signature } = read(step, "step")?;
                let summary = texts(summary, "a thought's summary")?;
                deltas.extend((!summary.is_empty()).then(|| Delta::Thinking(summary.clone())));
                Ok(Self::Thought { summary, signature: signature.filter(|s| !s.is_empty()) })
            }
            "function_call" => {
                let Call { id, name, arguments, signature } = read(step, "step")?;
                if id.is_empty() || name.is_empty() {
                    return Err(ProviderError::stream("a function call has an empty id or name"));
                }
                if signature.is_some_and(|signature| !signature.is_empty()) {
                    return Err(ProviderError::unsupported(
                        "a function call with a signature, which a `tool_use` block cannot hold",
                    ));
                }
                Ok(Self::Call { id, name, arguments, pieces: String::new() })
            }
            other => {
                Err(ProviderError::unsupported(format!("a step of type `{other}` in model output")))
            }
        }
    }

    /// Add `delta` to the step, returning what it streams.
    fn apply(&mut self, delta: Value) -> Result<Option<Delta>, ProviderError> {
        #[derive(Deserialize)]
        struct Arguments {
            #[serde(default)]
            arguments: String,
        }
        #[derive(Deserialize)]
        struct Signature {
            #[serde(default)]
            signature: String,
        }
        #[derive(Deserialize)]
        struct Summary {
            content: Option<Value>,
        }
        let kind = type_of(&delta).to_string();
        let streamed = match (self, kind.as_str()) {
            (Self::Output(text), "text") => {
                let piece = texts(vec![delta], "model output")?;
                text.push_str(&piece);
                Delta::Text(piece)
            }
            (Self::Output(_), "text_annotation_delta") => {
                if cites(&delta) {
                    return Err(citations_unsupported());
                }
                return Ok(None);
            }
            (Self::Thought { summary, .. }, "thought_summary") => {
                let Summary { content } = read(delta, "delta")?;
                let piece = texts(content.into_iter().collect(), "a thought's summary")?;
                summary.push_str(&piece);
                Delta::Thinking(piece)
            }
            (Self::Thought { signature, .. }, "thought_signature") => {
                let Signature { signature: sent } = read(delta, "delta")?;
                if !sent.is_empty() {
                    *signature = Some(sent);
                }
                return Ok(None);
            }
            (Self::Call { id, name, pieces, .. }, "arguments_delta") => {
                let Arguments { arguments } = read(delta, "delta")?;
                pieces.push_str(&arguments);
                Delta::ToolInput { tool_use: id.clone(), name: name.clone(), json: arguments }
            }
            (body, _) => {
                return Err(ProviderError::unsupported(format!(
                    "a delta of type `{kind}` in a `{}` step",
                    body.kind()
                )));
            }
        };
        let (Delta::Text(piece) | Delta::Thinking(piece) | Delta::ToolInput { json: piece, .. }) =
            &streamed;
        Ok((!piece.is_empty()).then_some(streamed))
    }

    fn kind(&self) -> &'static str {
        match self {
            Self::Output(_) => "model_output",
            Self::Thought { .. } => "thought",
            Self::Call { .. } => "function_call",
        }
    }

    /// The block the step becomes, unless there is nothing in it.
    fn finish(self) -> Option<Block> {
        match self {
            Self::Output(text) => (!text.is_empty()).then(|| Block::text(text)),
            Self::Thought { summary, signature } => (!summary.is_empty() || signature.is_some())
                .then(|| {
                    Block::Thinking(Thinking {
                        text: summary,
                        signature,
                        api: Some(Gemini::API.into()),
                        unbound: true,
                    })
                }),
            Self::Call { id, name, arguments, pieces } => {
                let input = if !pieces.is_empty() {
                    parse_tool_input(&pieces)
                } else if arguments.is_null() {
                    Value::Object(Default::default())
                } else {
                    parse_tool_input(&arguments.to_string())
                };
                Some(Block::ToolUse(ToolUse { id, name, input }))
            }
        }
    }
}

fn type_of(value: &Value) -> &str {
    value["type"].as_str().unwrap_or_default()
}

fn read<T: DeserializeOwned>(value: Value, what: &str) -> Result<T, ProviderError> {
    let kind = type_of(&value).to_string();
    serde_json::from_value(value).map_err(|e| {
        ProviderError::stream(format!("malformed `{kind}` {what}")).with_detail(&e.to_string())
    })
}

/// The text of `items`, which are the content of `place`.
fn texts(items: Vec<Value>, place: &str) -> Result<String, ProviderError> {
    let mut all = String::new();
    for item in items {
        match (type_of(&item), item["text"].as_str()) {
            ("text", Some(_)) if cites(&item) => return Err(citations_unsupported()),
            ("text", Some(text)) => all.push_str(text),
            ("text", None) => return Err(ProviderError::stream("malformed `text` content")),
            (other, _) => {
                return Err(ProviderError::unsupported(format!("`{other}` content in {place}")));
            }
        }
    }
    Ok(all)
}

fn cites(content: &Value) -> bool {
    content["annotations"].as_array().is_some_and(|annotations| !annotations.is_empty())
}

/// A `text` block has no place for citations, and a reply without them is not what the model said.
fn citations_unsupported() -> ProviderError {
    ProviderError::unsupported("the reply cites sources, which a `text` block cannot hold")
}
