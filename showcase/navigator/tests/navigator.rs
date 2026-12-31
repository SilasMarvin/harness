use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use futures::StreamExt;
use futures::stream::BoxStream;
use harness_core::ModelRequest;
use harness_core::Provider;
use harness_core::ProviderEvent;
use harness_core::Role;
use harness_testing::PreservedThinking;
use harness_testing::ScriptedProvider;
use harness_testing::Step;
use navigator::Pairing;
use navigator::Report;
use serde_json::json;

const NOTE: &str = "In ledger/money.py, say whole cents only once.";

type Open = Arc<dyn Fn() -> bool + Send + Sync>;

/// A provider whose calls from number `from` on, counting from 0, wait until `open()`.
struct Gate {
    inner: Arc<ScriptedProvider>,
    from: usize,
    calls: AtomicUsize,
    open: Open,
}

fn gate(inner: &Arc<ScriptedProvider>, from: usize, open: Open) -> Arc<Gate> {
    Arc::new(Gate { inner: inner.clone(), from, calls: AtomicUsize::new(0), open })
}

impl Provider for Gate {
    fn model(&self) -> &str {
        "gate"
    }

    fn complete(&self, request: ModelRequest) -> BoxStream<'static, ProviderEvent> {
        if self.calls.fetch_add(1, Ordering::SeqCst) < self.from {
            return self.inner.complete(request);
        }
        let (inner, open) = (self.inner.clone(), self.open.clone());
        let held = async move {
            while !open() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            inner.complete(request)
        };
        futures::stream::once(held).flatten().boxed()
    }
}

fn repo() -> tempfile::TempDir {
    let repo = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(repo.path().join("ledger")).unwrap();
    std::fs::write(repo.path().join("ledger/money.py"), "\"\"\"An amount in cents.\"\"\"\n")
        .unwrap();
    repo
}

fn edit(id: &str, old: &str, new: &str) -> Step {
    let edits = [json!({"old_text": old, "new_text": new})];
    Step::tool_use(id, "edit", json!({"file_path": "ledger/money.py", "edits": edits}))
}

async fn pair(repo: &Path, driver: Arc<dyn Provider>, navigator: Arc<dyn Provider>) -> Report {
    let pairing = Pairing {
        repo: repo.to_path_buf(),
        task: "Document Money.".into(),
        rules: "Say things once.".into(),
        driver: Arc::new(PreservedThinking::new(driver)),
        navigator: Arc::new(PreservedThinking::new(navigator)),
    };
    tokio::time::timeout(Duration::from_secs(20), navigator::run(pairing))
        .await
        .expect("the run finishes")
        .unwrap()
}

/// The role and text of the last message of `provider`'s request number `n`.
fn last_message(provider: &ScriptedProvider, n: usize) -> (Role, String) {
    let last = provider.requests()[n].messages.last().cloned().unwrap();
    (last.role, last.text())
}

#[tokio::test(flavor = "multi_thread")]
async fn an_edit_reaches_the_navigator_and_its_note_the_drivers_next_turn() {
    let repo = repo();
    let driver = Arc::new(ScriptedProvider::new([
        edit("e1", "in cents", "in whole cents, cents only"),
        Step::tool_use("r1", "read_file", json!({"file_path": "ledger/money.py"})),
        Step::text("done"),
    ]));
    let navigator = Arc::new(ScriptedProvider::new([
        Step::tool_use("n1", "tell_driver", json!({"message": NOTE})),
        Step::text("ok"),
        Step::text("ok"),
    ]));
    // The navigator starts once the driver has made its second call, which waits for the
    // navigator's note. So the note comes during that call, and the driver's next turn is its
    // third.
    let reviewed = navigator.clone();
    let held = gate(&driver, 1, Arc::new(move || reviewed.calls() >= 2));
    let called = held.clone();
    let after = gate(&navigator, 0, Arc::new(move || called.calls.load(Ordering::SeqCst) >= 2));

    let report = pair(repo.path(), held, after).await;

    let (role, edit) = last_message(&navigator, 0);
    assert_eq!(role, Role::User);
    assert!(edit.starts_with("Edit 1, to ledger/money.py:"), "{edit}");
    assert!(edit.contains("-\"\"\"An amount in cents.\"\"\""), "{edit}");
    assert!(edit.contains("+\"\"\"An amount in whole cents, cents only.\"\"\""), "{edit}");

    assert_eq!(last_message(&driver, 2), (Role::User, format!("navigator: {NOTE}")));
    assert_eq!(report.reply.unwrap(), "done");
    assert_eq!(report.edits, 1);
    assert_eq!(report.notes, [NOTE]);
    let answer = (Role::User, "The driver says it is done:\ndone".to_string());
    assert_eq!(last_message(&navigator, 2), answer, "the navigator reviewed the answer");
    assert_eq!(report.navigator.model_calls, 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_note_after_the_final_answer_reopens_the_driver() {
    let repo = repo();
    let driver = Arc::new(ScriptedProvider::new([
        edit("e1", "in cents", "in whole cents, cents only"),
        Step::text("done"),
        edit("e2", "whole cents, cents only", "whole cents"),
        Step::text("fixed"),
    ]));
    let navigator = Arc::new(ScriptedProvider::new([
        Step::tool_use("n1", "tell_driver", json!({"message": NOTE})),
        Step::text("ok"),
        Step::text("ok"),
        Step::text("ok"),
        Step::text("ok"),
    ]));
    let answered = driver.clone();
    let held = gate(&navigator, 0, Arc::new(move || answered.calls() >= 2));

    let report = pair(repo.path(), driver.clone(), held).await;

    assert_eq!(report.reply.unwrap(), "fixed");
    let reopened = &driver.requests()[2].messages;
    let [.., answer, note] = &reopened[..] else { panic!("{reopened:?}") };
    assert_eq!((answer.role, answer.text()), (Role::Assistant, "done".into()));
    assert_eq!((note.role, note.text()), (Role::User, format!("navigator: {NOTE}")));

    let last = navigator.requests().last().unwrap().messages.clone();
    let seen = last.iter().map(|m| m.text()).collect::<Vec<_>>().join("\n");
    assert!(seen.contains("Edit 2, to ledger/money.py:"), "{seen}");
    assert!(
        seen.ends_with("The driver says it is done:\nfixed"),
        "the run ended before the fix was reviewed"
    );
    assert_eq!(report.edits, 2);
    let money = std::fs::read_to_string(repo.path().join("ledger/money.py")).unwrap();
    assert_eq!(money, "\"\"\"An amount in whole cents.\"\"\"\n");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_file_reaches_the_navigator_as_a_diff_from_empty() {
    let repo = repo();
    let write = json!({"file_path": "ledger/csv.py", "content": "import csv\n"});
    let driver = Arc::new(ScriptedProvider::new([
        Step::tool_use("w1", "write_file", write),
        Step::text("done"),
    ]));
    let navigator = Arc::new(ScriptedProvider::new([Step::text("ok"), Step::text("ok")]));

    let report = pair(repo.path(), driver, navigator.clone()).await;

    let requests = navigator.requests();
    let seen = requests.iter().flat_map(|r| &r.messages).map(|m| m.text());
    let seen = seen.collect::<Vec<_>>().join("\n");
    assert!(seen.contains("Edit 1, to ledger/csv.py:"), "{seen}");
    assert!(seen.contains("+++ ledger/csv.py\n@@ -0,0 +1 @@\n+import csv\n"), "{seen}");
    assert_eq!(report.edits, 1);
}
