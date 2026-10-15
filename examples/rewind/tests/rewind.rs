use std::num::NonZeroU32;
use std::num::NonZeroUsize;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use harness_core::Agent;
use harness_core::Event;
use harness_core::Harness;
use harness_core::Role;
use harness_core::StopReason;
use harness_core::ToolChoice;
use harness_policies::OnMaxTokens;
use harness_policies::Turns;
use harness_testing::MemoryJournal;
use harness_testing::ScriptedProvider;
use harness_testing::Step;
use harness_tools::FileOptions;
use harness_tools::ReadFileOptions;
use harness_tools::ReadFileTool;
use harness_tools::WriteFileTool;
use rewind::Lesson;
use rewind::Rewind;
use rewind::Verdict;
use rewind::Workspace;
use serde_json::json;

fn turns(max: u32) -> Turns {
    Turns {
        on_max_tokens: OnMaxTokens::Fail,
        max_turns: NonZeroU32::new(max),
        max_tool_concurrency: NonZeroUsize::MIN,
    }
}

const LESSON: &str = "The check wants `right` in answer.txt, not `wrong`.";

fn repo() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("answer.txt"), "draft\n").unwrap();
    let init = "git init -q && git add -A && git -c user.name=t -c user.email=t@t commit -qm base";
    let status =
        std::process::Command::new("sh").arg("-c").arg(init).current_dir(dir.path()).status();
    assert!(status.unwrap().success());
    dir
}

fn write(id: &str, file: &str, content: &str) -> (String, String, serde_json::Value) {
    (id.into(), "write_file".into(), json!({"file_path": file, "content": content}))
}

async fn run(
    dir: &Path,
    steps: Vec<Step>,
    rewind: bool,
) -> (Arc<ScriptedProvider>, Arc<MemoryJournal>, String) {
    let workspace = Workspace::open(dir, "grep -qx right answer.txt").await.unwrap();
    let policy = Rewind { workspace, attempts: 3, turns: turns(5), rewind };
    let provider = Arc::new(ScriptedProvider::new(steps));
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let agent = Agent::new(provider.clone(), Arc::new(policy))
        .instructions("You are an engineer.")
        .tool(Arc::new(ReadFileTool::new(dir, ReadFileOptions::default()).unwrap()))
        .tool(Arc::new(WriteFileTool::new(dir, FileOptions::default()).unwrap()));
    let mut handle =
        harness.spawn(agent).prompt("Put the answer in answer.txt.").execute().await.unwrap();
    let reply = handle.join().await.unwrap();
    harness.shutdown().await;
    (provider, journal, reply.text())
}

fn custom<E: harness_core::CustomEvent>(journal: &MemoryJournal) -> Vec<E> {
    journal.records().iter().filter_map(|r| r.custom::<E>()).map(Result::unwrap).collect()
}

#[tokio::test]
async fn a_failed_attempt_is_rewound_to_the_task_and_its_lesson() {
    let dir = repo();
    let steps = vec![
        Step::tool_calls([
            write("w1", "answer.txt", "wrong\n"),
            write("w2", "junk.txt", "scratch\n"),
        ]),
        Step::text("Done: wrote the answer."),
        Step::text(LESSON),
        Step::tool_call("r1", "read_file", json!({"file_path": "answer.txt"})),
        Step::tool_call(
            "w3",
            "write_file",
            json!({"file_path": "answer.txt", "content": "right\n"}),
        ),
        Step::text("Done again."),
    ];
    let (provider, journal, reply) = run(dir.path(), steps, true).await;

    assert_eq!(reply, "Done again.");
    assert_eq!(std::fs::read_to_string(dir.path().join("answer.txt")).unwrap(), "right\n");
    assert!(!dir.path().join("junk.txt").exists(), "the reset removes untracked files");

    let requests = provider.requests();
    let sample = &requests[2];
    assert!(matches!(sample.params.tool_choice, ToolChoice::None));
    assert!(sample.messages.last().unwrap().text().contains("about to be erased"));
    assert!(
        sample.messages.iter().any(|m| m.role == Role::Tool),
        "the lesson sees the failed attempt"
    );

    let retry = &requests[3];
    let roles: Vec<Role> = retry.messages.iter().map(|m| m.role).collect();
    assert_eq!(
        roles,
        [Role::System, Role::User, Role::User],
        "task, then the lessons; nothing of attempt 1"
    );
    assert!(retry.messages[2].text().contains(LESSON));
    let read = serde_json::to_string(requests[4].messages.last().unwrap()).unwrap();
    assert!(read.contains("draft"), "files are back at the base: {read}");

    let lessons = custom::<Lesson>(&journal);
    assert_eq!(lessons.len(), 1);
    assert_eq!((lessons[0].attempt, lessons[0].text.as_str()), (1, LESSON));
    let verdicts: Vec<bool> = custom::<Verdict>(&journal).iter().map(|v| v.passed).collect();
    assert_eq!(verdicts, [false, true]);

    let events: Vec<Arc<Event>> = journal.records().into_iter().map(|r| r.event).collect();
    assert_eq!(events.iter().filter(|e| matches!(&***e, Event::ContextCheckpoint(_))).count(), 1);
    let erased = events.iter().any(|e| match &**e {
        Event::MessageAppended(m) => m.message.text().contains("Done: wrote the answer."),
        _ => false,
    });
    assert!(erased, "the journal keeps the rewound attempt");
}

#[tokio::test]
async fn running_out_of_turns_or_tokens_is_a_dead_end_too() {
    let dir = repo();
    let mut steps: Vec<Step> = (0..5)
        .map(|i| Step::tool_call(format!("r{i}"), "read_file", json!({"file_path": "answer.txt"})))
        .collect();
    steps.push(Step::text("Wandered off."));
    steps.push(Step::text("So, first I will consid").stop(StopReason::MaxTokens));
    steps.push(Step::text("Think less."));
    steps.push(Step::tool_call(
        "w",
        "write_file",
        json!({"file_path": "answer.txt", "content": "right\n"}),
    ));
    steps.push(Step::text("Done."));
    let (provider, journal, reply) = run(dir.path(), steps, true).await;

    assert_eq!(reply, "Done.");
    let verdicts = custom::<Verdict>(&journal);
    assert!(verdicts[0].report.contains("all 5 of its model turns"));
    assert!(verdicts[1].report.contains("token limit"));
    let requests = provider.requests();
    assert_eq!(requests[6].messages.len(), 3);
    assert_eq!(requests[8].messages.len(), 3);
    assert!(requests[8].messages[2].text().contains("2. Think less."));
}

#[tokio::test]
async fn without_rewind_the_failure_stays_in_context() {
    let dir = repo();
    let steps = vec![
        Step::tool_call(
            "w1",
            "write_file",
            json!({"file_path": "answer.txt", "content": "wrong\n"}),
        ),
        Step::text("Done."),
        Step::tool_call(
            "w2",
            "write_file",
            json!({"file_path": "answer.txt", "content": "right\n"}),
        ),
        Step::text("Fixed."),
    ];
    let (provider, journal, reply) = run(dir.path(), steps, false).await;

    assert_eq!(reply, "Fixed.");
    let retry = &provider.requests()[2];
    assert_eq!(retry.messages.len(), 6, "system, task, attempt 1's three messages, the failure");
    assert!(retry.messages[5].text().starts_with("The attempt failed"));
    assert!(custom::<Lesson>(&journal).is_empty());
    assert!(!journal.records().iter().any(|r| matches!(&*r.event, Event::ContextCheckpoint(_))));
}

#[tokio::test]
async fn a_check_that_hangs_times_out_as_a_failed_attempt() {
    let dir = repo();
    let workspace = Workspace::open(dir.path(), "sleep 30; true").await.unwrap();
    let policy = Rewind {
        workspace: workspace.timeout(Duration::from_millis(300)),
        attempts: 1,
        turns: turns(5),
        rewind: true,
    };
    let provider = Arc::new(ScriptedProvider::new([Step::text("Done.")]));
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let agent = Agent::new(provider, Arc::new(policy));
    let started = Instant::now();
    let mut handle = harness.spawn(agent).prompt("Do it.").execute().await.unwrap();
    assert!(handle.join().await.is_err());
    harness.shutdown().await;

    assert!(started.elapsed() < Duration::from_secs(10));
    let verdicts = custom::<Verdict>(&journal);
    assert!(!verdicts[0].passed);
    assert!(verdicts[0].report.contains("timed out"), "{}", verdicts[0].report);
}
