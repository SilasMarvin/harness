use std::collections::HashMap;
use std::collections::VecDeque;
use std::future::Future;
use std::num::NonZeroUsize;
use std::sync::Mutex;

use futures::FutureExt;
use futures::StreamExt;
use futures::future::BoxFuture;
use futures::future::Shared;
use futures::stream::BoxStream;
use harness_core::Block;
use harness_core::Content;
use harness_core::Delta;
use harness_core::ModelRequest;
use harness_core::Provider;
use harness_core::ProviderError;
use harness_core::ProviderErrorKind;
use harness_core::ProviderEvent;
use harness_core::StopReason;
use harness_core::ToolUse;
use harness_core::Usage;
use serde_json::Value;

/// One scripted model response.
///
/// A reply with tool uses stops with [`StopReason::ToolUse`]; any other reply stops with
/// [`StopReason::EndTurn`]. [`Step::stop`] overrides either.
#[derive(Clone, Debug)]
pub struct Step {
    kind: StepKind,
    gate: Option<Gate>,
}

#[derive(Clone)]
struct Gate(Shared<BoxFuture<'static, ()>>);

impl std::fmt::Debug for Gate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Gate")
    }
}

#[derive(Clone, Debug)]
enum StepKind {
    Reply(Reply),
    /// `usage`, if the provider says it before it fails.
    Error {
        error: ProviderError,
        usage: Option<Usage>,
    },
}

#[derive(Clone, Debug)]
struct Reply {
    text: Option<String>,
    streamed: bool,
    /// The most characters of a tool use's input in one delta; `None` for the whole input.
    input_piece: Option<NonZeroUsize>,
    tool_uses: Vec<ToolUse>,
    usage: Usage,
    stop: Option<StopReason>,
    /// Stream this many characters of the text, then never finish.
    stall_after: Option<usize>,
}

impl Step {
    pub fn text(text: impl Into<String>) -> Self {
        Self::reply(Some(text.into()), Vec::new())
    }

    pub fn tool_use(id: impl Into<String>, name: impl Into<String>, input: Value) -> Self {
        Self::reply(None, vec![ToolUse { id: id.into(), name: name.into(), input }])
    }

    pub fn tool_uses<I, S, N>(uses: I) -> Self
    where
        I: IntoIterator<Item = (S, N, Value)>,
        S: Into<String>,
        N: Into<String>,
    {
        let tool_uses = uses
            .into_iter()
            .map(|(id, name, input)| ToolUse { id: id.into(), name: name.into(), input })
            .collect();
        Self::reply(None, tool_uses)
    }

    /// The provider stream yields a [`ProviderErrorKind::Other`] error with `message` for this
    /// call.
    pub fn error(message: impl Into<String>) -> Self {
        Self::provider_error(ProviderError::new(ProviderErrorKind::Other, message))
    }

    /// The provider stream yields `error` for this call.
    pub fn provider_error(error: ProviderError) -> Self {
        Self { kind: StepKind::Error { error, usage: None }, gate: None }
    }

    /// Put a text block before this reply's tool uses.
    ///
    /// # Panics
    ///
    /// On an error step.
    pub fn text_before(mut self, text: impl Into<String>) -> Self {
        self.reply_mut("text_before").text = Some(text.into());
        self
    }

    /// Stream this reply before the final content: its text as one delta per character, then each
    /// tool use's input in deltas of at most `tool_input_piece` characters, or as one delta when
    /// `None`.
    ///
    /// # Panics
    ///
    /// On an error step.
    pub fn streamed(mut self, tool_input_piece: Option<NonZeroUsize>) -> Self {
        let reply = self.reply_mut("streamed");
        reply.streamed = true;
        reply.input_piece = tool_input_piece;
        self
    }

    /// Stream the first `chars` characters of this reply's text, one delta per character, then
    /// never finish: the call runs until it is stopped.
    ///
    /// # Panics
    ///
    /// On an error step.
    pub fn stall_after(mut self, chars: usize) -> Self {
        self.reply_mut("stall_after").stall_after = Some(chars);
        self
    }

    /// Hold this step until `ready` completes: the call's stream yields nothing before then. The
    /// call's request is recorded when the call is made.
    pub fn after(mut self, ready: impl Future<Output = ()> + Send + 'static) -> Self {
        self.gate = Some(Gate(ready.boxed().shared()));
        self
    }

    /// Report `usage` for this reply. An error step, or a reply that [stalls](Self::stall_after),
    /// reports it before anything else, as what the call has used so far.
    pub fn usage(mut self, usage: Usage) -> Self {
        match &mut self.kind {
            StepKind::Reply(reply) => reply.usage = usage,
            StepKind::Error { usage: said, .. } => *said = Some(usage),
        }
        self
    }

    /// Stop with `reason` instead of the one implied by the reply's tool calls.
    ///
    /// # Panics
    ///
    /// On an error step.
    pub fn stop(mut self, reason: StopReason) -> Self {
        self.reply_mut("stop").stop = Some(reason);
        self
    }

    fn reply(text: Option<String>, tool_uses: Vec<ToolUse>) -> Self {
        Self {
            kind: StepKind::Reply(Reply {
                text,
                streamed: false,
                input_piece: None,
                tool_uses,
                usage: Usage::default(),
                stop: None,
                stall_after: None,
            }),
            gate: None,
        }
    }

    fn reply_mut(&mut self, setter: &str) -> &mut Reply {
        match &mut self.kind {
            StepKind::Reply(reply) => reply,
            StepKind::Error { .. } => panic!("Step::{setter} on an error step, which has no reply"),
        }
    }

    fn into_stream(self) -> BoxStream<'static, ProviderEvent> {
        let events = match Self::stalled(&self.kind) {
            Some(streamed) => {
                futures::stream::iter(streamed).chain(futures::stream::pending()).boxed()
            }
            None => futures::stream::iter(Self::events(self.kind)).boxed(),
        };
        match self.gate {
            None => events.boxed(),
            Some(Gate(ready)) => ready.map(|()| events).flatten_stream().boxed(),
        }
    }

    /// What a reply that stalls streams.
    fn stalled(kind: &StepKind) -> Option<Vec<ProviderEvent>> {
        let StepKind::Reply(Reply { text, usage, stall_after: Some(chars), .. }) = kind else {
            return None;
        };
        let text = text.as_deref().unwrap_or_default().chars().take(*chars);
        let used = Some(*usage).filter(|usage| *usage != Usage::default());
        let text = text.map(|c| ProviderEvent::Delta(Delta::Text(c.into())));
        Some(used.map(ProviderEvent::Usage).into_iter().chain(text).collect())
    }

    fn events(kind: StepKind) -> Vec<ProviderEvent> {
        let Reply { text, streamed, input_piece, tool_uses, usage, stop, stall_after: _ } =
            match kind {
                StepKind::Error { error, usage } => {
                    let used = usage.map(ProviderEvent::Usage).into_iter();
                    return used.chain([ProviderEvent::Error(error)]).collect();
                }
                StepKind::Reply(reply) => reply,
            };
        let mut events = Vec::new();
        let mut content: Content = Vec::new();
        if let Some(text) = text.filter(|t| !t.is_empty()) {
            if streamed {
                events.extend(text.chars().map(|c| ProviderEvent::Delta(Delta::Text(c.into()))));
            }
            content.push(Block::text(text));
        }
        let stop = stop.unwrap_or(if tool_uses.is_empty() {
            StopReason::EndTurn
        } else {
            StopReason::ToolUse
        });
        if streamed {
            for t in &tool_uses {
                let json: Vec<char> = t.input.to_string().chars().collect();
                let piece = input_piece.map_or(json.len(), NonZeroUsize::get);
                events.extend(json.chunks(piece).map(|piece| {
                    ProviderEvent::Delta(Delta::ToolInput {
                        tool_use: t.id.clone(),
                        name: t.name.clone(),
                        json: piece.iter().collect(),
                    })
                }));
            }
        }
        content.extend(tool_uses.into_iter().map(Block::ToolUse));
        events.push(ProviderEvent::Done { content, stop, usage });
        events
    }
}

/// A [`Provider`] that answers each `complete` call with the next [`Step`] of its script
/// ([`keyed`](Self::keyed) picks one per request); an exhausted script yields a "script exhausted"
/// error.
pub struct ScriptedProvider {
    key: Option<KeyFn>,
    scripts: Mutex<HashMap<String, VecDeque<Step>>>,
    requests: Mutex<Vec<ModelRequest>>,
}

type KeyFn = Box<dyn Fn(&ModelRequest) -> String + Send + Sync>;

impl ScriptedProvider {
    /// The provider's [`model`](Provider::model).
    pub const MODEL: &str = "scripted";

    pub fn new(steps: impl IntoIterator<Item = Step>) -> Self {
        Self::with_scripts(None, [(String::new(), steps)])
    }

    /// A provider with one script per key: each call takes the next step of the script that
    /// `key` names for its request. A call whose key names no script yields a "no script for key"
    /// error, and one whose script is exhausted a "script exhausted for key" error.
    ///
    /// Keying by the first user message scripts each sub-agent by its prompt, whatever order
    /// concurrent sub-agents call in:
    ///
    /// ```
    /// use harness_core::Role;
    /// use harness_testing::ScriptedProvider;
    /// use harness_testing::Step;
    ///
    /// let provider = ScriptedProvider::keyed(
    ///     |request| {
    ///         let first = request.messages.iter().find(|m| m.role == Role::User);
    ///         first.map(|m| m.text()).unwrap_or_default()
    ///     },
    ///     [
    ///         ("summarize a", vec![Step::text("a, summarized")]),
    ///         ("summarize b", vec![Step::text("b")]),
    ///     ],
    /// );
    /// ```
    ///
    /// # Panics
    ///
    /// If `scripts` holds a key twice.
    pub fn keyed<K, S>(
        key: impl Fn(&ModelRequest) -> String + Send + Sync + 'static,
        scripts: impl IntoIterator<Item = (K, S)>,
    ) -> Self
    where
        K: Into<String>,
        S: IntoIterator<Item = Step>,
    {
        Self::with_scripts(Some(Box::new(key)), scripts)
    }

    fn with_scripts<K, S>(key: Option<KeyFn>, scripts: impl IntoIterator<Item = (K, S)>) -> Self
    where
        K: Into<String>,
        S: IntoIterator<Item = Step>,
    {
        let mut scripts_by_key = HashMap::new();
        for (k, s) in scripts {
            let k = k.into();
            assert!(!scripts_by_key.contains_key(&k), "duplicate script key {k:?}");
            scripts_by_key.insert(k, s.into_iter().collect());
        }
        Self { key, scripts: Mutex::new(scripts_by_key), requests: Mutex::new(Vec::new()) }
    }

    /// Number of `complete` calls so far, including ones past the end of a script or with no
    /// script.
    pub fn calls(&self) -> usize {
        self.requests.lock().unwrap().len()
    }

    /// Every request received, in call order.
    pub fn requests(&self) -> Vec<ModelRequest> {
        self.requests.lock().unwrap().clone()
    }
}

impl Provider for ScriptedProvider {
    fn model(&self) -> &str {
        Self::MODEL
    }

    fn complete(&self, request: ModelRequest) -> BoxStream<'static, ProviderEvent> {
        let key = self.key.as_ref().map_or_else(String::new, |key| key(&request));
        self.requests.lock().unwrap().push(request);
        let error = match self.scripts.lock().unwrap().get_mut(&key).map(VecDeque::pop_front) {
            Some(Some(step)) => return step.into_stream(),
            Some(None) if self.key.is_some() => format!("script exhausted for key {key:?}"),
            Some(None) => "script exhausted".into(),
            None => format!("no script for key {key:?}"),
        };
        futures::stream::iter(script_error(error)).boxed()
    }
}

fn script_error(message: String) -> [ProviderEvent; 1] {
    [ProviderEvent::Error(ProviderError::new(ProviderErrorKind::Other, message))]
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use harness_core::Message;

    use super::*;

    fn request(user: &str) -> ModelRequest {
        ModelRequest {
            messages: vec![Arc::new(Message::user(user))],
            tools: Vec::new(),
            params: Default::default(),
        }
    }

    fn reply(provider: &ScriptedProvider, user: &str) -> Result<String, String> {
        let events =
            futures::executor::block_on(provider.complete(request(user)).collect::<Vec<_>>());
        match events.into_iter().next() {
            Some(ProviderEvent::Done { content, .. }) => Ok(harness_core::render_text(&content)),
            Some(ProviderEvent::Error(e)) => Err(e.to_string()),
            other => panic!("unexpected event {other:?}"),
        }
    }

    #[test]
    fn a_keyed_provider_answers_each_call_from_the_script_its_key_names() {
        let provider = ScriptedProvider::keyed(
            |r| r.messages[0].text(),
            [("a", vec![Step::text("a1"), Step::text("a2")]), ("b", vec![Step::text("b1")])],
        );
        assert_eq!(reply(&provider, "b").unwrap(), "b1");
        assert_eq!(reply(&provider, "a").unwrap(), "a1");
        assert!(reply(&provider, "b").unwrap_err().contains("script exhausted for key \"b\""));
        assert_eq!(reply(&provider, "a").unwrap(), "a2");
        assert!(reply(&provider, "c").unwrap_err().contains("no script for key \"c\""));
        assert_eq!(provider.calls(), 5);
    }

    #[test]
    fn a_step_after_a_future_streams_once_it_completes() {
        let ready = Arc::new(tokio::sync::Notify::new());
        let notified = ready.clone();
        let provider = ScriptedProvider::new([
            Step::text("held").after(async move { notified.notified().await }),
            Step::text("next"),
        ]);
        let mut held = provider.complete(request("a"));
        assert!(held.next().now_or_never().is_none());
        assert_eq!(provider.calls(), 1);
        assert_eq!(reply(&provider, "b").unwrap(), "next");
        assert!(held.next().now_or_never().is_none());
        ready.notify_one();
        let done = futures::executor::block_on(held.next());
        assert!(matches!(done, Some(ProviderEvent::Done { .. })), "{done:?}");
    }

    #[test]
    fn a_stalled_step_streams_its_first_characters_and_never_finishes() {
        let provider = ScriptedProvider::new([Step::text("hello world").stall_after(5)]);
        let mut stream = provider.complete(request("a"));
        let mut text = String::new();
        for _ in 0..5 {
            match stream.next().now_or_never() {
                Some(Some(ProviderEvent::Delta(Delta::Text(t)))) => text.push_str(&t),
                other => panic!("{other:?}"),
            }
        }
        assert_eq!(text, "hello");
        assert!(stream.next().now_or_never().is_none());
    }

    #[test]
    fn a_tool_input_streams_in_pieces_that_concatenate_to_its_json() {
        let input = serde_json::json!({"path": "a/b"});
        let step = Step::tool_use("t1", "read", input.clone()).streamed(NonZeroUsize::new(4));
        let provider = ScriptedProvider::new([step]);
        let events =
            futures::executor::block_on(provider.complete(request("a")).collect::<Vec<_>>());
        let pieces: Vec<String> = events
            .iter()
            .filter_map(|e| match e {
                ProviderEvent::Delta(Delta::ToolInput { tool_use, json, .. }) => {
                    assert_eq!(tool_use, "t1");
                    Some(json.clone())
                }
                _ => None,
            })
            .collect();
        assert_eq!(pieces, ["{\"pa", "th\":", "\"a/b", "\"}"]);
        assert_eq!(pieces.concat(), input.to_string());
    }

    #[test]
    fn a_reply_setter_on_an_error_step_panics() {
        let setters: [fn(Step) -> Step; 4] = [
            |step| step.stall_after(1),
            |step| step.text_before("x"),
            |step| step.streamed(None),
            |step| step.stop(StopReason::EndTurn),
        ];
        for set in setters {
            assert!(std::panic::catch_unwind(|| set(Step::error("e"))).is_err());
        }
    }

    #[test]
    #[should_panic(expected = "duplicate script key \"a\"")]
    fn a_keyed_provider_refuses_a_repeated_key() {
        ScriptedProvider::keyed(|_| String::new(), [("a", vec![]), ("a", vec![Step::text("a")])]);
    }

    #[test]
    fn an_exhausted_single_script_does_not_name_a_key() {
        let provider = ScriptedProvider::new([]);
        assert!(reply(&provider, "x").unwrap_err().ends_with("script exhausted"));
    }
}
