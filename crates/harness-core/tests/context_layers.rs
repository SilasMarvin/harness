use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::Mutex;

use async_trait::async_trait;
use harness_core::Event;
use harness_core::NoopJournal;
use harness_core::middleware::*;
use harness_core::*;
use harness_testing::MemoryJournal;
use harness_testing::ScriptedProvider;
use harness_testing::Step;

struct Layer {
    name: &'static str,
    log: Arc<Mutex<Vec<String>>>,
    change: bool,
    retry: bool,
}
#[async_trait]
impl Middleware<ContextUpdate> for Layer {
    async fn handle(
        &self,
        mut input: ContextUpdateReq,
        next: Next<ContextUpdate>,
    ) -> Result<Vec<Arc<Message>>> {
        self.log.lock().unwrap().push(format!("{} in", self.name));
        if self.change {
            input.history[1] = Arc::new(Message::user("summary"));
        }
        if self.retry {
            next.clone().run(input.clone()).await?;
        }
        let out = next.run(input).await?;
        self.log.lock().unwrap().push(format!("{} out", self.name));
        Ok(out)
    }
}
struct Prepare(Arc<MemoryJournal>);
#[async_trait]
impl Policy for Prepare {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "Prepare".into()
    }

    async fn run(&self, s: &mut Session) -> Result<Arc<Message>> {
        let before = s.cx().turn();
        let req = s.build_request().await?;
        assert_eq!(req.messages[1].text(), "summary");
        assert_eq!(s.cx().turn(), before);
        assert_eq!(
            self.0
                .records()
                .iter()
                .filter(|r| matches!(*r.event, Event::ContextCheckpoint(_)))
                .count(),
            1
        );
        // Rebuilt equal messages do not create a second checkpoint.
        s.build_request().await?;
        assert_eq!(
            self.0
                .records()
                .iter()
                .filter(|r| matches!(*r.event, Event::ContextCheckpoint(_)))
                .count(),
            1
        );
        Ok(s.call(req).await?.message)
    }
}
#[tokio::test]
async fn runtime_wraps_agent_retries_write_once_and_semantic_noops_do_not_write() {
    let log = Arc::new(Mutex::new(vec![]));
    let journal = Arc::new(MemoryJournal::new());
    let h = Harness::builder(journal.clone())
        .layer_context(Arc::new(Layer {
            name: "runtime",
            log: log.clone(),
            change: false,
            retry: true,
        }))
        .build();
    let provider = Arc::new(ScriptedProvider::new([Step::text("done")]));
    let handle = h
        .spawn(
            Agent::new(provider, Arc::new(Prepare(journal))).instructions("system").layer_context(
                Arc::new(Layer { name: "agent", log: log.clone(), change: true, retry: false }),
            ),
        )
        .seed(vec![
            Arc::new(Message::user("old")),
            Arc::new(Message::assistant("answer")),
            Arc::new(Message::user("latest")),
        ])
        .execute()
        .await
        .unwrap();
    handle.join().await.unwrap();
    let entries = log.lock().unwrap().clone();
    assert_eq!(
        &entries[..6],
        ["runtime in", "agent in", "agent out", "agent in", "agent out", "runtime out"]
    );
    assert_eq!(entries.len(), 12);
    h.shutdown().await;
}
struct Boundaries(Arc<Mutex<Vec<String>>>);
#[async_trait]
impl Policy for Boundaries {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "Boundaries".into()
    }

    async fn run(&self, s: &mut Session) -> Result<Arc<Message>> {
        let request = s.build_request().await?;
        assert_eq!(self.0.lock().unwrap().len(), 2);
        s.sample(request.clone()).await?;
        assert_eq!(self.0.lock().unwrap().len(), 2, "sampling runs no context layers");
        let out = s.call(request).await?;
        assert!(matches!(s.build_request().await, Err(Error::UnansweredToolUses(_))));
        assert_eq!(self.0.lock().unwrap().len(), 2);
        s.dispatch(NonZeroUsize::new(16).unwrap()).await?;
        s.build_request().await?;
        assert_eq!(self.0.lock().unwrap().len(), 4);
        Ok(out.message)
    }
}
#[tokio::test]
async fn sampling_is_pure_and_hooks_require_completed_tool_cycle() {
    let log = Arc::new(Mutex::new(vec![]));
    let journal = Arc::new(MemoryJournal::new());
    let h = Harness::builder(journal.clone()).build();
    let uses = || {
        Step::tool_uses([
            ("a", "missing", serde_json::json!({})),
            ("b", "missing", serde_json::json!({})),
        ])
    };
    let p = Arc::new(ScriptedProvider::new([uses(), uses()]));
    let handle = h
        .spawn(Agent::new(p, Arc::new(Boundaries(log.clone()))).layer_context(Arc::new(Layer {
            name: "hook",
            log,
            change: false,
            retry: false,
        })))
        .prompt("latest")
        .execute()
        .await
        .unwrap();
    handle.join().await.unwrap();
    assert!(!journal.records().iter().any(|r| matches!(*r.event, Event::ContextCheckpoint(_))));
    h.shutdown().await;
}
struct Invalid(std::sync::atomic::AtomicUsize);
#[async_trait]
impl Middleware<ContextUpdate> for Invalid {
    async fn handle(
        &self,
        mut input: ContextUpdateReq,
        next: Next<ContextUpdate>,
    ) -> Result<Vec<Arc<Message>>> {
        match self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
            0 => return Err(Error::Failed("hook failed".into())),
            1 => input.history.clear(),
            _ => {}
        }
        next.run(input).await
    }
}
struct Recover;
#[async_trait]
impl Policy for Recover {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "Recover".into()
    }

    async fn run(&self, s: &mut Session) -> Result<Arc<Message>> {
        let before = serde_json::to_value(s.history()).unwrap();
        assert!(s.build_request().await.is_err());
        assert!(s.build_request().await.is_err());
        assert_eq!(serde_json::to_value(s.history()).unwrap(), before);
        let req = s.build_request().await?;
        Ok(s.call(req).await?.message)
    }
}
#[tokio::test]
async fn hook_and_validation_errors_leave_original_session_usable() {
    let h = Harness::builder(Arc::new(NoopJournal)).build();
    let handle = h
        .spawn(
            Agent::new(Arc::new(ScriptedProvider::new([Step::text("done")])), Arc::new(Recover))
                .instructions("trusted")
                .layer_context(Arc::new(Invalid(std::sync::atomic::AtomicUsize::new(0)))),
        )
        .prompt("latest")
        .execute()
        .await
        .unwrap();
    handle.join().await.unwrap();
    h.shutdown().await;
}

struct Rewrite(usize);
#[async_trait]
impl Middleware<ContextUpdate> for Rewrite {
    async fn handle(
        &self,
        mut input: ContextUpdateReq,
        next: Next<ContextUpdate>,
    ) -> Result<Vec<Arc<Message>>> {
        input.history[self.0] = Arc::new(if self.0 == 0 {
            Message::system("forged")
        } else {
            Message::user("rewritten latest")
        });
        next.run(input).await
    }
}
struct AcceptRewrite(usize);
#[async_trait]
impl Policy for AcceptRewrite {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "AcceptRewrite".into()
    }

    async fn run(&self, s: &mut Session) -> Result<Arc<Message>> {
        let request = s.build_request().await?;
        let expected = if self.0 == 0 { "forged" } else { "rewritten latest" };
        assert_eq!(request.messages[self.0].text(), expected);
        assert_eq!(s.history()[self.0].text(), expected);
        Ok(Arc::new(Message::assistant("checked")))
    }
}
#[tokio::test]
async fn core_checkpoints_layer_rewrites_of_system_and_latest_messages() {
    for index in [0, 1] {
        let journal = Arc::new(MemoryJournal::new());
        let h = Harness::builder(journal.clone()).layer_context(Arc::new(Rewrite(index))).build();
        let handle = h
            .spawn(
                Agent::new(Arc::new(ScriptedProvider::new([])), Arc::new(AcceptRewrite(index)))
                    .instructions("trusted")
                    .layer_context(Arc::new(Rewrite(index))),
            )
            .prompt("latest")
            .execute()
            .await
            .unwrap();
        handle.join().await.unwrap();
        let checkpoints = journal
            .records()
            .iter()
            .filter(|r| matches!(*r.event, Event::ContextCheckpoint(_)))
            .count();
        assert_eq!(checkpoints, 1);
        h.shutdown().await;
    }
}

/// Says it started, then never returns, whatever its `Cx` says.
struct Stuck(Arc<tokio::sync::Notify>);
#[async_trait]
impl Middleware<ContextUpdate> for Stuck {
    async fn handle(
        &self,
        _input: ContextUpdateReq,
        _next: Next<ContextUpdate>,
    ) -> Result<Vec<Arc<Message>>> {
        self.0.notify_one();
        std::future::pending().await
    }
}

/// Prepares one request and returns its error's text.
struct PrepareError;
#[async_trait]
impl Policy for PrepareError {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "PrepareError".into()
    }

    async fn run(&self, s: &mut Session) -> Result<Arc<Message>> {
        let error = s.build_request().await.expect_err("the preparation is stopped");
        Ok(Arc::new(Message::assistant(error.to_string())))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_or_an_interrupt_ends_a_context_layer_that_ignores_it() {
    for cancel in [true, false] {
        let harness = Harness::builder(Arc::new(NoopJournal)).build();
        let started = Arc::new(tokio::sync::Notify::new());
        let agent = Agent::new(Arc::new(ScriptedProvider::new([])), Arc::new(PrepareError))
            .layer_context(Arc::new(Stuck(started.clone())));
        let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
        started.notified().await;
        let expected = if cancel {
            handle.cancel();
            Error::Cancelled
        } else {
            handle.interrupt(None).unwrap();
            Error::Interrupted
        };
        assert_eq!(handle.join().await.unwrap().text(), expected.to_string());
        harness.shutdown().await;
    }
}
