use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use harness_core::ModelParams;
use harness_testing::ScriptedProvider;
use harness_testing::Step;
use serde_json::json;
use tournament::Engineer;
use tournament::Hidden;
use tournament::Race;
use tournament::STYLES;
use tournament::State;

const JUDGE: &str = "test ! -e .git || { echo 'the snapshot holds .git'; exit 1; }
grep -qx ok answer.txt || { echo 'answer.txt is not ok'; exit 1; }";

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// A repository whose `answer.txt` is not yet `ok`, and a race on it judged by a hidden script.
fn setup(root: &Path) -> Race {
    let repo = root.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(repo.join("answer.txt"), "todo\n").unwrap();
    git(&repo, &["init", "-q"]);
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "start"]);
    let dir = root.join("run");
    std::fs::create_dir_all(&dir).unwrap();
    Race {
        task: "Make answer.txt say ok.".into(),
        repo,
        dir,
        test: "sh referee.sh".into(),
        hidden: Some(Hidden { path: "referee.sh".into(), contents: JUDGE.into() }),
    }
}

fn engineer(name: &str, steps: Vec<Step>) -> Engineer {
    Engineer {
        name: name.into(),
        style: &STYLES[0],
        provider: Arc::new(ScriptedProvider::new(steps)),
        params: ModelParams::default(),
    }
}

fn bash(id: &str, command: &str) -> Step {
    Step::tool_call(id, "bash", json!({ "command": command }))
}

fn write(id: &str, path: &str, content: &str) -> Step {
    Step::tool_call(id, "write_file", json!({ "file_path": path, "content": content }))
}

fn submit(id: &str) -> Step {
    Step::tool_call(id, "submit", json!({}))
}

#[tokio::test(flavor = "multi_thread")]
async fn first_green_submission_cancels_everyone_else_mid_work() {
    let root = tempfile::tempdir().unwrap();
    let race = setup(root.path());
    let (repo, run) = (race.repo.clone(), race.dir.clone());
    let engineers = vec![
        engineer(
            "eng-1",
            vec![
                bash("b1", "sleep 0.5"),
                write("w1", "answer.txt", "ok\n"),
                submit("s1"),
                Step::text("done"),
            ],
        ),
        engineer(
            "eng-2",
            vec![
                write("w1", "../escape.txt", "out"),
                write("w2", "answer.txt", "nope\n"),
                submit("s1"),
                bash("b1", "sleep 30"),
                Step::text("never"),
            ],
        ),
        engineer("eng-3", vec![bash("b1", "sleep 30"), Step::text("never")]),
    ];

    let start = Instant::now();
    let finish = tournament::race(race, engineers).await.unwrap();
    assert!(start.elapsed() < Duration::from_secs(20), "the losers' sleeps were not cancelled");

    let winner = finish.winner.expect("a winner");
    assert_eq!(winner.name, "eng-1");
    assert!(winner.diff.contains("+ok"), "{}", winner.diff);
    assert!(!winner.diff.contains("referee.sh"), "the hidden file leaked into the diff");
    let states: Vec<&State> = finish.rows.iter().map(|row| &row.state).collect();
    assert_eq!(states, [&State::Won, &State::Cancelled, &State::Cancelled]);
    assert_eq!(finish.rows[1].submits, 1);
    assert_eq!(finish.rows[1].test, "answer.txt is not ok");
    assert!(!run.join("escape.txt").exists(), "a write escaped its worktree");

    assert_eq!(git(&repo, &["worktree", "list"]).lines().count(), 1);
    let branches = git(&repo, &["branch", "--format=%(refname:short)"]);
    assert_eq!(
        branches.lines().filter(|b| b.contains("eng-")).collect::<Vec<_>>(),
        [winner.branch.as_str()]
    );
    assert_eq!(git(&repo, &["show", &format!("{}:answer.txt", winner.branch)]), "ok\n");
}

#[tokio::test(flavor = "multi_thread")]
async fn finishing_without_submitting_is_judged_and_red_wins_nothing() {
    let root = tempfile::tempdir().unwrap();
    let race = setup(root.path());
    let engineers = vec![engineer(
        "eng-1",
        vec![write("w1", "answer.txt", "nope\n"), Step::text("I think I am done")],
    )];
    let finish = tournament::race(race, engineers).await.unwrap();
    assert!(finish.winner.is_none());
    assert_eq!(finish.rows[0].state, State::Out("done, red".into()));
    assert_eq!(finish.rows[0].submits, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_race_that_fails_to_start_leaves_no_worktrees_or_branches() {
    let root = tempfile::tempdir().unwrap();
    let race = setup(root.path());
    let repo = race.repo.clone();
    let twins = vec![engineer("eng-1", vec![]), engineer("eng-1", vec![])];
    assert!(tournament::race(race, twins).await.is_err());
    assert_eq!(git(&repo, &["worktree", "list"]).lines().count(), 1);
    let branches = git(&repo, &["branch", "--format=%(refname:short)"]);
    assert!(!branches.contains("eng-"), "{branches}");
}
