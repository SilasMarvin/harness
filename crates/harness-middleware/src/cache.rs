//! `ModelCall` middleware that answers repeated requests from memory.

use std::collections::HashMap;

use async_trait::async_trait;
use harness_core::Middleware;
use harness_core::ModelCall;
use harness_core::ModelCallReq;
use harness_core::ModelParams;
use harness_core::Next;
use harness_core::Outcome;
use harness_core::Request;
use harness_core::Result;
use harness_core::ToolChoice;
use harness_core::Usage;
use parking_lot::RwLock;
use serde_json::Map;
use serde_json::Value;
use serde_json::json;

/// Caches each successful model outcome under its request and replays it for any later identical
/// request, without calling the model.
///
/// Two requests are identical when their canonical JSON is: every message serialized through
/// serde, every tool's name, description, and schema, and every [`ModelParams`] field, with object
/// keys sorted. The JSON string itself is the key, so distinct requests never share an entry. The
/// provider is not part of the key; share one `Cache` only among agents whose providers answer
/// the same request the same way. Entries are never evicted.
///
/// The key is the request as it reaches the cache, so the cache must sit inside every layer that
/// rewrites the request, such as [`Rag`](crate::Rag), [`LowerBlocks`](crate::LowerBlocks),
/// [`TurnLimit::warn_within`](crate::TurnLimit::warn_within) or one that adds instructions. A
/// rewriting layer inside the cache changes what is sent but not the key, so two agents that
/// share the cache but rewrite differently would get each other's replies. Runtime layers run
/// outside agent layers, so a `Cache` installed with
/// [`HarnessBuilder::layer_model`](harness_core::HarnessBuilder::layer_model) sits outside every
/// agent's layers. Add it to each agent after its rewriting layers instead, or from a spawn
/// middleware, which places it innermost.
///
/// A hit replays the earlier outcome's message, stop reason, and tool-use ids, with zero usage,
/// since no tokens were spent: middleware outside the cache, such as a budget, counts only what
/// the provider billed. A request that fails to serialize fails with
/// [`Error::Serde`](harness_core::Error::Serde).
#[derive(Default)]
pub struct Cache {
    entries: RwLock<HashMap<String, Outcome>>,
}

impl Cache {
    /// An empty cache.
    pub fn new() -> Self {
        Self::default()
    }

    fn key(req: &Request) -> Result<String> {
        let tools: Vec<Value> = req
            .tools
            .iter()
            .map(|t| json!({"name": t.name, "description": t.description, "schema": t.schema}))
            .collect();
        let key = json!({
            "messages": serde_json::to_value(&req.messages)?,
            "tools": tools,
            "params": params(&req.params),
        });
        Ok(canonical(key).to_string())
    }
}

fn params(p: &ModelParams) -> Value {
    let tool_choice = p.tool_choice.as_ref().map(|c| match c {
        ToolChoice::Auto => json!("auto"),
        ToolChoice::Required => json!("required"),
        ToolChoice::None => json!("none"),
        ToolChoice::Named(name) => json!({"named": name}),
    });
    json!({
        "model": p.model,
        "temperature": p.temperature,
        "max_tokens": p.max_tokens,
        "stop": p.stop,
        "tool_choice": tool_choice,
        "extra": p.extra,
    })
}

/// `value` with every object's keys in sorted order, whatever order `serde_json::Map` keeps.
fn canonical(value: Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut entries: Vec<(String, Value)> = map.into_iter().collect();
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            Value::Object(
                entries.into_iter().map(|(k, v)| (k, canonical(v))).collect::<Map<_, _>>(),
            )
        }
        Value::Array(items) => Value::Array(items.into_iter().map(canonical).collect()),
        other => other,
    }
}

#[async_trait]
impl Middleware<ModelCall> for Cache {
    async fn handle(&self, req: ModelCallReq, next: Next<ModelCall>) -> Result<Outcome> {
        let key = Self::key(&req.request)?;
        if let Some(hit) = self.entries.read().get(&key) {
            let mut hit = hit.clone();
            hit.usage = Usage::default();
            return Ok(hit);
        }
        let out = next.run(req).await?;
        self.entries.write().insert(key, out.clone());
        Ok(out)
    }
}
