use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use best_of_four::Bench;
use best_of_four::Engineer;
use best_of_four::STYLES;
use harness_core::ModelParams;
use harness_core::Role;
use harness_testing::ScriptedProvider;
use harness_testing::Step;
use serde_json::json;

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

fn bash(id: &str, command: &str) -> Step {
    Step::tool_call(id, "bash", json!({ "command": command }))
}

fn write(id: &str, path: &str, content: &str) -> Step {
    Step::tool_call(id, "write_file", json!({ "file_path": path, "content": content }))
}

/// Engineer `n`: in each round, waits two seconds, writes `answer.txt` and replies.
fn engineer(n: usize, rounds: [&str; 2]) -> Engineer {
    let mut steps = Vec::new();
    for answer in rounds {
        steps.extend([
            bash("b", "sleep 2"),
            write("w", "../escape.txt", "out"),
            write("w", "answer.txt", answer),
            Step::text(format!("eng-{n} wrote {answer:?}")),
        ]);
    }
    Engineer {
        name: format!("eng-{n}"),
        style: &STYLES[n - 1],
        provider: Arc::new(ScriptedProvider::new(steps)),
        params: ModelParams::default(),
    }
}

fn ranking(first: usize, second: usize) -> Step {
    let choice = |n| json!({"variant": n, "what": format!("variant {n}"), "why": "because"});
    Step::text(json!({"top": [choice(first), choice(second)], "tradeoff": "t"}).to_string())
}

#[tokio::test(flavor = "multi_thread")]
async fn four_variants_in_worktrees_ranked_by_a_lead_and_the_pick_lands() {
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(repo.join("answer.txt"), "todo\n").unwrap();
    git(&repo, &["init", "-q"]);
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "start"]);

    let answers = [
        ["ok one\n", "ok again\n"],
        ["nope\n", "x\n"],
        ["ok three\n", "y\n"],
        ["ok four\n", "z\n"],
    ];
    let engineers = answers.iter().enumerate().map(|(i, rounds)| engineer(i + 1, *rounds));
    let lead = Arc::new(ScriptedProvider::new([ranking(3, 1), ranking(1, 2)]));
    let bench = Bench {
        repo: repo.clone(),
        test: "grep -q ok answer.txt".into(),
        engineers: engineers.collect(),
        lead: lead.clone(),
        lead_params: ModelParams::default(),
    };

    let start = Instant::now();
    let round = bench.round("Make answer.txt say ok.").await.unwrap();
    assert!(start.elapsed() < Duration::from_secs(7), "the engineers did not run in parallel");

    let dirs: Vec<PathBuf> = round.variants.iter().map(|v| v.dir.clone()).collect();
    for (i, v) in round.variants.iter().enumerate() {
        assert_eq!(dirs.iter().filter(|d| **d == v.dir).count(), 1, "worktrees are shared");
        assert_eq!(git(&v.dir, &["show", "HEAD:answer.txt"]), answers[i][0]);
    }
    assert_eq!(
        round.variants.iter().map(|v| v.passed).collect::<Vec<_>>(),
        [true, false, true, true]
    );
    assert!(!dirs[0].parent().unwrap().join("escape.txt").exists(), "a write escaped");

    let requests = lead.requests();
    assert_eq!(requests.len(), 1);
    let brief = requests[0].messages.iter().find(|m| m.role == Role::User).unwrap().text();
    for (i, [answer, _]) in answers.iter().enumerate() {
        assert!(brief.contains(&format!("## Variant {}", i + 1)), "{brief}");
        assert!(brief.contains(&format!("+{}", answer.trim())), "{brief}");
        assert!(brief.contains(&format!("eng-{} wrote", i + 1)), "{brief}");
    }
    assert!(brief.contains("Tests FAIL"), "{brief}");

    assert_eq!(round.ranked(1).unwrap().name, "eng-3");
    round.land(1).unwrap();
    drop(round);
    assert_eq!(std::fs::read_to_string(repo.join("answer.txt")).unwrap(), "ok three\n");
    assert!(dirs.iter().all(|d| !d.exists()), "a worktree is left");
    assert_eq!(git(&repo, &["worktree", "list"]).lines().count(), 1);
    assert_eq!(git(&repo, &["branch", "--format=%(refname:short)"]).lines().count(), 1);

    let round = bench.round("Again.").await.unwrap();
    let brief = lead.requests()[1].messages.iter().find(|m| m.role == Role::User).unwrap().text();
    assert!(brief.contains("-ok three"), "the second round did not start from the pick: {brief}");
    drop(round);
    assert_eq!(std::fs::read_to_string(repo.join("answer.txt")).unwrap(), "ok three\n");
    assert_eq!(git(&repo, &["worktree", "list"]).lines().count(), 1);
    assert_eq!(git(&repo, &["branch", "--format=%(refname:short)"]).lines().count(), 1);
}
