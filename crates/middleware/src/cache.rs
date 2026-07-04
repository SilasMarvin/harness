//! Response cache middleware for `ModelCall`. Keyed on a hash of the request.

use std::collections::HashMap;
use std::hash::Hash;
use std::hash::Hasher;
use std::sync::Arc;

use async_trait::async_trait;
use harness_core::content::Message;
use harness_core::context::Cx;
use harness_core::error::Result;
use harness_core::middleware::InLoopMiddleware;
use harness_core::middleware::ModelCall;
use harness_core::middleware::Next;
use harness_core::middleware::Outcome;
use harness_core::provider::Request;
use harness_core::provider::StopReason;
use harness_core::provider::Usage;
use parking_lot::RwLock;

struct Cached {
    message: Arc<Message>,
    stop: StopReason,
    tool_uses: Vec<harness_core::middleware::ToolUseRef>,
    usage: Usage,
}

pub struct Cache {
    inner: Arc<RwLock<HashMap<u64, Cached>>>,
}

impl Cache {
    pub fn new() -> Arc<Self> {
        Arc::new(Self { inner: Arc::new(RwLock::new(HashMap::new())) })
    }

    fn hash(req: &Request) -> u64 {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        for m in &req.messages {
            m.role.as_str().hash(&mut h);
            for b in &m.content {
                let tag = format!("{:?}", b);
                tag.hash(&mut h);
            }
        }
        for t in &req.tools {
            t.name.hash(&mut h);
        }
        if let Some(model) = &req.params.model {
            model.hash(&mut h);
        }
        h.finish()
    }
}

#[async_trait]
impl InLoopMiddleware<ModelCall> for Cache {
    async fn handle(&self, req: Request, cx: Cx, next: Next<ModelCall>) -> Result<Outcome> {
        let k = Self::hash(&req);
        if let Some(cached) = self.inner.read().get(&k) {
            return Ok(Outcome {
                message: cached.message.clone(),
                stop: cached.stop,
                tool_uses: cached.tool_uses.clone(),
                usage: cached.usage,
            });
        }
        let out = next.run(req, cx).await?;
        self.inner.write().insert(
            k,
            Cached {
                message: out.message.clone(),
                stop: out.stop,
                tool_uses: out.tool_uses.clone(),
                usage: out.usage,
            },
        );
        Ok(out)
    }
}
