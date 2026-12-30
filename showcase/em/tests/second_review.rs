//! `build` in a repository whose files make git warn.

use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use em::Board;
use em::Team;
use harness_core::Block;
use harness_core::Harness;
use harness_core::NoopJournal;
use harness_core::render_text;
use harness_core::text_content;
use harness_testing::ScriptedProvider;
use harness_testing::Step;
use serde_json::json;

/// `build` returns "the step's diff so far", also when git warns about a file, as it does about an
/// uncommitted one with CRLF line endings under `core.autocrlf=input`.
#[tokio::test]
async fn a_build_shows_the_diff_of_a_step_git_warns_about() {
    let repo = tempfile::tempdir().unwrap();
    let dir = repo.path().canonicalize().unwrap();
    std::fs::write(dir.join("README"), "hello\n").unwrap();
    let git = "git init -q && git config core.autocrlf input && git add -A && \
               git -c user.name=t -c user.email=t@t commit -qm init";
    assert!(Command::new("sh").arg("-c").arg(git).current_dir(&dir).status().unwrap().success());
    std::fs::write(dir.join("notes.txt"), "mine\r\n").unwrap();

    let steps = json!([{"what": "Create done.txt", "check": "test -f done.txt"}]);
    let em_model = Arc::new(ScriptedProvider::new([
        Step::tool_use("p", "propose_plan", json!({"goal": "Add done.txt.", "steps": steps})),
        Step::text("Approve?"),
        Step::tool_use("b", "build", json!({"step": 1})),
        Step::text("Done."),
    ]));
    let write = json!({"file_path": "done.txt", "content": "finished\n"});
    let engineers = Arc::new(ScriptedProvider::new([
        Step::tool_use("w", "write_file", write),
        Step::text("Wrote done.txt."),
    ]));
    let board = Board::default();
    let team = Arc::new(Team {
        dir,
        test: "test -f done.txt".into(),
        em: em_model.clone(),
        engineers,
        board: board.clone(),
    });
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let em = harness.spawn(team.em()).execute().await.unwrap();
    let me = harness.endpoint();
    me.request(em.id(), text_content("Go."), Duration::from_secs(30)).await.unwrap();
    board.approve().unwrap();
    me.request(em.id(), text_content("Approved."), Duration::from_secs(30)).await.unwrap();
    harness.shutdown().await;

    let requests = em_model.requests();
    let results = requests.last().unwrap().messages.last().unwrap();
    let built = results.content.iter().find_map(Block::as_tool_result).unwrap();
    let built = render_text(&built.content);
    assert!(built.contains("+finished"), "{built}");
}
