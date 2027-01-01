//! Turns a history into the steps of a request.

use std::collections::HashMap;
use std::sync::Arc;

use harness_core::Block;
use harness_core::Message;
use harness_core::ProviderError;
use harness_core::Role;
use harness_core::Source;
use harness_core::Thinking;
use harness_core::ToolResult;
use harness_provider_http::tool_input_object;
use harness_provider_http::unsupported_source;

use crate::Gemini;
use crate::wire::Content;
use crate::wire::FunctionResult;
use crate::wire::Media;
use crate::wire::Step;

/// What a failed tool result with no content of its own says.
const FAILED: &str = "The tool failed without a message.";

/// What the user says where the model takes over from another one.
const CONTINUE: &str = "Continue from here.";

/// The `system_instruction` and the `input` that `messages` are sent as.
///
/// System messages before the first other message are joined with blank lines into the instruction,
/// and so are the later ones unless `system_in_place`.
///
/// The API refuses a call since the last user input that has no thought before it, as one that
/// another provider's model made has none. So [`CONTINUE`] is sent as the user's where nothing else
/// of theirs comes between such a call and this API's next thought or the end. A later request with
/// more messages sends it in the same place.
pub(crate) fn steps(
    messages: &[Arc<Message>],
    system_in_place: bool,
) -> Result<(Option<String>, Vec<Step>), ProviderError> {
    let mut instruction = Vec::new();
    let mut steps = Vec::new();
    // What the model was given since its last output.
    let mut given = Vec::new();
    // The name of the tool each call so far is of, by the call's id.
    let mut called: HashMap<&str, &str> = HashMap::new();
    // Whether a user message with nothing to send came after everything in `given`.
    let mut user_left_out = false;
    // Whether a call since the last user input has no thought before it.
    let mut unsigned = false;
    for message in messages {
        match message.role {
            Role::System => {
                let texts = system_texts(message)?;
                if system_in_place && !(steps.is_empty() && given.is_empty()) {
                    given.extend(texts.into_iter().map(Given::System));
                } else {
                    instruction.extend(texts);
                }
            }
            Role::User => {
                let content = contents(&message.content, "user message")?;
                user_left_out = content.is_empty();
                if !content.is_empty() {
                    given.push(Given::Step(Step::UserInput { content }));
                }
            }
            Role::Tool => {
                for block in &message.content {
                    let result =
                        block.as_tool_result().ok_or_else(|| unsupported(block, "tool message"))?;
                    given.push(Given::Step(function_result(result, &called)?));
                }
            }
            Role::Assistant => {
                let output = output(message)?;
                if !output.is_empty() {
                    let is_thought = |step: &Step| matches!(step, Step::Thought { .. });
                    let thought = output.iter().position(is_thought);
                    place(&mut steps, &mut given, &mut unsigned, thought.is_some());
                    let call = output.iter().position(|s| matches!(s, Step::FunctionCall { .. }));
                    unsigned |= call.is_some_and(|call| thought.is_none_or(|at| call < at));
                    steps.extend(output);
                    user_left_out = false;
                }
                called.extend(message.tool_uses().into_iter().map(|call| (&*call.id, &*call.name)));
            }
        }
    }
    if user_left_out && given.is_empty() {
        return Err(ProviderError::unsupported(
            "Gemini cannot represent an empty user message at the end of a request",
        ));
    }
    place(&mut steps, &mut given, &mut unsigned, true);
    Ok(((!instruction.is_empty()).then(|| instruction.join("\n\n")), steps))
}

/// Something the model was given between two of its outputs.
enum Given {
    System(String),
    Step(Step),
}

/// Moves what was `given` to the end of `steps`, and [`CONTINUE`] after it if a call is `unsigned`,
/// the user gave nothing, and this API's model goes on from there.
///
/// The API takes one `system_input` between two outputs, directly before the user's input, and none
/// beside function results. Where there is no place for one, system messages are sent as the
/// user's.
fn place(steps: &mut Vec<Step>, given: &mut Vec<Given>, unsigned: &mut bool, goes_on: bool) {
    let holds = |is: fn(&Step) -> bool| given.iter().any(|g| matches!(g, Given::Step(s) if is(s)));
    let in_place = holds(|step| matches!(step, Step::UserInput { .. }))
        && !holds(|step| matches!(step, Step::FunctionResult { .. }));
    let mut system = Vec::new();
    let at = steps.len();
    for given in given.drain(..) {
        match given {
            Given::Step(step) => steps.push(step),
            Given::System(text) if in_place => system.push(text),
            Given::System(text) => {
                steps.push(Step::UserInput { content: vec![Content::text(text)] });
            }
        }
    }
    if !system.is_empty() {
        let content = vec![Content::text(system.join("\n\n"))];
        steps.insert(at, Step::SystemInput { content });
    }
    if steps[at..].iter().any(|step| matches!(step, Step::UserInput { .. })) {
        *unsigned = false;
    } else if *unsigned && goes_on {
        steps.push(Step::UserInput { content: vec![Content::text(CONTINUE)] });
        *unsigned = false;
    }
}

fn system_texts(message: &Message) -> Result<Vec<String>, ProviderError> {
    let texts = message.content.iter().map(|block| match block.as_text() {
        Some(text) => Ok(text.text.clone()),
        None => Err(unsupported(block, "system message")),
    });
    let mut texts = texts.collect::<Result<Vec<_>, _>>()?;
    texts.retain(|text| !text.is_empty());
    Ok(texts)
}

/// What the model wrote in `message`. Reasoning that is not marked as this API's is another's,
/// since every block this provider reads is.
fn output(message: &Message) -> Result<Vec<Step>, ProviderError> {
    let mut steps = Vec::new();
    for block in &message.content {
        steps.push(match block {
            Block::Thinking(Thinking { text, signature, api, .. }) => {
                if api.as_deref() != Some(Gemini::API) {
                    continue;
                }
                let summary = if text.is_empty() { vec![] } else { vec![Content::text(text)] };
                Step::Thought { signature: signature.clone(), summary }
            }
            Block::RedactedThinking(_) => continue,
            Block::ToolUse(call) => Step::FunctionCall {
                id: call.id.clone(),
                name: call.name.clone(),
                arguments: tool_input_object(&call.input),
            },
            Block::Text(_) | Block::Json(_) => {
                let content = contents(std::slice::from_ref(block), "assistant message")?;
                if content.is_empty() {
                    continue;
                }
                Step::ModelOutput { content }
            }
            Block::Image(_) | Block::Document(_) | Block::ToolResult(_) | Block::Custom(_) => {
                return Err(unsupported(block, "assistant message"));
            }
        });
    }
    Ok(steps)
}

fn function_result(
    result: &ToolResult,
    called: &HashMap<&str, &str>,
) -> Result<Step, ProviderError> {
    let name = called.get(&*result.id).ok_or_else(|| {
        ProviderError::unsupported(format!(
            "Gemini cannot represent the result of the call `{}`, which no message before it holds",
            result.id
        ))
    })?;
    let content = contents(&result.content, "tool result")?;
    let content = match (content.is_empty(), result.is_error) {
        (false, _) => FunctionResult::Parts(content),
        (true, true) => FunctionResult::Text(FAILED.into()),
        (true, false) => FunctionResult::Text(String::new()),
    };
    Ok(Step::FunctionResult {
        call_id: result.id.clone(),
        name: name.to_string(),
        result: content,
        is_error: result.is_error,
    })
}

/// Text, JSON (as its text), images and documents. Empty text says nothing and is left out.
fn contents(blocks: &[Block], place: &str) -> Result<Vec<Content>, ProviderError> {
    let mut contents = Vec::with_capacity(blocks.len());
    for block in blocks {
        contents.push(match block {
            Block::Text(text) if text.text.is_empty() => continue,
            Block::Text(text) => Content::text(&text.text),
            Block::Json(json) => Content::text(json.value.to_string()),
            Block::Image(image) => Content::Image(media(&image.source, block)?),
            Block::Document(document) => Content::Document(media(&document.source, block)?),
            Block::ToolUse(_)
            | Block::ToolResult(_)
            | Block::Thinking(_)
            | Block::RedactedThinking(_)
            | Block::Custom(_) => return Err(unsupported(block, place)),
        });
    }
    Ok(contents)
}

/// The `source` of `block`.
fn media(source: &Source, block: &Block) -> Result<Media, ProviderError> {
    match source {
        Source::Inline { media_type, data } => Ok(Media {
            data: Some(data.clone()),
            mime_type: Some(media_type.clone()),
            ..Media::default()
        }),
        Source::Url { url, media_type } => {
            Ok(Media { uri: Some(url.clone()), mime_type: media_type.clone(), ..Media::default() })
        }
        Source::File { api, file_id } if api == Gemini::API => {
            Ok(Media { uri: Some(file_id.clone()), ..Media::default() })
        }
        Source::File { .. } | Source::Reference { .. } => {
            Err(unsupported_source("Gemini", block, source))
        }
    }
}

fn unsupported(block: &Block, place: &str) -> ProviderError {
    ProviderError::unsupported(format!(
        "Gemini cannot represent a `{}` block in a {place}",
        block.tag()
    ))
}
