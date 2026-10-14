use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use futures::StreamExt;
use futures::stream::BoxStream;
use harness_core::Delta;
use harness_core::ModelParams;
use harness_core::Provider;
use harness_core::ProviderEvent;
use harness_core::Request;
use harness_core::Role;
use harness_core::ToolResult;
use harness_core::render_text;
use harness_testing::ScriptedProvider;
use harness_testing::Step;
use harness_testing::check_tool_pairing;
use navigator::Pairing;
use navigator::Report;
use serde_json::json;

const CORRECTION: &str = "Put the test in tests/test_book.py; no new files.";

/// Types its first reply's tool call, the input JSON text of a `write_file`, in small pieces and
/// never finishes it; later calls go to `rest`.
struct Typist {
    first: Mutex<Option<String>>,
    rest: Arc<ScriptedProvider>,
}

impl Provider for Typist {
    fn default_model(&self) -> &str {
        "typist"
    }

    fn complete(&self, request: Request) -> BoxStream<'static, ProviderEvent> {
        let Some(json) = self.first.lock().unwrap().take() else {
            return self.rest.complete(request);
        };
        let json: Vec<char> = json.chars().collect();
        let pieces: Vec<ProviderEvent> = json
            .chunks(16)
            .map(|chunk| {
                ProviderEvent::Delta(Delta::ToolInput {
                    tool_use: "w1".into(),
                    name: "write_file".into(),
                    json: chunk.iter().collect(),
                })
            })
            .collect();
        futures::stream::iter(pieces).chain(futures::stream::pending()).boxed()
    }
}

/// A navigator that objects to every draft naming `tests/test_extra.py` and passes the rest.
fn navigator() -> Arc<ScriptedProvider> {
    let cut = json!({"ok": false, "correction": CORRECTION}).to_string();
    let ok = json!({"ok": true, "correction": ""}).to_string();
    Arc::new(ScriptedProvider::keyed(
        |request| {
            let prompt = request.messages.iter().find(|m| m.role == Role::User);
            let new_file = prompt.is_some_and(|m| m.text().contains("tests/test_extra.py"));
            if new_file { "cut" } else { "ok" }.to_string()
        },
        [("cut", vec![Step::text(cut); 20]), ("ok", vec![Step::text(ok); 20])],
    ))
}

fn repo() -> tempfile::TempDir {
    let repo = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(repo.path().join("ledger")).unwrap();
    std::fs::write(repo.path().join("ledger/money.py"), "\"\"\"An amount in cents.\"\"\"\n")
        .unwrap();
    repo
}

/// A `write_file` call's input JSON text, its path first.
fn new_test_file() -> String {
    let body = "import unittest\n\n\nclass ExtraTest(unittest.TestCase):\n    pass\n".repeat(12);
    let body = serde_json::to_string(&body).unwrap();
    format!(r#"{{"file_path": "tests/test_extra.py", "content": {body}}}"#)
}

/// An `edit` call's input the navigator passes.
fn fix_money() -> serde_json::Value {
    let edit = json!({"oldText": "in cents", "newText": "in whole cents"});
    json!({"file_path": "ledger/money.py", "edits": [edit]})
}

async fn pair(repo: &Path, driver: Arc<dyn Provider>) -> Report {
    let pairing = Pairing {
        repo: repo.to_path_buf(),
        task: "Test report --csv.".into(),
        rules: "Tests go in the existing modules.".into(),
        driver,
        driver_params: ModelParams::default(),
        navigator: navigator(),
        navigator_params: ModelParams::default(),
    };
    tokio::time::timeout(Duration::from_secs(20), navigator::run(pairing))
        .await
        .expect("the run finishes")
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn the_navigator_cuts_an_edit_while_it_is_being_typed() {
    let repo = repo();
    let rest = Arc::new(ScriptedProvider::new([
        Step::tool_call("e1", "edit", fix_money()),
        Step::text("done"),
    ]));
    let typist = Typist { first: Mutex::new(Some(new_test_file())), rest: rest.clone() };

    let report = pair(repo.path(), Arc::new(typist)).await;

    assert_eq!(report.reply.unwrap(), "done");
    assert_eq!(report.cuts, [CORRECTION]);
    assert_eq!(report.mid_stream, 1);
    assert!(!repo.path().join("tests/test_extra.py").exists());
    let money = std::fs::read_to_string(repo.path().join("ledger/money.py")).unwrap();
    assert!(money.contains("in whole cents"), "{money}");

    let after_cut = &rest.requests()[0].messages;
    let correction = after_cut.last().unwrap();
    assert_eq!(correction.role, Role::User);
    assert!(
        correction.text().starts_with(&format!(
            "Navigator, stopping your write_file of tests/test_extra.py: {CORRECTION}"
        )),
        "{}",
        correction.text()
    );
    assert!(after_cut.iter().all(|m| m.tool_uses().is_empty()), "the cut reply was appended");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_finished_call_waits_at_the_gate_and_is_refused_alone() {
    let repo = repo();
    let input = serde_json::from_str(&new_test_file()).unwrap();
    let driver = Arc::new(ScriptedProvider::new([
        Step::tool_calls([("w1", "write_file", input), ("e1", "edit", fix_money())]),
        Step::text("done"),
    ]));

    let report = pair(repo.path(), driver.clone()).await;

    assert_eq!(report.reply.unwrap(), "done");
    assert_eq!(report.cuts, [CORRECTION]);
    assert_eq!(report.mid_stream, 0);
    assert!(!repo.path().join("tests/test_extra.py").exists());
    let money = std::fs::read_to_string(repo.path().join("ledger/money.py")).unwrap();
    assert!(money.contains("in whole cents"), "the approved sibling did not run: {money}");

    assert_eq!(driver.calls(), 2, "a refusal at the gate needs no extra round");
    let after = &driver.requests()[1].messages;
    check_tool_pairing(after).unwrap();
    let results: Vec<&ToolResult> = after
        .iter()
        .flat_map(|m| m.content.iter())
        .filter_map(|b| b.as_any().downcast_ref::<ToolResult>())
        .collect();
    let refused = results.iter().find(|r| r.id == "w1").expect("w1 has a result");
    assert!(refused.is_error);
    assert!(
        render_text(&refused.content).contains(CORRECTION),
        "{}",
        render_text(&refused.content)
    );
    let fixed = results.iter().find(|r| r.id == "e1").expect("e1 has a result");
    assert!(!fixed.is_error, "{}", render_text(&fixed.content));
    assert_eq!(after.last().unwrap().role, Role::Tool);
}
