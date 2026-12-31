//! `ModelCall` middleware that finds what the application's references stand for.

use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;

use async_trait::async_trait;
use futures::StreamExt;
use futures::TryStreamExt;
use futures::future::BoxFuture;
use futures::stream;
use harness_core::Block;
use harness_core::Content;
use harness_core::Error;
use harness_core::ModelRequest;
use harness_core::Outcome;
use harness_core::Result;
use harness_core::Source;
use harness_core::middleware::Middleware;
use harness_core::middleware::ModelCall;
use harness_core::middleware::ModelCallReq;
use harness_core::middleware::Next;

/// How many references of one request are resolved at once.
const CONCURRENT: usize = 16;

type Resolve = dyn Fn(String) -> BoxFuture<'static, Result<Source>> + Send + Sync;

/// Puts the bytes, a URL or an uploaded file in the place of each
/// [`Reference`](Source::Reference) that an image or a document of an outgoing request holds, those
/// in tool results included. Only the request changes: the history and the journal keep the
/// reference.
///
/// The function given is called once in each request for each reference in it. If it fails, so does
/// the model call, with that error and without reaching the provider. If it returns another
/// reference, the provider refuses the request.
///
/// It must return the same bytes for the same reference in every request of a conversation: a
/// provider that [binds reasoning](harness_core::without_bound_thinking) to what came before it
/// may refuse a request in which they have changed, and one that caches reads them again. Whether
/// the agent may see what a reference names is also for the function to decide.
///
/// ```
/// use harness_core::Document;
/// use harness_core::Error;
/// use harness_core::Message;
/// use harness_core::Role;
/// use harness_core::Source;
/// use harness_middleware::ResolveMedia;
///
/// # async fn read_upload(name: &str) -> std::io::Result<Vec<u8>> { Ok(name.into()) }
/// let uploads = ResolveMedia::new(|name| async move {
///     let bytes = read_upload(&name).await.map_err(|e| Error::Failed(e.to_string()))?;
///     Ok(Source::inline("application/pdf", &bytes))
/// });
/// let lease = Document::new(Source::reference("lease")).with_title("lease.pdf");
/// let message = Message::new(Role::User, vec![lease.into()]);
/// ```
pub struct ResolveMedia {
    resolve: Box<Resolve>,
}

impl ResolveMedia {
    /// Resolve references with `resolve`.
    pub fn new<F, Fut>(resolve: F) -> Self
    where
        F: Fn(String) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Source>> + Send + 'static,
    {
        Self { resolve: Box::new(move |reference| Box::pin(resolve(reference))) }
    }

    /// Resolve the references in `request`. A message that holds none is kept as the same `Arc`.
    /// If this fails, `request` is as it was.
    pub async fn apply(&self, request: &mut ModelRequest) -> Result<()> {
        let mut references = HashSet::new();
        for message in &request.messages {
            collect(&message.content, &mut references);
        }
        let resolving = references.into_iter().map(|reference| {
            let source = (self.resolve)(reference.to_string());
            async move { Ok::<_, Error>((reference.to_string(), source.await?)) }
        });
        let resolving: Vec<_> = resolving.collect();
        let sources: HashMap<String, Source> =
            stream::iter(resolving).buffer_unordered(CONCURRENT).try_collect().await?;
        if sources.is_empty() {
            return Ok(());
        }
        for message in &mut request.messages {
            let mut held = HashSet::new();
            collect(&message.content, &mut held);
            if !held.is_empty() {
                let mut content = message.content.clone();
                replace(&mut content, &sources);
                *message = Arc::new(message.with_content(content));
            }
        }
        Ok(())
    }
}

/// Add the references in `content` to `found`.
fn collect<'a>(content: &'a [Block], found: &mut HashSet<&'a str>) {
    for block in content {
        let source = match block {
            Block::Image(image) => &image.source,
            Block::Document(document) => &document.source,
            Block::ToolResult(result) => {
                collect(&result.content, found);
                continue;
            }
            Block::Text(_)
            | Block::Json(_)
            | Block::ToolUse(_)
            | Block::Thinking(_)
            | Block::RedactedThinking(_)
            | Block::Custom(_) => continue,
        };
        if let Source::Reference { reference } = source {
            found.insert(reference);
        }
    }
}

/// Put the source of `sources` in the place of each reference in `content`.
fn replace(content: &mut Content, sources: &HashMap<String, Source>) {
    for block in content {
        let source = match block {
            Block::Image(image) => &mut image.source,
            Block::Document(document) => &mut document.source,
            Block::ToolResult(result) => {
                replace(&mut result.content, sources);
                continue;
            }
            Block::Text(_)
            | Block::Json(_)
            | Block::ToolUse(_)
            | Block::Thinking(_)
            | Block::RedactedThinking(_)
            | Block::Custom(_) => continue,
        };
        if let Source::Reference { reference } = source
            && let Some(found) = sources.get(reference)
        {
            *source = found.clone();
        }
    }
}

#[async_trait]
impl Middleware<ModelCall> for ResolveMedia {
    async fn handle(&self, mut req: ModelCallReq, next: Next<ModelCall>) -> Result<Outcome> {
        self.apply(&mut req.request).await?;
        next.run(req).await
    }
}
