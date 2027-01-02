//! `ModelCall` middleware that finds what the application's references stand for.

use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;

use async_trait::async_trait;
use futures::StreamExt;
use futures::TryFutureExt;
use futures::TryStreamExt;
use futures::future::BoxFuture;
use futures::stream;
use harness_core::Block;
use harness_core::Content;
use harness_core::Error;
use harness_core::Message;
use harness_core::Outcome;
use harness_core::Result;
use harness_core::Source;
use harness_core::middleware::Middleware;
use harness_core::middleware::ModelCall;
use harness_core::middleware::ModelCallReq;
use harness_core::middleware::Next;

/// How many references of one request are resolved at once.
const CONCURRENT: usize = 16;

type Resolve = dyn Fn(String) -> BoxFuture<'static, Result<Found>> + Send + Sync;

/// What a reference stands for.
enum Found {
    /// Takes the place of the reference in its block.
    Source(Source),
    /// Take the place of the block.
    Blocks(Content),
}

/// Puts the bytes, a URL or an uploaded file in the place of each
/// [`Reference`](Source::Reference) that an image or a document of an outgoing request holds, those
/// in tool results included. One made with [`blocks`](Self::blocks) replaces the image or document
/// itself. Only the request changes: the history and the journal keep the reference.
///
/// The function given is called once in each request for each reference in it. If it fails, so does
/// the model call, with that error and without reaching the provider. If it returns another
/// reference, the provider refuses the request.
///
/// It should return the same for the same reference in every request of a conversation: a provider
/// that [binds reasoning](harness_core::without_bound_thinking) to what came before it may refuse a
/// request in which that has changed, and one that caches reads it again. Whether the agent may see
/// what a reference names is also for the function to decide.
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
        Self::of(move |reference| resolve(reference).map_ok(Found::Source))
    }

    /// Put the blocks that `resolve` returns for a reference in the place of each image and
    /// document that holds it, for references whose kind is known only once they are looked up: a
    /// file may turn out to be an image, a document or plain text. The block that is replaced goes
    /// whole, with a document's title.
    ///
    /// The blocks may be text, JSON, images and documents. No blocks, or any other, fail the model
    /// call.
    ///
    /// ```
    /// use harness_core::Block;
    /// use harness_core::Document;
    /// use harness_core::Error;
    /// use harness_core::Source;
    /// use harness_middleware::ResolveMedia;
    ///
    /// # async fn read_upload(name: &str) -> std::io::Result<Vec<u8>> { Ok(name.into()) }
    /// let uploads = ResolveMedia::blocks(|name| async move {
    ///     let bytes = read_upload(&name).await.map_err(|e| Error::Failed(e.to_string()))?;
    ///     Ok(vec![match String::from_utf8(bytes) {
    ///         Ok(text) => Block::text(format!("{name}:\n{text}")),
    ///         Err(e) => {
    ///             let pdf = Source::inline("application/pdf", e.as_bytes());
    ///             Document::new(pdf).with_title(name).into()
    ///         }
    ///     }])
    /// });
    /// ```
    pub fn blocks<F, Fut>(resolve: F) -> Self
    where
        F: Fn(String) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Content>> + Send + 'static,
    {
        Self::of(move |reference| {
            let found = resolve(reference.clone());
            async move {
                let blocks = found.await?;
                let other = blocks.iter().find(|block| {
                    !matches!(
                        block,
                        Block::Text(_) | Block::Json(_) | Block::Image(_) | Block::Document(_)
                    )
                });
                let held = match other {
                    Some(block) => format!("a `{}` block", block.tag()),
                    None if blocks.is_empty() => "no blocks".into(),
                    None => return Ok(Found::Blocks(blocks)),
                };
                let what = format!("the reference `{reference}` was resolved to {held}");
                Err(Error::Failed(what))
            }
        })
    }

    fn of<F, Fut>(resolve: F) -> Self
    where
        F: Fn(String) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Found>> + Send + 'static,
    {
        Self { resolve: Box::new(move |reference| Box::pin(resolve(reference))) }
    }

    /// Resolve the references in `messages`, as the middleware does in each request: for a request
    /// that no middleware sees, such as one that counts tokens. A message that holds none is kept
    /// as the same `Arc`. If this fails, `messages` are as they were.
    pub async fn apply(&self, messages: &mut [Arc<Message>]) -> Result<()> {
        let mut references = HashSet::new();
        for message in &*messages {
            collect(&message.content, &mut references);
        }
        let resolving = references.into_iter().map(|reference| {
            let found = (self.resolve)(reference.to_string());
            async move { Ok::<_, Error>((reference.to_string(), found.await?)) }
        });
        let resolving: Vec<_> = resolving.collect();
        let found: HashMap<String, Found> =
            stream::iter(resolving).buffer_unordered(CONCURRENT).try_collect().await?;
        if found.is_empty() {
            return Ok(());
        }
        for message in messages {
            let mut held = HashSet::new();
            collect(&message.content, &mut held);
            if !held.is_empty() {
                let mut content = message.content.clone();
                replace(&mut content, &found);
                *message = Arc::new(message.with_content(content));
            }
        }
        Ok(())
    }
}

/// The reference that `block` holds itself, if it is an image or a document with one.
fn reference(block: &Block) -> Option<&str> {
    let source = match block {
        Block::Image(image) => &image.source,
        Block::Document(document) => &document.source,
        Block::Text(_)
        | Block::Json(_)
        | Block::ToolUse(_)
        | Block::ToolResult(_)
        | Block::Thinking(_)
        | Block::RedactedThinking(_)
        | Block::Custom(_) => return None,
    };
    match source {
        Source::Reference { reference } => Some(reference),
        Source::Inline { .. } | Source::Url { .. } | Source::File { .. } => None,
    }
}

/// Add the references in `content` to `held`.
fn collect<'a>(content: &'a [Block], held: &mut HashSet<&'a str>) {
    for block in content {
        if let Block::ToolResult(result) = block {
            collect(&result.content, held);
        }
        held.extend(reference(block));
    }
}

/// Put what was `found` in the place of each reference in `content`.
fn replace(content: &mut Content, found: &HashMap<String, Found>) {
    for mut block in std::mem::take(content) {
        match (reference(&block).and_then(|reference| found.get(reference)), &mut block) {
            (Some(Found::Blocks(blocks)), _) => {
                content.extend(blocks.iter().cloned());
                continue;
            }
            (Some(Found::Source(source)), Block::Image(image)) => image.source = source.clone(),
            (Some(Found::Source(source)), Block::Document(document)) => {
                document.source = source.clone();
            }
            (_, Block::ToolResult(result)) => replace(&mut result.content, found),
            _ => {}
        }
        content.push(block);
    }
}

#[async_trait]
impl Middleware<ModelCall> for ResolveMedia {
    async fn handle(&self, mut req: ModelCallReq, next: Next<ModelCall>) -> Result<Outcome> {
        self.apply(&mut req.request.messages).await?;
        next.run(req).await
    }
}
