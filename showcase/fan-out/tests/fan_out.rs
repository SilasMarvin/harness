use std::num::NonZeroUsize;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use fan_out::FanOut;
use fan_out::Seat;
use fan_out::ask;
use fan_out::code;
use fan_out::code::Worktrees;
use fan_out::turns;
use harness_core::Agent;
use harness_core::AgentId;
use harness_core::CancelCause;
use harness_core::Event;
use harness_core::Events;
use harness_core::Harness;
use harness_core::ModelParams;
use harness_core::ModelRequest;
use harness_core::NoopJournal;
use harness_core::Policy;
use harness_core::Role;
use harness_core::text_content;
use harness_policies::Chat;
use harness_policies::Service;
use harness_testing::PreservedThinking;
use harness_testing::ScriptedProvider;
use harness_testing::Step;
use harness_testing::drain_events;
use harness_tools::BashOptions;
use harness_tools::BashTool;
use serde_json::json;

const WAIT: Duration = Duration::from_secs(10);

fn seat(provider: &Arc<ScriptedProvider>) -> Seat {
    let provider = Arc::new(PreservedThinking::new(provider.clone()));
    Seat { provider, params: ModelParams::new() }
}

fn harness() -> (Harness, Events) {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let events = harness.subscribe(NonZeroUsize::new(4096).unwrap());
    (harness, events)
}

fn lead(model: Arc<ScriptedProvider>, fan_out: impl Policy + 'static) -> Agent {
    let model = Arc::new(PreservedThinking::new(model));
    Agent::new(model, Arc::new(Service::new(Arc::new(fan_out))))
}

fn last_user(request: &ModelRequest) -> String {
    request.messages.iter().rev().find(|m| m.role == Role::User).unwrap().text()
}

fn children_of(events: &[Arc<Event>], parent: AgentId) -> Vec<AgentId> {
    let spawned = events.iter().filter_map(|e| match &**e {
        Event::AgentSpawned(e) if e.lineage.parent() == Some(parent) => Some(e.agent),
        _ => None,
    });
    spawned.collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn every_message_fans_out_to_n_children_and_the_lead_sees_every_reply() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("notes.txt"), "the needle is here\n").unwrap();
    let n = 3;
    let engineers: Vec<Arc<ScriptedProvider>> = (1..=n)
        .map(|i| {
            let mut first = vec![Step::text(format!("eng-{i} answers the first"))];
            if i == 1 {
                let search = json!({ "pattern": "needle" });
                first.insert(0, Step::tool_use("s", "search", search));
            }
            let second = Step::text(format!("eng-{i} answers the second"));
            Arc::new(ScriptedProvider::new(first.into_iter().chain([second])))
        })
        .collect();
    let seats = engineers.iter().map(seat).collect();
    let template = ask::subagent(root.path().to_path_buf(), ask::ROLE.into(), seats);
    let lead_model =
        Arc::new(ScriptedProvider::new([Step::text("merged one"), Step::text("merged two")]));
    let lead = lead(lead_model.clone(), FanOut::new(n, template, Chat::new(turns())));

    let (harness, events) = harness();
    let lead = harness.spawn(lead).execute().await.unwrap();
    let me = harness.endpoint();
    for (message, answer) in [("Where is the needle?", "merged one"), ("And why?", "merged two")] {
        let reply = me.request(lead.id(), text_content(message), WAIT).await.unwrap();
        assert_eq!(reply.text(), answer);
    }
    lead.close_inbox();
    let events = drain_events(events, 2 * n + 1, WAIT).await;
    harness.shutdown().await;

    assert_eq!(children_of(&events, lead.id()).len(), 2 * n, "not N children per message");
    let requests = lead_model.requests();
    assert_eq!(requests.len(), 2);
    for (request, (message, round)) in requests.iter().zip([("Where", "first"), ("why", "second")])
    {
        let [asked, brief] = &request.messages[request.messages.len() - 2..] else { panic!() };
        assert_eq!(asked.role, Role::User);
        assert!(asked.text().contains(message), "{}", asked.text());
        let brief = brief.text();
        for i in 1..=n {
            assert!(brief.contains(&format!("eng-{i} answers the {round}")), "{brief}");
        }
    }
    let first = engineers[0].requests();
    assert_eq!(first.len(), 3);
    let tools: Vec<&str> = first[0].tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(tools, ["read_file", "search"]);
    let found = serde_json::to_string(first[1].messages.last().unwrap()).unwrap();
    assert!(found.contains("notes.txt:1: the needle is here"), "{found}");
    let second = last_user(&first[2]);
    assert!(second.contains("merged one") && second.contains("And why?"), "{second}");
}

#[tokio::test(flavor = "multi_thread")]
async fn cancelling_the_lead_cancels_its_children() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().to_path_buf();
    let n = 4;
    let template = move |_| {
        let sleep = Step::tool_use("b", "bash", json!({ "command": "sleep 60" }));
        let model = Arc::new(ScriptedProvider::new([sleep]));
        let bash = BashTool::new(&path, BashOptions::default()).unwrap();
        Ok(Agent::new(model, Arc::new(Chat::new(turns()))).tool(Arc::new(bash)))
    };
    let lead =
        lead(Arc::new(ScriptedProvider::new([])), FanOut::new(n, template, Chat::new(turns())));

    let (harness, mut events) = harness();
    let lead = harness.spawn(lead).execute().await.unwrap();
    harness.endpoint().send(lead.id(), text_content("Go.")).unwrap();
    let mut sleeping = 0;
    while sleeping < n {
        if let Event::ToolCallStarted(_) = &*events.recv().await.unwrap() {
            sleeping += 1;
        }
    }
    lead.cancel();
    let joined = tokio::time::timeout(WAIT, lead.join()).await.expect("the lead did not stop");
    assert!(joined.is_err());
    let rest = drain_events(events, n + 1, WAIT).await;
    let cancelled = rest.iter().filter(|e| {
        matches!(&***e, Event::AgentFinished(f) if f.agent != lead.id() && f.cancel_cause == Some(CancelCause::Cancelled))
    });
    assert_eq!(cancelled.count(), n);
    harness.shutdown().await;
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git").arg("-C").arg(dir).args(args).output().unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// Make `dir` a repository, whose user is `user`, with one commit of what is there.
fn commit_all(dir: &Path) {
    git(dir, &["init", "-q"]);
    git(dir, &["config", "user.name", "user"]);
    git(dir, &["config", "user.email", "user@localhost"]);
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-qm", "start"]);
}

fn write(path: &str, content: &str) -> Step {
    Step::tool_use("w", "write_file", json!({ "file_path": path, "content": content }))
}

#[tokio::test(flavor = "multi_thread")]
async fn in_the_code_preset_the_pick_lands_and_the_worktrees_go() {
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(repo.join("answer.txt"), "todo\n").unwrap();
    commit_all(&repo);

    let answers = ["ok one\n", "nope\n", "ok three\n"];
    let engineers: Vec<Arc<ScriptedProvider>> = answers
        .iter()
        .map(|answer| {
            Arc::new(ScriptedProvider::new([
                write("../escape.txt", "out"),
                write("answer.txt", answer),
                Step::text(format!("wrote {answer:?}")),
            ]))
        })
        .collect();
    let trees = Worktrees::new(repo.clone());
    let seats = engineers.iter().map(seat).collect();
    let template =
        code::subagent(trees.clone(), "grep -q ok answer.txt".into(), code::ROLE.into(), seats);
    let choice = |n: usize| json!({"variant": n, "what": format!("variant {n}"), "why": "because"});
    let ranking = json!({"top": [choice(3), choice(1)], "tradeoff": "t"}).to_string();
    let lead_model = Arc::new(ScriptedProvider::new([Step::text(ranking)]));
    let fan_out = FanOut::new(answers.len(), template, code::lead(trees.clone()));
    let lead = lead(lead_model.clone(), fan_out);

    let (harness, _) = harness();
    let lead = harness.spawn(lead).execute().await.unwrap();
    let reply = harness.endpoint().request(lead.id(), text_content("Say ok."), WAIT).await.unwrap();
    let ranking =
        harness_policies::StructuredOutput::<code::Ranking>::parse(&reply.text()).unwrap();
    assert_eq!(ranking.top[0].variant, 3);

    let brief = last_user(&lead_model.requests()[0]);
    for answer in answers {
        assert!(brief.contains(&format!("+{}", answer.trim())), "{brief}");
    }
    assert_eq!(brief.matches("Tests FAIL").count(), 1, "{brief}");
    let dirs = trees.dirs();
    assert_eq!(dirs.len(), 3);
    assert!(
        dirs.iter().all(|d| !d.parent().unwrap().join("escape.txt").exists()),
        "a write escaped"
    );

    trees.land(ranking.top[0].variant).unwrap();
    trees.clear();
    assert_eq!(std::fs::read_to_string(repo.join("answer.txt")).unwrap(), "ok three\n");
    assert!(dirs.iter().all(|d| !d.exists()), "a worktree is left");
    assert_eq!(git(&repo, &["worktree", "list"]).lines().count(), 1);
    assert_eq!(git(&repo, &["branch", "--format=%(refname:short)"]).lines().count(), 1);
    lead.close_inbox();
    harness.shutdown().await;
}

/// What the lead reads of one engineer that adds `new.txt` to `repo`, and the worktree it did so
/// in.
async fn one_engineer(repo: &Path) -> (String, Arc<Worktrees>) {
    let engineer =
        Arc::new(ScriptedProvider::new([write("new.txt", "hello\n"), Step::text("Done.")]));
    let trees = Worktrees::new(repo.to_path_buf());
    let template =
        code::subagent(trees.clone(), "true".into(), code::ROLE.into(), vec![seat(&engineer)]);
    let choice = json!({"variant": 1, "what": "adds new.txt", "why": "because"});
    let ranking = json!({"top": [choice], "tradeoff": "t"}).to_string();
    let lead_model = Arc::new(ScriptedProvider::new([Step::text(ranking)]));
    let lead = lead(lead_model.clone(), FanOut::new(1, template, code::lead(trees.clone())));
    let (harness, _) = harness();
    let lead = harness.spawn(lead).execute().await.unwrap();
    let _ = harness.endpoint().request(lead.id(), text_content("Go."), WAIT).await;
    harness.shutdown().await;
    (last_user(&lead_model.requests()[0]), trees)
}

/// A repository in `dir` with an executable pre-commit hook that runs `hook`.
#[cfg(unix)]
fn with_hook(dir: &Path, hook: &str) {
    let path = dir.join("hooks/pre-commit");
    std::fs::create_dir(path.parent().unwrap()).unwrap();
    std::fs::write(&path, format!("#!/bin/sh\n{hook}\n")).unwrap();
    std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    commit_all(dir);
    git(dir, &["config", "core.hooksPath", "hooks"]);
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn the_lead_reads_an_engineers_diff_whatever_the_repositorys_settings() {
    for settings in [
        &[("core.hooksPath", "hooks")][..],
        &[("commit.gpgSign", "true"), ("gpg.program", "false")],
        &[("status.showUntrackedFiles", "no")],
        &[("diff.external", "false")],
        &[("diff.noprefix", "true"), ("color.ui", "always")],
    ] {
        let repo = tempfile::tempdir().unwrap();
        with_hook(repo.path(), "exit 1");
        git(repo.path(), &["config", "--unset", "core.hooksPath"]);
        for (name, value) in settings {
            git(repo.path(), &["config", name, value]);
        }
        let (brief, _trees) = one_engineer(repo.path()).await;
        let diff = "+++ b/new.txt\n@@ -0,0 +1 @@\n+hello\n";
        assert!(brief.contains(diff), "{settings:?}: {brief}");
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_variant_lands_as_a_commit_of_the_user_that_passed_their_hooks() {
    let repo = tempfile::tempdir().unwrap();
    let repo = repo.path();
    with_hook(
        repo,
        "git diff --cached --name-only; exec test -e \"$(git rev-parse --git-common-dir)/ok\"",
    );
    let start = git(repo, &["rev-parse", "HEAD"]);
    let (_, trees) = one_engineer(repo).await;

    let refused = format!("{:#}", trees.land(1).unwrap_err());
    assert_eq!(git(repo, &["rev-parse", "HEAD"]), start);
    assert!(refused.contains("new.txt"), "the hook sees the change: {refused}");
    let commit = refused.split(' ').nth(1).unwrap();
    assert_eq!(git(repo, &["show", &format!("{commit}:new.txt")]), "hello\n");

    std::fs::write(repo.join(".git/ok"), "").unwrap();
    trees.land(1).unwrap();
    assert_eq!(std::fs::read_to_string(repo.join("new.txt")).unwrap(), "hello\n");
    let by = git(repo, &["log", "-1", "--format=%an %cn %s"]);
    assert_eq!(by, "fan-out user eng-1: Done.\n");
}
