//! `ModelCall` middleware that adds retrieved documents to the request.

use std::sync::Arc;

use async_trait::async_trait;
use harness_core::Message;
use harness_core::Middleware;
use harness_core::ModelCall;
use harness_core::ModelCallReq;
use harness_core::Next;
use harness_core::Outcome;
use harness_core::Result;
use harness_core::Role;

/// Finds documents relevant to a query.
#[async_trait]
pub trait Retriever: Send + Sync {
    /// Documents relevant to `query`, most relevant first.
    async fn retrieve(&self, query: &str) -> Result<Vec<String>>;
}

/// Retrieves documents for the text of the most recent user message and adds them to the request
/// as one system message: `preamble`, a blank line, then the documents separated by blank lines.
/// The message goes right after the request's leading system messages, so providers that hoist
/// system messages see it after the agent's own system prompt. Only the request is rewritten; the
/// agent's history keeps no retrieved context.
///
/// Nothing is added when the latest user message has no text or nothing is retrieved. A retriever
/// error fails the model call.
pub struct Rag {
    retriever: Arc<dyn Retriever>,
    preamble: String,
}

impl Rag {
    /// Retrieve with `retriever` and introduce the documents with `preamble`.
    pub fn new(retriever: Arc<dyn Retriever>, preamble: impl Into<String>) -> Self {
        Self { retriever, preamble: preamble.into() }
    }
}

#[async_trait]
impl Middleware<ModelCall> for Rag {
    async fn handle(&self, mut req: ModelCallReq, next: Next<ModelCall>) -> Result<Outcome> {
        let messages = &mut req.request.messages;
        let query = messages.iter().rev().find(|m| m.role == Role::User).map(|m| m.text());
        let Some(query) = query.filter(|q| !q.trim().is_empty()) else {
            return next.run(req).await;
        };
        let docs = self.retriever.retrieve(&query).await?;
        if docs.is_empty() {
            return next.run(req).await;
        }
        let context = format!("{}\n\n{}", self.preamble, docs.join("\n\n"));
        let at = messages.iter().take_while(|m| m.role == Role::System).count();
        messages.insert(at, Arc::new(Message::system(context)));
        next.run(req).await
    }
}
