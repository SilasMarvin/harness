//! `ModelCall` middleware: caching, retrieval, and block lowering.

mod support;

use std::sync::Arc;

use async_trait::async_trait;
use harness_core::Harness;
use harness_core::Image;
use harness_core::Message;
use harness_core::ModelParams;
use harness_core::Request;
use harness_core::Role;
use harness_core::Text;
use harness_core::ToolChoice;
use harness_core::ToolResult;
use harness_core::ToolSpec;
use harness_core::ToolUse;
use harness_middleware::Cache;
use harness_middleware::LowerBlocks;
use harness_middleware::Rag;
use harness_middleware::Retriever;
use serde_json::json;
use support::Recorder;
use support::request;

fn user(text: &str) -> Arc<Message> {
    Arc::new(Message::user(text))
}

fn assistant(text: &str) -> Arc<Message> {
    Arc::new(Message::assistant(text))
}

fn system(text: &str) -> Arc<Message> {
    Arc::new(Message::system(text))
}

fn uses(ids: &[&str]) -> Arc<Message> {
    let content = ids
        .iter()
        .map(|id| Box::new(ToolUse { id: (*id).into(), name: "t".into(), input: json!({}) }) as _)
        .collect();
    Arc::new(Message { role: Role::Assistant, content })
}

fn same(a: &[Arc<Message>], b: &[Arc<Message>]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| Arc::ptr_eq(x, y))
}

async fn cached(cache: &Arc<Cache>, terminal: &Arc<Recorder>, request: Request) {
    let harness = Harness::builder().build();
    support::call(&harness, cache.clone(), terminal.clone(), request).await.unwrap();
}

fn tool_request(schema: serde_json::Value, params: ModelParams) -> Request {
    Request {
        messages: vec![user("go")],
        tools: vec![ToolSpec {
            output_schema: None,
            name: "t".into(),
            description: "d".into(),
            schema,
        }],
        params,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn cache_hits_an_identical_request() {
    let (cache, terminal) = (Arc::new(Cache::new()), Arc::new(Recorder::default()));
    let schema = json!({"type": "object", "properties": {"a": {"type": "string"}}});
    cached(&cache, &terminal, tool_request(schema.clone(), ModelParams::default())).await;
    cached(&cache, &terminal, tool_request(schema, ModelParams::default())).await;
    assert_eq!(terminal.calls(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn cache_replays_the_same_outcome() {
    let (cache, terminal) = (Arc::new(Cache::new()), Arc::new(Recorder::default()));
    let harness = Harness::builder().build();
    let run =
        || support::call(&harness, cache.clone(), terminal.clone(), request(vec![user("go")]));
    let first = run().await.unwrap();
    let second = run().await.unwrap();
    assert!(Arc::ptr_eq(&first.message, &second.message));
}

#[tokio::test(flavor = "multi_thread")]
async fn cache_misses_when_anything_in_the_request_differs() {
    let schema = json!({"type": "object"});
    let base = || tool_request(schema.clone(), ModelParams::default());
    let with_params = |f: fn(&mut ModelParams)| {
        let mut req = base();
        f(&mut req.params);
        req
    };
    let variants = vec![
        tool_request(json!({"type": "object", "required": ["a"]}), ModelParams::default()),
        {
            let mut req = base();
            req.tools[0].description = "other".into();
            req
        },
        {
            let mut req = base();
            req.messages = vec![Arc::new(Message::assistant("go"))];
            req
        },
        with_params(|p| p.model = Some("m".into())),
        with_params(|p| p.temperature = Some(0.5)),
        with_params(|p| p.max_tokens = Some(10)),
        with_params(|p| p.stop = vec!["x".into()]),
        with_params(|p| p.tool_choice = Some(ToolChoice::Named("t".into()))),
        with_params(|p| p.tool_choice = Some(ToolChoice::Required)),
        with_params(|p| {
            p.extra.insert("top_k".into(), json!(5));
        }),
    ];
    let (cache, terminal) = (Arc::new(Cache::new()), Arc::new(Recorder::default()));
    cached(&cache, &terminal, base()).await;
    let n = variants.len();
    for req in variants {
        cached(&cache, &terminal, req).await;
    }
    assert_eq!(terminal.calls(), 1 + n, "every variant must miss");
}

#[tokio::test(flavor = "multi_thread")]
async fn cache_ignores_object_key_order() {
    let a: serde_json::Value = serde_json::from_str(r#"{"type":"object","title":"x"}"#).unwrap();
    let b: serde_json::Value = serde_json::from_str(r#"{"title":"x","type":"object"}"#).unwrap();
    let (cache, terminal) = (Arc::new(Cache::new()), Arc::new(Recorder::default()));
    cached(&cache, &terminal, tool_request(a, ModelParams::default())).await;
    cached(&cache, &terminal, tool_request(b, ModelParams::default())).await;
    assert_eq!(terminal.calls(), 1);
}

struct Docs(Vec<&'static str>);

#[async_trait]
impl Retriever for Docs {
    async fn retrieve(&self, query: &str) -> harness_core::Result<Vec<String>> {
        Ok(self.0.iter().map(|d| format!("{d} for {query}")).collect())
    }
}

async fn with_rag(docs: Vec<&'static str>, messages: Vec<Arc<Message>>) -> Vec<Arc<Message>> {
    let harness = Harness::builder().build();
    let terminal = Arc::new(Recorder::default());
    let rag = Arc::new(Rag::new(Arc::new(Docs(docs)), "Context:"));
    support::call(&harness, rag, terminal.clone(), request(messages)).await.unwrap();
    terminal.requests().remove(0).messages
}

#[tokio::test(flavor = "multi_thread")]
async fn rag_inserts_context_after_the_leading_system_messages() {
    let messages = vec![system("sys"), user("first"), assistant("a"), user("second")];
    let out = with_rag(vec!["d1", "d2"], messages.clone()).await;
    assert_eq!(out.len(), 5);
    assert!(Arc::ptr_eq(&out[0], &messages[0]));
    assert_eq!(out[1].role, Role::System);
    assert_eq!(out[1].text(), "Context:\n\nd1 for second\n\nd2 for second");
    assert!(same(&out[2..], &messages[1..]));
}

#[tokio::test(flavor = "multi_thread")]
async fn rag_adds_nothing_without_user_text_or_documents() {
    let messages = vec![user("  "), assistant("a")];
    assert!(same(&with_rag(vec!["d"], messages.clone()).await, &messages));
    let messages = vec![user("q")];
    assert!(same(&with_rag(Vec::new(), messages.clone()).await, &messages));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cache_hit_reports_no_usage() {
    let usage = harness_core::Usage { input_tokens: 5, output_tokens: 5, ..Default::default() };
    let (cache, terminal) = (Arc::new(Cache::new()), support::Recorder::with_usage(usage));
    let harness = Harness::builder().build();
    let run =
        || support::call(&harness, cache.clone(), terminal.clone(), request(vec![user("go")]));
    assert_eq!(run().await.unwrap().usage, usage);
    assert_eq!(run().await.unwrap().usage, harness_core::Usage::default(), "nothing was billed");
}

#[tokio::test(flavor = "multi_thread")]
async fn lower_blocks_rewrites_matching_blocks_inside_tool_results_too() {
    let image = || Box::new(Image { media_type: "image/png".into(), data: "AA".into() }) as Box<_>;
    let result = ToolResult { id: "c1".into(), content: vec![image()], is_error: false };
    let messages = vec![
        Arc::new(Message::new(Role::User, vec![image(), Box::new(Text { text: "hi".into() })])),
        uses(&["c1"]),
        Arc::new(Message::tool_results(vec![Box::new(result)])),
    ];
    let lower = LowerBlocks::new(|block| {
        block.as_any().is::<Image>().then(|| vec![Box::new(Text { text: "[image]".into() }) as _])
    });
    let harness = Harness::builder().build();
    let terminal = Arc::new(Recorder::default());
    let req = request(messages.clone());
    support::call(&harness, Arc::new(lower), terminal.clone(), req).await.unwrap();
    let out = terminal.requests().remove(0).messages;
    assert_eq!(out[0].text(), "[image]hi");
    assert!(Arc::ptr_eq(&out[1], &messages[1]), "an untouched message is not copied");
    let result = out[2].content[0].as_any().downcast_ref::<ToolResult>().unwrap();
    assert_eq!(harness_core::text_of(&result.content), "[image]");
}
