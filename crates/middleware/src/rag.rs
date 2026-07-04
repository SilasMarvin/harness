//! Retrieval middleware for `ModelCall`. Inserts retrieved context into the request.

use std::sync::Arc;

use async_trait::async_trait;
use harness_core::content::Message;
use harness_core::content::Role;
use harness_core::content::Text;
use harness_core::context::Cx;
use harness_core::error::Result;
use harness_core::middleware::InLoopMiddleware;
use harness_core::middleware::ModelCall;
use harness_core::middleware::Next;
use harness_core::middleware::Outcome;
use harness_core::provider::Request;

#[async_trait]
pub trait Retriever: Send + Sync {
    async fn retrieve(&self, query: &str) -> Result<Vec<String>>;
}

pub struct Rag {
    pub retriever: Arc<dyn Retriever>,
    pub system_template: String,
}

impl Rag {
    pub fn new(retriever: Arc<dyn Retriever>, system_template: impl Into<String>) -> Arc<Self> {
        Arc::new(Self { retriever, system_template: system_template.into() })
    }
}

#[async_trait]
impl InLoopMiddleware<ModelCall> for Rag {
    async fn handle(&self, mut req: Request, cx: Cx, next: Next<ModelCall>) -> Result<Outcome> {
        let last_user = req
            .messages
            .iter()
            .rev()
            .find(|m| m.role == Role::USER)
            .map(|m| m.text())
            .unwrap_or_default();
        if !last_user.is_empty() {
            let docs = self.retriever.retrieve(&last_user).await?;
            if !docs.is_empty() {
                let context = docs.join("\n\n");
                let prompt = self.system_template.replace("{{context}}", &context);
                req.messages.insert(
                    0,
                    Arc::new(Message {
                        role: Role::SYSTEM,
                        content: vec![Box::new(Text { text: prompt })],
                    }),
                );
                let _ = cx;
            }
        }
        next.run(req, cx).await
    }
}
