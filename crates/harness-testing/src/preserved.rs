use std::hash::DefaultHasher;
use std::hash::Hash;
use std::hash::Hasher;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use futures::StreamExt;
use futures::stream;
use futures::stream::BoxStream;
use harness_core::Block;
use harness_core::Content;
use harness_core::Message;
use harness_core::ModelRequest;
use harness_core::Provider;
use harness_core::ProviderError;
use harness_core::ProviderErrorKind;
use harness_core::ProviderEvent;
use harness_core::RedactedThinking;
use harness_core::Thinking;

/// A provider that binds its reasoning to what came before it, as Claude models with preserved
/// thinking do, around one that gives the replies.
///
/// Each reply gets a signed [`Thinking`] block at its start, with no text, and one with text before
/// its first tool use also a [`RedactedThinking`] block between them. The signature covers the
/// request's tools, every message before the block, the instructions included, and the blocks
/// before it in its own message. A request is refused, before the inner provider sees it, when that
/// has changed for a block it sends back, when a block is missing between two others, or when a
/// block has no signature of this provider's. Blocks may be missing at the start or the end, or all
/// of them. What the model is told besides, such as its [`ModelParams`](harness_core::ModelParams),
/// may change.
///
/// Run a conversation of several turns through it, resumed if the agent is ever resumed, to find
/// what changes its history. A run in which [`checked`](Self::checked) stays 0 has shown nothing.
///
/// Signatures depend on nothing but the request, so instances accept each other's.
pub struct PreservedThinking {
    inner: Arc<dyn Provider>,
    checked: AtomicUsize,
}

impl PreservedThinking {
    /// Sign and check around `inner`, which gives the replies.
    pub fn new(inner: Arc<dyn Provider>) -> Self {
        Self { inner, checked: AtomicUsize::new(0) }
    }

    /// How many reasoning blocks it was sent back and found unchanged.
    pub fn checked(&self) -> usize {
        self.checked.load(Ordering::SeqCst)
    }
}

impl Provider for PreservedThinking {
    fn model(&self) -> &str {
        self.inner.model()
    }

    fn complete(&self, request: ModelRequest) -> BoxStream<'static, ProviderEvent> {
        let mut read = Read::new(&request);
        for (m, message) in request.messages.iter().enumerate() {
            match read.message(message) {
                Ok(checked) => self.checked.fetch_add(checked, Ordering::SeqCst),
                Err((b, problem)) => {
                    let message = format!("messages.{m}.content.{b}: {problem}");
                    let error = ProviderError::new(ProviderErrorKind::InvalidRequest, message);
                    return stream::iter([ProviderEvent::Error(error)]).boxed();
                }
            };
        }
        let events = self.inner.complete(request);
        events
            .map(move |event| match event {
                ProviderEvent::Done { content, stop, usage } => {
                    ProviderEvent::Done { content: read.clone().sign(content), stop, usage }
                }
                event => event,
            })
            .boxed()
    }
}

/// What a model has read up to some point of a request.
#[derive(Clone)]
struct Read {
    /// Of everything but reasoning.
    before: DefaultHasher,
    /// The signature of the latest reasoning, if there is any.
    latest: Option<String>,
}

impl Read {
    fn new(request: &ModelRequest) -> Self {
        let mut before = DefaultHasher::new();
        for tool in &request.tools {
            (&tool.name, &tool.description).hash(&mut before);
            tool.input_schema.to_string().hash(&mut before);
        }
        Self { before, latest: None }
    }

    /// Reads `message` and returns how many reasoning blocks it holds, or the position of the first
    /// that does not fit and why.
    fn message(&mut self, message: &Message) -> Result<usize, (usize, &'static str)> {
        message.role.hash(&mut self.before);
        let mut checked = 0;
        for (b, block) in message.content.iter().enumerate() {
            let signature = match block {
                Block::Thinking(thinking) => thinking.signature.as_deref().unwrap_or_default(),
                Block::RedactedThinking(redacted) => &redacted.data,
                block => {
                    self.block(block);
                    continue;
                }
            };
            let Some((before, after)) = signature.split_once(" after ") else {
                return Err((b, "Invalid signature in a thinking block."));
            };
            if before != self.digest() {
                return Err((b, "The block is bound to a different conversation."));
            }
            if self.latest.as_deref().is_some_and(|latest| digest(&latest) != after) {
                return Err((b, "The thinking block that came before this one is missing."));
            }
            self.latest = Some(signature.to_string());
            checked += 1;
        }
        Ok(checked)
    }

    fn block(&mut self, block: &Block) {
        serde_json::to_string(block).expect("a block serializes").hash(&mut self.before);
    }

    fn digest(&self) -> String {
        format!("{:016x}", self.before.finish())
    }

    /// The signature of reasoning at this point.
    fn signature(&mut self) -> String {
        let after = self.latest.as_ref().map(digest).unwrap_or_default();
        let signature = format!("{} after {after}", self.digest());
        self.latest = Some(signature.clone());
        signature
    }

    /// The reply `content`, with reasoning.
    fn sign(mut self, content: Content) -> Content {
        harness_core::Role::Assistant.hash(&mut self.before);
        let signature = Some(self.signature());
        let mut signed = vec![Block::Thinking(Thinking {
            text: String::new(),
            signature,
            ..Default::default()
        })];
        for block in content {
            let first_call = matches!(block, Block::ToolUse(_))
                && !signed.iter().any(|b| matches!(b, Block::ToolUse(_)));
            if first_call && signed.len() > 1 {
                let data = self.signature();
                signed.push(Block::RedactedThinking(RedactedThinking { data, api: None }));
            }
            self.block(&block);
            signed.push(block);
        }
        signed
    }
}

fn digest(value: &impl Hash) -> String {
    let mut hasher = DefaultHasher::new();
    value.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

#[cfg(test)]
mod tests {
    use harness_core::ModelParams;
    use harness_core::Role;
    use harness_core::ToolResult;
    use harness_core::ToolSpec;
    use serde_json::json;

    use super::*;
    use crate::ScriptedProvider;
    use crate::Step;

    fn tool(description: &str) -> ToolSpec {
        ToolSpec {
            name: "echo".into(),
            description: description.into(),
            input_schema: json!({"type": "object"}),
        }
    }

    async fn reply(
        provider: &PreservedThinking,
        request: &ModelRequest,
    ) -> Result<Content, String> {
        match provider.complete(request.clone()).collect::<Vec<_>>().await.pop().unwrap() {
            ProviderEvent::Done { content, .. } => Ok(content),
            ProviderEvent::Error(error) => {
                assert_eq!(error.kind, ProviderErrorKind::InvalidRequest);
                Err(error.message)
            }
            ProviderEvent::Delta(_) | ProviderEvent::Usage(_) => {
                panic!("a stream ends with its reply or an error")
            }
        }
    }

    /// A conversation whose messages 2 and 4 are replies, with three blocks of reasoning.
    async fn conversation() -> (PreservedThinking, ModelRequest) {
        let steps =
            [Step::tool_use("a", "echo", json!({})).text_before("one moment"), Step::text("done")];
        let inner =
            ScriptedProvider::new(steps.into_iter().chain((0..9).map(|_| Step::text("ok"))));
        let provider = PreservedThinking::new(Arc::new(inner));
        let result =
            ToolResult { id: "a".into(), content: vec![], is_error: false, error_kind: None };
        let mut request = ModelRequest {
            messages: vec![Arc::new(Message::system("be brief")), Arc::new(Message::user("go"))],
            tools: vec![tool("Echo")],
            params: ModelParams::new(),
        };
        for next in [Message::tool_results(vec![result]), Message::user("more")] {
            let content = reply(&provider, &request).await.unwrap();
            request.messages.push(Arc::new(Message::new(Role::Assistant, content)));
            request.messages.push(Arc::new(next));
        }
        (provider, request)
    }

    fn change(request: &mut ModelRequest, message: usize, change: impl FnOnce(&mut Content)) {
        change(&mut Arc::make_mut(&mut request.messages[message]).content);
    }

    #[tokio::test]
    async fn a_conversation_that_only_grows_is_accepted() {
        let (provider, mut request) = conversation().await;
        let before = provider.checked();
        request.params = ModelParams::new().disable_thinking();
        reply(&provider, &request).await.unwrap();
        assert_eq!(provider.checked() - before, 3);
    }

    #[tokio::test]
    async fn a_change_before_reasoning_is_refused() {
        let system = |r: &mut ModelRequest| r.messages[0] = Arc::new(Message::system("be verbose"));
        let gone = |r: &mut ModelRequest| drop(r.messages.remove(1));
        let tools = |r: &mut ModelRequest| r.tools[0] = tool("Repeat");
        let own = |r: &mut ModelRequest| change(r, 2, |c| c[1] = Block::text("two moments"));
        let result = |r: &mut ModelRequest| r.messages[3] = Arc::new(Message::user("no result"));
        type Change<'a> = &'a dyn Fn(&mut ModelRequest);
        let changes: [(&str, Change<'_>); 5] = [
            ("messages.2.content.0", &system),
            ("messages.1.content.0", &gone),
            ("messages.2.content.0", &tools),
            ("messages.2.content.2", &own),
            ("messages.4.content.0", &result),
        ];
        for (at, change) in changes {
            let (provider, mut request) = conversation().await;
            change(&mut request);
            let error = reply(&provider, &request).await.unwrap_err();
            assert_eq!(error, format!("{at}: The block is bound to a different conversation."));
        }
    }

    #[tokio::test]
    async fn reasoning_may_be_missing_from_an_end_but_not_in_between() {
        let without = |blocks: &[(usize, usize)]| {
            let blocks = blocks.to_vec();
            async move {
                let (provider, mut request) = conversation().await;
                for (message, block) in blocks {
                    change(&mut request, message, |content| drop(content.remove(block)));
                }
                reply(&provider, &request).await
            }
        };
        without(&[(2, 0)]).await.unwrap();
        without(&[(2, 2), (2, 0)]).await.unwrap();
        without(&[(4, 0)]).await.unwrap();
        without(&[(4, 0), (2, 2), (2, 0)]).await.unwrap();
        let error = without(&[(2, 2)]).await.unwrap_err();
        assert!(error.starts_with("messages.4.content.0") && error.contains("missing"), "{error}");
    }

    #[tokio::test]
    async fn reasoning_it_did_not_sign_is_refused() {
        let (provider, mut request) = conversation().await;
        let unsigned = Thinking { text: "hm".into(), ..Default::default() };
        change(&mut request, 2, |content| content[0] = unsigned.into());
        let error = reply(&provider, &request).await.unwrap_err();
        assert!(error.contains("Invalid signature"), "{error}");
    }
}
