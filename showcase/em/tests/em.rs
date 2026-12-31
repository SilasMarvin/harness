use std::collections::BTreeSet;
use std::num::NonZeroUsize;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use em::Board;
use em::BuildInput;
use em::GrepInput;
use em::GrepTool;
use em::ListInput;
use em::ListTool;
use em::Team;
use harness_core::Block;
use harness_core::Cx;
use harness_core::DynTool;
use harness_core::Event;
use harness_core::Harness;
use harness_core::ModelRequest;
use harness_core::NoopJournal;
use harness_core::Role;
use harness_core::input_schema_for;
use harness_core::render_text;
use harness_core::text_content;
use harness_testing::PreservedThinking;
use harness_testing::ScriptedProvider;
use harness_testing::Step;
use serde_json::json;

fn first_user(request: &ModelRequest) -> String {
    request.messages.iter().find(|m| m.role == Role::User).map(|m| m.text()).unwrap_or_default()
}

/// `scout`, `engineer-1`, … from a sub-agent's prompt, which starts "You are <name>".
fn role(request: &ModelRequest) -> String {
    let prompt = first_user(request);
    let name = prompt.trim_start_matches("You are ").split([',', '.']).next().unwrap_or_default();
    if name.starts_with("scout") { "scout".into() } else { name.into() }
}

fn tools(request: &ModelRequest) -> BTreeSet<String> {
    request.tools.iter().map(|t| t.name.clone()).collect()
}

#[tokio::test]
async fn the_em_scouts_plans_waits_for_approval_then_builds_and_sends_gold_plating_back() {
    let repo = tempfile::tempdir().unwrap();
    let dir = repo.path().canonicalize().unwrap();
    std::fs::write(dir.join("README"), "hello\n").unwrap();
    let git = "git init -q && git add -A && git -c user.name=t -c user.email=t@t commit -qm init";
    assert!(Command::new("sh").arg("-c").arg(git).current_dir(&dir).status().unwrap().success());

    let em_model = Arc::new(ScriptedProvider::new([
        Step::tool_use("s", "scout", json!({"questions": ["Is there a done.txt?", "README?"]})),
        Step::tool_use("b0", "build", json!({"step": 1})),
        Step::tool_use(
            "p",
            "propose_plan",
            json!({
                "goal": "Add done.txt.",
                "steps": [{"what": "Create done.txt", "check": "test -f done.txt"}],
            }),
        ),
        Step::text("Plan's up. Approve?"),
        Step::tool_use("b1", "build", json!({"step": 1})),
        Step::tool_use("b2", "build", json!({"step": 1, "feedback": "Revert extra.txt."})),
        Step::text("Done. Rejected extra.txt."),
    ]));
    let write = |path: &str| json!({"file_path": path, "content": "x\n"});
    let workers = Arc::new(ScriptedProvider::keyed(
        role,
        [
            (
                "scout",
                vec![
                    Step::tool_use("g", "grep", json!({"pattern": "hel+o"})),
                    Step::text("No done.txt."),
                    Step::text("README:1 says hello."),
                ],
            ),
            (
                "engineer-1",
                vec![
                    Step::tool_uses([
                        ("w1", "write_file", write("done.txt")),
                        ("w2", "write_file", write("extra.txt")),
                    ]),
                    Step::text("Wrote done.txt, and extra.txt for later."),
                ],
            ),
            (
                "engineer-2",
                vec![
                    Step::tool_use("r", "bash", json!({"command": "rm extra.txt"})),
                    Step::text("Reverted extra.txt."),
                ],
            ),
        ],
    ));

    let board = Board::default();
    let team = Arc::new(Team {
        dir: dir.clone(),
        test: "test -f done.txt".into(),
        em: Arc::new(PreservedThinking::new(em_model.clone())),
        engineers: Arc::new(PreservedThinking::new(workers.clone())),
        board: board.clone(),
    });
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let mut events = harness.subscribe(NonZeroUsize::new(4096).unwrap());
    let em = harness.spawn(team.em()).execute().await.unwrap();
    let me = harness.endpoint();
    let ask = |text: &str| me.request(em.id(), text_content(text), Duration::from_secs(30));

    let reply = ask("Add a done.txt.").await.unwrap();
    assert_eq!(reply.text(), "Plan's up. Approve?");
    assert!(!board.approved());
    assert_eq!(board.plan().map(|(version, _)| version), Some(1));
    assert!(!dir.join("done.txt").exists(), "nothing is built before approval");

    assert_eq!(board.approve(), Some(1));
    let reply = ask("I approve plan v1. Build it.").await.unwrap();
    assert_eq!(reply.text(), "Done. Rejected extra.txt.");
    assert!(dir.join("done.txt").exists());
    assert!(!dir.join("extra.txt").exists(), "the rework reverted the gold-plating");

    em.close_inbox();
    em.join().await.unwrap();
    harness.shutdown().await;

    let mut staged = Command::new("git");
    let staged = staged.args(["diff", "--cached", "--name-only"]).current_dir(&dir);
    let staged = staged.output().unwrap().stdout;
    assert!(staged.is_empty(), "the repository's index is untouched: {staged:?}");

    let mut spawned = Vec::new();
    let mut builds = Vec::new();
    let mut greps = Vec::new();
    while let Ok(event) = events.recv().await {
        match &*event {
            Event::AgentSpawned(e) => spawned.extend(e.name.clone()),
            Event::ToolCallCompleted(e) if e.name == "build" => {
                builds.push((e.is_error, render_text(&e.content)));
            }
            Event::ToolCallCompleted(e) if e.name == "grep" => greps.push(render_text(&e.content)),
            _ => {}
        }
    }
    assert_eq!(spawned, ["em", "scout-1", "scout-2", "engineer-1", "engineer-2"]);
    assert_eq!(greps, ["README:1:hello\n"]);
    assert!(builds[0].0 && builds[0].1.contains("not approved"), "{:?}", builds[0]);
    let diff = |report: &str| report.split("Diff of step 1").nth(1).unwrap_or_default().to_string();
    assert!(diff(&builds[1].1).contains("extra.txt"), "{}", builds[1].1);
    assert!(builds[1].1.contains("passed"), "{}", builds[1].1);
    let rework = diff(&builds[2].1);
    assert!(rework.contains("done.txt") && !rework.contains("extra.txt"), "{rework}");

    let em_tools = tools(&em_model.requests()[0]);
    assert_eq!(em_tools, BTreeSet::from(["build".into(), "propose_plan".into(), "scout".into()]));
    for request in workers.requests() {
        let offered = tools(&request);
        match role(&request).as_str() {
            "scout" => {
                let read_only = ["grep".into(), "list".into(), "read_file".into()];
                assert_eq!(offered, BTreeSet::from(read_only));
            }
            _ => assert!(offered.contains("edit") && offered.contains("write_file")),
        }
    }
}

#[tokio::test]
async fn proposing_a_new_plan_withdraws_the_approval() {
    let plan = |goal: &str| json!({"goal": goal, "steps": [{"what": "Do it", "check": "true"}]});
    let em_model = Arc::new(ScriptedProvider::new([
        Step::tool_use("p1", "propose_plan", plan("v1")),
        Step::text("v1 is up."),
        Step::tool_uses([("p2", "propose_plan", plan("v2")), ("b", "build", json!({"step": 1}))]),
        Step::text("v2 is up."),
    ]));
    let workers = Arc::new(ScriptedProvider::new([]));
    let board = Board::default();
    let team = Arc::new(Team {
        dir: std::env::temp_dir().canonicalize().unwrap(),
        test: "true".into(),
        em: Arc::new(PreservedThinking::new(em_model.clone())),
        engineers: Arc::new(PreservedThinking::new(workers.clone())),
        board: board.clone(),
    });
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let mut events = harness.subscribe(NonZeroUsize::new(4096).unwrap());
    let em = harness.spawn(team.em()).execute().await.unwrap();
    let me = harness.endpoint();
    let ask = |text: &str| me.request(em.id(), text_content(text), Duration::from_secs(30));

    ask("Plan something.").await.unwrap();
    assert_eq!(board.approve(), Some(1));
    ask("Actually, change it.").await.unwrap();
    assert_eq!(board.plan().map(|(version, plan)| (version, plan.goal)), Some((2, "v2".into())));
    assert!(!board.approved());
    assert_eq!(workers.calls(), 0, "no engineer was spawned");

    em.close_inbox();
    em.join().await.unwrap();
    harness.shutdown().await;
    while let Ok(event) = events.recv().await {
        if let Event::ToolCallCompleted(e) = &*event
            && e.name == "build"
        {
            assert!(e.is_error && render_text(&e.content).contains("not approved"));
        }
    }
}

#[test]
fn optional_arguments_are_strings_without_null_in_the_schema() {
    let build = input_schema_for::<BuildInput>();
    assert_eq!(build["properties"]["feedback"]["type"], "string");
    assert_eq!(build["required"], json!(["step"]));
    let grep = input_schema_for::<GrepInput>();
    assert_eq!(grep["properties"]["path"]["type"], "string");
    assert_eq!(input_schema_for::<ListInput>()["properties"]["path"]["type"], "string");
}

#[tokio::test]
async fn scout_tools_pass_arguments_to_git_and_never_to_a_shell() {
    let repo = tempfile::tempdir().unwrap();
    let dir = repo.path().canonicalize().unwrap();
    std::fs::write(dir.join("a.txt"), "one\n--pre=touch\n").unwrap();
    assert!(
        Command::new("git").arg("init").arg("-q").current_dir(&dir).status().unwrap().success()
    );
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let cx = || Cx::for_test(&harness);

    let grep = GrepTool(dir.clone());
    let hit = grep.invoke(json!({"pattern": "--pre=touch"}), cx()).await.unwrap();
    assert_eq!(hit.to_string(), "a.txt:2:--pre=touch\n");
    for pattern in ["$(touch pwned)", "x\" ; touch pwned; \"", "-O touch pwned"] {
        let none = grep.invoke(json!({"pattern": pattern, "path": "a.txt"}), cx()).await.unwrap();
        assert_eq!(none.to_string(), "(no matches)");
    }
    let list = ListTool(dir.clone());
    assert!(list.invoke(json!({"path": "$(touch pwned)"}), cx()).await.is_ok());
    assert_eq!(list.invoke(json!({}), cx()).await.unwrap().to_string(), "a.txt\n");
    assert!(!dir.join("pwned").exists());

    std::fs::write(dir.join("größe.txt"), "two\n").unwrap();
    let names = list.invoke(json!({}), cx()).await.unwrap();
    assert_eq!(names.to_string(), "a.txt\ngröße.txt\n");
    let hit = grep.invoke(json!({"pattern": "two"}), cx()).await.unwrap();
    assert_eq!(hit.to_string(), "größe.txt:1:two\n");
    harness.shutdown().await;
}

/// A repository in `dir` with one commit, made with `config` set.
fn commit(dir: &Path, config: &str) {
    std::fs::write(dir.join("README"), "hello\n").unwrap();
    let git = format!(
        "git init -q && {config} && git add -A && \
         git -c user.name=t -c user.email=t@t commit -qm init"
    );
    assert!(Command::new("sh").arg("-c").arg(git).current_dir(dir).status().unwrap().success());
}

/// What the EM reads from an approved `build` in `dir` whose engineer writes `finished` to
/// `done.txt`.
async fn built_in(dir: PathBuf) -> String {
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
        em: Arc::new(PreservedThinking::new(em_model.clone())),
        engineers: Arc::new(PreservedThinking::new(engineers)),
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
    render_text(&built.content)
}

/// Git warns about an uncommitted file with CRLF line endings under `core.autocrlf=input`.
#[tokio::test]
async fn a_build_shows_the_diff_of_a_step_git_warns_about() {
    let repo = tempfile::tempdir().unwrap();
    let dir = repo.path().canonicalize().unwrap();
    commit(&dir, "git config core.autocrlf input");
    std::fs::write(dir.join("notes.txt"), "mine\r\n").unwrap();
    let built = built_in(dir).await;
    assert!(built.contains("+finished"), "{built}");
}

/// What the EM and its scouts read does not depend on how the user has git show things to them.
#[tokio::test]
async fn the_users_git_settings_change_nothing_an_agent_reads() {
    let repo = tempfile::tempdir().unwrap();
    let dir = repo.path().canonicalize().unwrap();
    commit(&dir, "true");
    let settings = [
        ("color.ui", "always"),
        ("core.hooksPath", "/nowhere"),
        ("diff.external", "false"),
        ("diff.noprefix", "true"),
        ("grep.column", "true"),
        ("status.showUntrackedFiles", "no"),
        ("submodule.recurse", "true"),
    ];
    for (name, value) in settings {
        let mut git = Command::new("git");
        git.args(["config", name, value]).current_dir(&dir);
        assert!(git.status().unwrap().success());
    }
    let built = built_in(dir.clone()).await;
    assert!(built.contains("+++ b/done.txt\n@@ -0,0 +1 @@\n+finished\n"), "{built}");

    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let hit = GrepTool(dir).invoke(json!({"pattern": "fin"}), Cx::for_test(&harness)).await;
    assert_eq!(hit.unwrap().to_string(), "done.txt:1:finished\n");
    harness.shutdown().await;
}

#[tokio::test]
async fn a_build_works_in_a_directory_below_the_top_of_its_repository() {
    let repo = tempfile::tempdir().unwrap();
    let dir = repo.path().canonicalize().unwrap().join("service");
    std::fs::create_dir(&dir).unwrap();
    commit(repo.path(), "true");
    let built = built_in(dir).await;
    assert!(built.contains("+finished"), "{built}");
}
