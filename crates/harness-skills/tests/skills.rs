use std::num::NonZeroUsize;
use std::sync::Arc;

use async_trait::async_trait;
use harness_core::Agent;
use harness_core::AgentId;
use harness_core::Block;
use harness_core::Cx;
use harness_core::DynTool;
use harness_core::Event;
use harness_core::Harness;
use harness_core::Message;
use harness_core::ModelRequest;
use harness_core::NoopJournal;
use harness_core::Policy;
use harness_core::Role;
use harness_core::Session;
use harness_core::ToolError;
use harness_core::ToolResult;
use harness_core::middleware::ContextUpdate;
use harness_core::middleware::ContextUpdateReq;
use harness_core::middleware::Middleware;
use harness_core::middleware::Next;
use harness_core::render_text;
use harness_policies::Action;
use harness_policies::Chat;
use harness_policies::OnMaxTokens;
use harness_policies::OnRefused;
use harness_policies::TurnLoop;
use harness_policies::Turns;
use harness_skills::BuildError;
use harness_skills::Skill;
use harness_skills::Skills;
use harness_testing::EchoTool;
use harness_testing::MemoryJournal;
use harness_testing::ScriptedProvider;
use harness_testing::Step;
use harness_testing::check_tool_pairing;
use harness_tools::TaskTool;
use serde_json::Value;
use serde_json::json;

const REVIEW: &str = "FULL_REVIEW_PROMPT: trace changed behavior through callers.";
const NOTES: &str = "FULL_NOTES_PROMPT: explain user-visible changes.";
const BUILD: &str = "FULL_BUILD_PROMPT: implement the requested change and verify it.";

fn skill(name: &str, description: &str, body: &str) -> Skill {
    Skill { name: name.into(), description: description.into(), body: body.into() }
}

fn catalog(reverse: bool, review_prompt: &str) -> Skills {
    let mut skills = vec![
        skill("review", "Review Rust changes.", review_prompt),
        skill("release-notes", "Write release notes.\nPreserve \"quotes\".", NOTES),
    ];
    if reverse {
        skills.reverse();
    }
    Skills::new(skills).unwrap()
}

fn wire(request: &ModelRequest) -> String {
    let tools: Vec<_> = request
        .tools
        .iter()
        .map(|tool| {
            json!({
                "name": tool.name, "description": tool.description, "schema": tool.input_schema
            })
        })
        .collect();
    serde_json::to_string(&json!({"messages": request.messages, "tools": tools})).unwrap()
}

fn results(request: &ModelRequest) -> Vec<&ToolResult> {
    request
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(Block::as_tool_result)
        .collect()
}

async fn initial_request(skills: &Skills, base: &str) -> ModelRequest {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let provider = Arc::new(ScriptedProvider::new([Step::text("done")]));
    let agent = Agent::new(provider.clone(), Arc::new(Chat::new(turns())))
        .instructions(skills.instructions(base))
        .tool(Arc::new(skills.clone()));
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    handle.join().await.unwrap();
    harness.shutdown().await;
    provider.requests().remove(0)
}

#[tokio::test]
async fn descriptions_are_in_one_system_prompt_and_bodies_load_only_when_read() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let provider = Arc::new(ScriptedProvider::new([
        Step::tool_use("known", "read_skill", json!({"name": "review"})),
        Step::tool_use("unknown", "read_skill", json!({"name": "missing"})),
        Step::text("done"),
    ]));
    let skills = catalog(false, REVIEW);
    let agent = Agent::new(provider.clone(), Arc::new(Chat::new(turns())))
        .instructions(skills.instructions("Base instructions."))
        .tool(Arc::new(skills));
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    assert_eq!(handle.join().await.unwrap().text(), "done");
    let requests = provider.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0].messages.len(), 2);
    assert_eq!(requests[0].messages[0].role, Role::System);
    assert_eq!(requests[0].messages[1].role, Role::User);
    let prompt = requests[0].messages[0].text();
    assert!(prompt.starts_with("Base instructions.\n\nAvailable skills"));
    assert!(prompt.contains("Review Rust changes."));
    assert!(prompt.contains("Write release notes."));
    assert!(prompt.find("release-notes").unwrap() < prompt.find("\"review\"").unwrap());
    assert!(!wire(&requests[0]).contains(REVIEW));
    assert!(!wire(&requests[0]).contains(NOTES));
    assert_eq!(requests[0].tools.len(), 1);
    assert_eq!(requests[0].tools[0].name, "read_skill");
    for request in &requests {
        assert_eq!(request.messages[0].text(), prompt);
        assert!(!wire(request).contains(NOTES));
        check_tool_pairing(&request.messages).unwrap();
    }
    let known = results(&requests[1]);
    assert_eq!(known.len(), 1);
    assert_eq!(known[0].id, "known");
    assert!(!known[0].is_error);
    assert_eq!(render_text(&known[0].content), REVIEW);
    let final_results = results(&requests[2]);
    assert_eq!(final_results.len(), 2);
    assert_eq!(final_results[1].id, "unknown");
    assert!(final_results[1].is_error);
    assert_eq!(render_text(&final_results[1].content), "unknown skill: missing");
    assert_eq!(handle.snapshot().history[0].text(), prompt);
    let records: Vec<_> = journal
        .records()
        .iter()
        .map(|record| serde_json::to_value(&record.event).unwrap())
        .collect();
    let journal_json = serde_json::to_string(&records).unwrap();
    assert!(journal_json.contains("Available skills"));
    assert!(journal_json.contains(REVIEW));
    assert!(!journal_json.contains(NOTES));
    harness.shutdown().await;
}

#[tokio::test]
async fn prompt_and_schema_bytes_are_stable_across_order_and_body_changes() {
    let first = initial_request(&catalog(false, REVIEW), "Base instructions.").await;
    let reversed = initial_request(&catalog(true, REVIEW), "Base instructions.").await;
    let changed_body =
        initial_request(&catalog(false, "REVISED_FULL_PROMPT"), "Base instructions.").await;
    assert_eq!(wire(&first), wire(&reversed));
    assert_eq!(wire(&first), wire(&changed_body));
    let prompt = first.messages[0].text();
    let (_, entries) = prompt.split_once("\n[\n").unwrap();
    let parsed: Value = serde_json::from_str(&format!("[\n{entries}")).unwrap();
    assert_eq!(parsed[0]["name"], "release-notes");
    assert_eq!(parsed[0]["description"], "Write release notes.\nPreserve \"quotes\".");
    assert_eq!(
        first.tools[0].input_schema,
        json!({
            "type": "object",
            "properties": {"name": {
                "type": "string",
                "description": "The skill's exact name, as the system prompt lists it."
            }},
            "required": ["name"],
            "additionalProperties": false
        })
    );
}

#[tokio::test]
async fn reader_returns_exact_bodies_and_rejects_unknown_or_invalid_arguments() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let reader: Arc<dyn DynTool> = Arc::new(catalog(false, REVIEW));
    let cx = Cx::for_test(&harness);
    assert_eq!(
        reader.invoke(json!({"name": "review"}), cx.clone()).await.unwrap().to_string(),
        REVIEW
    );
    assert_eq!(
        reader.invoke(json!({"name": "release-notes"}), cx.clone()).await.unwrap().to_string(),
        NOTES
    );
    for invalid in
        [json!({}), json!({"name": 42}), json!({"name": "review", "extra": true}), json!("review")]
    {
        let error = reader.invoke(invalid, cx.clone()).await.unwrap_err();
        assert!(matches!(error, ToolError::Failed { .. }), "{error:?}");
        assert!(error.to_string().starts_with("invalid arguments:"), "{error}");
    }
    let error = reader.invoke(json!({"name": "Review"}), cx).await.unwrap_err();
    assert!(
        matches!(&error, ToolError::Failed { .. }) && error.to_string() == "unknown skill: Review"
    );
    harness.shutdown().await;
}

#[tokio::test]
async fn empty_base_instructions_are_handled_without_extra_messages() {
    let no_base = initial_request(&catalog(false, REVIEW), "").await;
    assert_eq!(no_base.messages.len(), 2);
    assert!(no_base.messages[0].text().starts_with("Available skills"));
    assert_eq!(no_base.messages[0].text(), catalog(false, REVIEW).instructions(""));
}

#[tokio::test]
async fn an_empty_catalog_blank_and_duplicate_names_and_a_second_reader_are_errors() {
    assert_eq!(Skills::new([]).unwrap_err(), BuildError::Empty);
    assert_eq!(Skills::new([skill("  ", "d", "p")]).unwrap_err(), BuildError::EmptyName);
    assert_eq!(
        Skills::new([skill("review", "a", "p"), skill("review", "b", "q")]).unwrap_err(),
        BuildError::DuplicateName("review".into())
    );
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let agent = Agent::new(Arc::new(ScriptedProvider::new([])), Arc::new(Chat::new(turns())))
        .tool(Arc::new(catalog(false, REVIEW)))
        .tool(Arc::new(changed_catalog()));
    let spawned = harness.spawn(agent).prompt("go").execute().await;
    assert!(matches!(spawned, Err(harness_core::Error::InvalidTools(_))));
    harness.shutdown().await;
}

#[tokio::test]
async fn the_reader_sits_beside_the_agents_other_tools() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let provider = Arc::new(ScriptedProvider::new([
        Step::tool_use("echo", "echo", json!({"text": "retained"})),
        Step::text("done"),
    ]));
    let skills = catalog(false, REVIEW);
    let agent = Agent::new(provider.clone(), Arc::new(Chat::new(turns())))
        .tool(Arc::new(EchoTool))
        .instructions(skills.instructions("base"))
        .tool(Arc::new(skills));
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    handle.join().await.unwrap();
    let requests = provider.requests();
    assert!(requests[0].messages[0].text().starts_with("base\n\nAvailable skills"));
    assert_eq!(requests[0].tools.len(), 2);
    assert_eq!(requests[0].tools[0].name, "echo");
    assert_eq!(requests[0].tools[1].name, "read_skill");
    assert!(!results(&requests[1])[0].is_error);
    assert!(render_text(&results(&requests[1])[0].content).contains("retained"));
    harness.shutdown().await;
}

#[tokio::test]
async fn main_and_sub_agent_catalogs_are_isolated_even_for_the_same_skill_name() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let main_skills = Skills::new([
        skill("plan", "Coordinate a task.", "MAIN_PLAN_BODY"),
        skill("delegate", "Delegate work.", "MAIN_ONLY_BODY"),
    ])
    .unwrap();
    let worker_skills = Skills::new([
        skill("plan", "Implement a task.", "WORKER_PLAN_BODY"),
        skill("verify", "Verify changes.", "WORKER_ONLY_BODY"),
    ])
    .unwrap();
    let worker_provider = Arc::new(ScriptedProvider::new([
        Step::tool_use("worker-known", "read_skill", json!({"name": "plan"})),
        Step::tool_use("worker-unknown", "read_skill", json!({"name": "delegate"})),
        Step::text("worker done"),
    ]));
    let worker = Agent::new(worker_provider.clone(), Arc::new(Chat::new(turns())))
        .instructions(worker_skills.instructions("worker"))
        .tool(Arc::new(worker_skills));
    let main_provider = Arc::new(ScriptedProvider::new([
        Step::tool_use("main-known", "read_skill", json!({"name": "plan"})),
        Step::tool_use("spawn-worker", "task", json!({"prompt": "do the task"})),
        Step::text("main done"),
    ]));
    let main = Agent::new(main_provider.clone(), Arc::new(Chat::new(turns())))
        .instructions(main_skills.instructions("main"))
        .tool(Arc::new(main_skills))
        .tool(Arc::new(TaskTool::new("task", "Hand a task to the worker.", worker)));
    let handle = harness.spawn(main).prompt("go").execute().await.unwrap();
    assert_eq!(handle.join().await.unwrap().text(), "main done");
    let main_requests = main_provider.requests();
    let worker_requests = worker_provider.requests();
    assert_eq!(main_requests.len(), 3);
    assert_eq!(worker_requests.len(), 3);
    assert!(main_requests[0].messages[0].text().contains("Coordinate a task."));
    assert!(!main_requests[0].messages[0].text().contains("Implement a task."));
    assert!(worker_requests[0].messages[0].text().contains("Implement a task."));
    assert!(!worker_requests[0].messages[0].text().contains("Delegate work."));
    assert_eq!(render_text(&results(&main_requests[1])[0].content), "MAIN_PLAN_BODY");
    assert_eq!(render_text(&results(&worker_requests[1])[0].content), "WORKER_PLAN_BODY");
    let worker_unknown = results(&worker_requests[2])[1];
    assert!(worker_unknown.is_error);
    assert_eq!(render_text(&worker_unknown.content), "unknown skill: delegate");
    for request in &main_requests {
        assert!(!wire(request).contains("WORKER_PLAN_BODY"));
        check_tool_pairing(&request.messages).unwrap();
    }
    for request in &worker_requests {
        assert!(!wire(request).contains("MAIN_PLAN_BODY"));
        assert!(!wire(request).contains("MAIN_ONLY_BODY"));
        check_tool_pairing(&request.messages).unwrap();
    }
    harness.shutdown().await;
}

#[tokio::test]
async fn cloned_agents_and_resume_keep_one_journaled_index_and_restore_the_reader() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal).build();
    let provider = Arc::new(ScriptedProvider::new([
        Step::tool_use("first-read", "read_skill", json!({"name": "review"})),
        Step::text("first"),
        Step::tool_use("resumed-read", "read_skill", json!({"name": "review"})),
        Step::text("resumed"),
        Step::text("clone"),
    ]));
    let skills = catalog(false, REVIEW);
    let agent = Agent::new(provider.clone(), Arc::new(Chat::new(turns())))
        .instructions(skills.instructions("base"))
        .tool(Arc::new(skills));
    let first = harness.spawn(agent.clone()).prompt("go").execute().await.unwrap();
    first.join().await.unwrap();
    let resumed =
        harness.resume(first.id(), agent.clone()).prompt("again").execute().await.unwrap();
    assert_eq!(resumed.join().await.unwrap().text(), "resumed");
    let cloned = harness.spawn(agent).prompt("clone").execute().await.unwrap();
    cloned.join().await.unwrap();
    let requests = provider.requests();
    assert_eq!(requests.len(), 5);
    let first_prompt = serde_json::to_string(&requests[0].messages[0]).unwrap();
    for request in &requests {
        assert_eq!(serde_json::to_string(&request.messages[0]).unwrap(), first_prompt);
        assert_eq!(request.messages[0].text().matches("Available skills").count(), 1);
    }
    assert_eq!(render_text(&results(&requests[3])[1].content), REVIEW);
    harness.shutdown().await;
}

async fn journaled_history() -> (Arc<MemoryJournal>, AgentId, Vec<Arc<Message>>) {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let provider = Arc::new(ScriptedProvider::new([
        Step::tool_use("original-read", "read_skill", json!({"name": "review"})),
        Step::text("original answer"),
    ]));
    let skills = catalog(false, REVIEW);
    let agent = Agent::new(provider, Arc::new(Chat::new(turns())))
        .instructions(skills.instructions("old base"))
        .tool(Arc::new(skills));
    let handle = harness.spawn(agent).prompt("original request").execute().await.unwrap();
    handle.join().await.unwrap();
    let id = handle.id();
    let history = handle.snapshot().history.clone();
    harness.shutdown().await;
    (journal, id, history)
}

fn changed_catalog() -> Skills {
    Skills::new([
        skill("review", "Review Rust changes.", REVIEW),
        skill("build", "Build a requested change.", BUILD),
    ])
    .unwrap()
}

#[tokio::test]
async fn changed_skills_after_restart_restore_the_reader_and_apply_the_new_prompt() {
    let (journal, id, history) = journaled_history().await;
    let harness = Harness::builder(journal.clone()).build();
    let provider = Arc::new(ScriptedProvider::new([
        Step::tool_use("new-skill", "read_skill", json!({"name": "build"})),
        Step::text("resumed"),
    ]));
    let skills = changed_catalog();
    let instructions = skills.instructions("new base");
    let agent = Agent::new(provider.clone(), Arc::new(Chat::new(turns())))
        .instructions(instructions.clone())
        .tool(Arc::new(skills));
    let handle = harness.resume(id, agent).prompt("continue").execute().await.unwrap();
    handle.join().await.unwrap();
    let requests = provider.requests();
    assert_eq!(requests[0].messages[0].text(), instructions);
    assert!(requests[0].messages[0].text().contains("Build a requested change."));
    assert_eq!(
        serde_json::to_value(&requests[0].messages[1..history.len()]).unwrap(),
        serde_json::to_value(&history[1..]).unwrap()
    );
    assert_eq!(render_text(&results(&requests[1]).last().unwrap().content), BUILD);
    let checkpoints = journal
        .records()
        .iter()
        .filter(|record| matches!(*record.event, Event::ContextCheckpoint(_)))
        .count();
    assert_eq!(checkpoints, 1);
    harness.shutdown().await;
}

struct RefreshInstructions {
    text: String,
    upgrade_notice: Option<String>,
}

#[async_trait]
impl Middleware<ContextUpdate> for RefreshInstructions {
    async fn handle(
        &self,
        mut input: ContextUpdateReq,
        next: Next<ContextUpdate>,
    ) -> harness_core::Result<Vec<Arc<Message>>> {
        let head =
            input.history.first().filter(|message| message.role == Role::System).ok_or_else(
                || harness_core::Error::Failed("expected system instructions at the head".into()),
            )?;
        if !head.content.iter().all(|block| block.as_text().is_some()) {
            return Err(harness_core::Error::Failed("expected text system instructions".into()));
        }
        if head.text() != self.text {
            if self.upgrade_notice.is_some()
                && input.history.last().is_none_or(|message| message.role != Role::User)
            {
                return Err(harness_core::Error::Failed(
                    "expected an incoming user request".into(),
                ));
            }
            input.history[0] = Arc::new(Message::system(&self.text));
            if let Some(notice) = &self.upgrade_notice {
                let at = input.history.len() - 1;
                input.history.insert(at, Arc::new(Message::user(notice)));
            }
        }
        next.run(input).await
    }
}

#[tokio::test]
async fn explicit_context_migration_adds_skills_without_losing_history_and_survives_restart() {
    let (journal, id, history) = journaled_history().await;
    let harness = Harness::builder(journal.clone()).build();
    let skills = changed_catalog();
    let instructions = skills.instructions("new base");
    let provider = Arc::new(ScriptedProvider::new([
        Step::tool_use("new-skill", "read_skill", json!({"name": "build"})),
        Step::text("migrated"),
    ]));
    let agent = Agent::new(provider.clone(), Arc::new(Chat::new(turns())))
        .tool(Arc::new(skills.clone()))
        .layer_context(Arc::new(RefreshInstructions {
            text: instructions.clone(),
            upgrade_notice: None,
        }));
    let handle = harness.resume(id, agent).prompt("continue").execute().await.unwrap();
    handle.join().await.unwrap();
    let requests = provider.requests();
    let mut retained = history[1..].to_vec();
    retained.push(Arc::new(Message::user("continue")));
    assert_eq!(
        serde_json::to_value(&requests[0].messages[1..]).unwrap(),
        serde_json::to_value(&retained).unwrap()
    );
    for request in &requests {
        assert_eq!(request.messages[0].text(), instructions);
        assert!(request.messages[0].text().contains("Build a requested change."));
        assert_eq!(request.messages[0].text().matches("Available skills").count(), 1);
        check_tool_pairing(&request.messages).unwrap();
    }
    assert!(!wire(&requests[0]).contains(BUILD));
    assert_eq!(render_text(&results(&requests[1]).last().unwrap().content), BUILD);
    assert_eq!(
        journal
            .records()
            .iter()
            .filter(|record| matches!(*record.event, Event::ContextCheckpoint(_)))
            .count(),
        1
    );
    harness.shutdown().await;

    let restarted = Harness::builder(journal.clone()).build();
    let next_provider = Arc::new(ScriptedProvider::new([Step::text("next answer")]));
    let next_agent =
        Agent::new(next_provider.clone(), Arc::new(Chat::new(turns()))).tool(Arc::new(skills));
    let next_handle =
        restarted.resume(id, next_agent).prompt("next request").execute().await.unwrap();
    next_handle.join().await.unwrap();
    let next_requests = next_provider.requests();
    assert_eq!(next_requests[0].messages[0].text(), instructions);
    assert_eq!(
        serde_json::to_value(&next_requests[0].messages[1..history.len()]).unwrap(),
        serde_json::to_value(&history[1..]).unwrap()
    );
    assert_eq!(
        journal
            .records()
            .iter()
            .filter(|record| matches!(*record.event, Event::ContextCheckpoint(_)))
            .count(),
        1
    );
    restarted.shutdown().await;
}

#[tokio::test]
async fn explicit_catalog_revision_refreshes_loaded_bodies_once_without_cache_churn() {
    let (journal, id, history) = journaled_history().await;
    let updated_body = "FULL_REVIEW_REVISION_2: verify the new workflow.";
    let skills = catalog(false, updated_body);
    assert_eq!(skills.instructions("old base"), catalog(false, REVIEW).instructions("old base"));
    let instructions = skills.instructions("old base\n\nSkill catalog revision: 2");
    let notice = "Skill catalog revision 2 replaces earlier loaded instructions. Reload relevant skills before using them.";
    let harness = Harness::builder(journal.clone()).build();
    let provider = Arc::new(ScriptedProvider::new([
        Step::tool_use("reloaded", "read_skill", json!({"name": "review"})),
        Step::text("updated answer"),
        Step::text("next answer"),
    ]));
    let make_agent = || {
        Agent::new(provider.clone(), Arc::new(Chat::new(turns())))
            .tool(Arc::new(skills.clone()))
            .layer_context(Arc::new(RefreshInstructions {
                text: instructions.clone(),
                upgrade_notice: Some(notice.into()),
            }))
    };
    let handle = harness.resume(id, make_agent()).prompt("continue").execute().await.unwrap();
    handle.join().await.unwrap();
    let requests = provider.requests();
    let mut retained = history[1..].to_vec();
    retained.push(Arc::new(Message::user(notice)));
    retained.push(Arc::new(Message::user("continue")));
    assert_eq!(
        serde_json::to_value(&requests[0].messages[1..]).unwrap(),
        serde_json::to_value(&retained).unwrap()
    );
    assert!(wire(&requests[0]).contains(REVIEW));
    assert!(!wire(&requests[0]).contains(updated_body));
    assert_eq!(render_text(&results(&requests[1]).last().unwrap().content), updated_body);
    harness.shutdown().await;

    let restarted = Harness::builder(journal.clone()).build();
    let next_handle =
        restarted.resume(id, make_agent()).prompt("next request").execute().await.unwrap();
    next_handle.join().await.unwrap();
    for request in provider.requests() {
        assert_eq!(request.messages[0].text(), instructions);
        assert_eq!(request.messages.iter().filter(|message| message.text() == notice).count(), 1);
        check_tool_pairing(&request.messages).unwrap();
    }
    assert_eq!(
        journal
            .records()
            .iter()
            .filter(|record| matches!(*record.event, Event::ContextCheckpoint(_)))
            .count(),
        1
    );
    restarted.shutdown().await;
}

struct RolePrompt(Skills);

#[async_trait]
impl Policy for RolePrompt {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "RolePrompt".into()
    }

    async fn run(&self, session: &mut Session) -> harness_core::Result<Arc<Message>> {
        let turns = turns();
        let mut run = TurnLoop::new(&turns);
        loop {
            let mut request = session.build_request().await?;
            request
                .messages
                .insert(0, Arc::new(Message::system(self.0.instructions("policy role"))));
            let outcome = session.step(request, turns.max_tool_concurrency).await?;
            if let Action::Finish = run.next_action(session, &outcome).await? {
                return Ok(outcome.message);
            }
        }
    }
}

#[tokio::test]
async fn a_policy_owned_prompt_refreshes_on_resume_without_touching_history() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let old_skills = catalog(false, REVIEW);
    let old_provider = Arc::new(ScriptedProvider::new([
        Step::tool_use("old-read", "read_skill", json!({"name": "review"})),
        Step::text("old answer"),
    ]));
    let old_agent = Agent::new(old_provider.clone(), Arc::new(RolePrompt(old_skills.clone())))
        .tool(Arc::new(old_skills));
    let old_handle = harness.spawn(old_agent).prompt("old request").execute().await.unwrap();
    old_handle.join().await.unwrap();
    let id = old_handle.id();
    let history = old_handle.snapshot().history.clone();
    assert!(history.iter().all(|message| message.role != Role::System));
    assert!(!serde_json::to_string(&history).unwrap().contains("Available skills"));
    harness.shutdown().await;

    let restarted = Harness::builder(journal.clone()).build();
    let new_skills = changed_catalog();
    let new_provider = Arc::new(ScriptedProvider::new([
        Step::tool_use("new-read", "read_skill", json!({"name": "build"})),
        Step::text("new answer"),
    ]));
    let new_agent = Agent::new(new_provider.clone(), Arc::new(RolePrompt(new_skills.clone())))
        .tool(Arc::new(new_skills.clone()));
    let new_handle = restarted.resume(id, new_agent).prompt("new request").execute().await.unwrap();
    new_handle.join().await.unwrap();
    let requests = new_provider.requests();
    let mut retained = history.clone();
    retained.push(Arc::new(Message::user("new request")));
    assert_eq!(
        serde_json::to_value(&requests[0].messages[1..]).unwrap(),
        serde_json::to_value(&retained).unwrap()
    );
    for request in &requests {
        assert_eq!(request.messages[0].text(), new_skills.instructions("policy role"));
        assert!(!request.messages[0].text().contains("Write release notes."));
        assert_eq!(request.messages[0].text().matches("Available skills").count(), 1);
        check_tool_pairing(&request.messages).unwrap();
    }
    assert!(wire(&requests[0]).contains(REVIEW));
    assert!(!wire(&requests[0]).contains(BUILD));
    assert_eq!(render_text(&results(&requests[1]).last().unwrap().content), BUILD);
    assert!(new_handle.snapshot().history.iter().all(|message| message.role != Role::System));
    assert!(
        !journal
            .records()
            .iter()
            .any(|record| matches!(*record.event, Event::ContextCheckpoint(_)))
    );
    restarted.shutdown().await;
}

fn turns() -> Turns {
    Turns {
        on_max_tokens: OnMaxTokens::Fail,
        max_turns: None,
        on_refused: OnRefused::Fail,
        max_tool_concurrency: NonZeroUsize::new(16).unwrap(),
    }
}
