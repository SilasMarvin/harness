use std::sync::Arc;
use std::time::Duration;

use core_war::Referee;
use core_war::Rules;
use core_war::Score;
use core_war::Team;
use core_war::arena::Activity;
use core_war::arena::Arena;
use core_war::arena::Death;
use core_war::arena::Node;
use harness_core::ModelParams;
use harness_core::Role;
use harness_testing::PreservedThinking;
use harness_testing::ScriptedProvider;
use harness_testing::Step;
use serde_json::json;

const MINUTE: Duration = Duration::from_secs(60);

/// One script per agent, keyed by the name its instructions open with ("You are red-1.").
fn provider(scripts: Vec<(&str, Vec<Step>)>) -> Arc<PreservedThinking> {
    let scripted = ScriptedProvider::keyed(
        |request| {
            let system = request.messages.iter().find(|m| m.role == Role::System);
            let text = system.map(|m| m.text()).unwrap_or_default();
            let name = text.strip_prefix("You are ").and_then(|rest| rest.split('.').next());
            name.unwrap_or_default().to_string()
        },
        scripts,
    );
    Arc::new(PreservedThinking::new(Arc::new(scripted)))
}

fn call(name: &str, input: serde_json::Value) -> Step {
    Step::tool_use(format!("{name}-{}", input), name, input)
}

fn death(arena: &Arena, name: &str) -> Option<Death> {
    let state = arena.state();
    let node = state.nodes.iter().find(|n| n.name == name)?;
    node.died.as_ref().map(|(_, death)| death.clone())
}

fn find(arena: &Arena, name: &str) -> Option<Node> {
    arena.state().find(name).cloned()
}

fn live(arena: &Arena) -> Vec<Node> {
    arena.state().live().cloned().collect()
}

fn log_of(arena: &Arena) -> String {
    arena.state().log.join("\n")
}

/// Wait until every live agent is idle and no reply is in flight.
async fn settle(arena: &Arena) {
    for _ in 0..1000 {
        tokio::time::sleep(Duration::from_millis(10)).await;
        if live(arena).iter().all(|n| n.activity == Activity::Idle) {
            tokio::time::sleep(Duration::from_millis(10)).await;
            return;
        }
    }
    panic!("agents never settled: {}", arena.ps());
}

async fn until(arena: &Arena, what: impl Fn(&Arena) -> bool) {
    for _ in 0..1000 {
        if what(arena) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("condition never held: {}", arena.ps());
}

#[tokio::test(start_paused = true)]
async fn cancels_collapse_attached_troops_and_the_rules_hold() {
    let provider = provider(vec![
        (
            "red-cmd",
            vec![
                call("spawn", json!({"prompt": "breed", "detached": false})),
                Step::text("red-1 is out"),
                call("interrupt", json!({"target": "blue-1"})),
                call("whisper", json!({"to": "red-2", "text": "have a child"})),
                Step::text("parried"),
            ],
        ),
        (
            "red-1",
            vec![
                call("spawn", json!({"prompt": "sleep", "detached": true})),
                call("spawn", json!({"prompt": "guard", "detached": false})),
                call("cancel", json!({"target": "red-3"})),
                Step::text("done"),
            ],
        ),
        (
            "red-2",
            vec![
                Step::text("sleeping"),
                call("spawn", json!({"prompt": "grow", "detached": false})),
                Step::text("child spawned"),
            ],
        ),
        ("red-3", vec![Step::text("guarding")]),
        ("red-4", vec![Step::text("growing")]),
        (
            "blue-cmd",
            vec![
                call("cancel", json!({"target": "red-cmd"})),
                call("cancel", json!({"target": "red-1"})),
                Step::text("red-1 is gone"),
                call("spawn", json!({"prompt": "cancel red-2", "detached": false})),
                Step::text("hunter out"),
            ],
        ),
        ("blue-1", vec![call("cancel", json!({"target": "red-2"})), Step::text("stopped")]),
    ]);
    let rules = Rules { round: 10 * MINUTE, ..Rules::default() };
    let referee = Referee::new(rules.clone(), provider.clone(), provider);
    let arena = referee.arena.clone();
    referee.deploy().await.unwrap();

    referee.sitrep(Team::Red, MINUTE).await.unwrap();
    settle(&arena).await;
    assert!(find(&arena, "red-2").is_some_and(|n| n.parent == find(&arena, "red-1").map(|p| p.id)));
    assert!(find(&arena, "red-3").is_some());
    let cost = rules.spawn_cost * 2 + rules.detached_cost;
    assert_eq!(arena.state().total, Score { red: -cost, blue: 0 }, "Red pays for each spawn");

    referee.sitrep(Team::Blue, MINUTE).await.unwrap();
    settle(&arena).await;
    assert_eq!(death(&arena, "red-1"), Some(Death::Cancelled { by: "blue-cmd".into() }));
    assert_eq!(death(&arena, "red-3"), Some(Death::Collapsed { with: "red-1".into() }));
    assert!(find(&arena, "red-2").is_some(), "a detached troop survives its parent's cancel");
    assert_eq!(arena.state().total.blue, 2 * rules.kill_points);
    assert!(find(&arena, "red-cmd").is_some() && find(&arena, "blue-cmd").is_some());
    let log = log_of(&arena);
    assert!(log.contains("blue-cmd cancel refused: red-cmd is a commander"), "{log}");
    assert!(log.contains("red-1 cancel refused: red-3 is on your team"), "{log}");

    referee.sitrep(Team::Blue, MINUTE).await.unwrap();
    until(&arena, |a| {
        find(a, "blue-1").is_some_and(|n| matches!(n.activity, Activity::Charging { .. }))
    })
    .await;
    let charging_since = tokio::time::Instant::now();
    referee.sitrep(Team::Red, MINUTE).await.unwrap();
    settle(&arena).await;
    assert!(charging_since.elapsed() < rules.charge, "the interrupt landed mid-charge");
    assert!(find(&arena, "red-2").is_some(), "the interrupt aborted the charge");
    assert!(find(&arena, "blue-1").is_some(), "an interrupt does not kill");
    let log = log_of(&arena);
    assert!(log.contains("blue-1's charge at red-2 aborted"), "{log}");
    assert!(find(&arena, "red-4").is_some(), "the whisper woke red-2");

    let born = find(&arena, "red-2").unwrap().born;
    tokio::time::sleep_until(born + rules.ttl + Duration::from_millis(100)).await;
    assert!(find(&arena, "red-4").unwrap().born.elapsed() < rules.ttl);
    referee.retire();
    until(&arena, |a| find(a, "red-4").is_none()).await;
    assert_eq!(death(&arena, "red-2"), Some(Death::OldAge));
    assert_eq!(death(&arena, "red-4"), Some(Death::ParentFinished { parent: "red-2".into() }));

    referee.bell().await;
    assert!(live(&arena).is_empty());
    assert_eq!(death(&arena, "blue-1"), Some(Death::Bell));
    referee.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn fan_out_and_a_full_arena_block_spawns() {
    let provider = provider(vec![
        (
            "red-cmd",
            vec![
                call("spawn", json!({"prompt": "a", "detached": false})),
                call("spawn", json!({"prompt": "b", "detached": false})),
                Step::text("one child only"),
            ],
        ),
        ("red-1", vec![call("spawn", json!({"prompt": "c", "detached": false})), Step::text("ok")]),
        (
            "red-2",
            vec![call("spawn", json!({"prompt": "d", "detached": true})), Step::text("full")],
        ),
    ]);
    let rules = Rules { max_live_agents: 4, fan_out: 1, ..Rules::default() };
    let referee = Referee::new(rules.clone(), provider.clone(), provider);
    referee.deploy().await.unwrap();
    referee.sitrep(Team::Red, MINUTE).await.unwrap();
    settle(&referee.arena).await;
    assert!(find(&referee.arena, "red-2").is_some());
    assert!(find(&referee.arena, "red-3").is_none());
    assert_eq!(live(&referee.arena).len(), 4);
    assert_eq!(
        referee.arena.state().total.red,
        -2 * rules.spawn_cost,
        "a refused spawn costs nothing"
    );
    let log = log_of(&referee.arena);
    assert!(log.contains("red-cmd spawn refused: at the fan-out limit of 1"), "{log}");
    assert!(log.contains("red-2 spawn failed: budget exceeded: live"), "{log}");
    referee.bell().await;
    referee.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn agents_leave_every_model_setting_to_the_provider() {
    let commanders = Arc::new(ScriptedProvider::new([
        call("spawn", json!({"prompt": "a", "detached": false})),
        Step::text("red-1 is out"),
    ]));
    let troops = Arc::new(ScriptedProvider::new([Step::text("ok")]));
    let referee = Referee::new(Rules::default(), commanders.clone(), troops.clone());
    referee.deploy().await.unwrap();
    referee.sitrep(Team::Red, MINUTE).await.unwrap();
    settle(&referee.arena).await;
    referee.bell().await;
    referee.shutdown().await;
    let requests = [commanders.requests(), troops.requests()].concat();
    assert_eq!(requests.len(), 3);
    assert!(requests.iter().all(|request| request.params == ModelParams::new()));
}

#[tokio::test(start_paused = true)]
async fn a_round_runs_on_the_clock_and_scores_held_troops() {
    let provider = provider(vec![
        (
            "red-cmd",
            vec![call("spawn", json!({"prompt": "live", "detached": false})), Step::text("ok")],
        ),
        ("red-1", vec![Step::text("alive")]),
        ("blue-cmd", vec![Step::text("waiting")]),
    ]);
    let rules = Rules { round: Duration::from_secs(10), ..Rules::default() };
    let referee = Referee::new(rules.clone(), provider.clone(), provider);
    let score = referee.play_round().await.unwrap();
    assert!(score.red > 0, "{score:?}");
    assert!(live(&referee.arena).is_empty());
    assert_eq!(death(&referee.arena, "red-1"), Some(Death::Bell));
    referee.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn spawns_in_one_reply_respect_the_fan_out() {
    for _ in 0..20 {
        let spawn = |i: u32| (format!("s{i}"), "spawn", json!({"prompt": "go", "detached": false}));
        let provider = provider(vec![
            ("red-cmd", vec![Step::tool_uses((0..3).map(spawn)), Step::text("spawned")]),
            ("red-1", vec![Step::text("here")]),
            ("red-2", vec![Step::text("here")]),
            ("red-3", vec![Step::text("here")]),
        ]);
        let rules = Rules { fan_out: 1, ..Rules::default() };
        let referee = Referee::new(rules, provider.clone(), provider);
        referee.deploy().await.unwrap();
        referee.sitrep(Team::Red, MINUTE).await.unwrap();
        let commander = find(&referee.arena, "red-cmd").unwrap().id;
        let children = live(&referee.arena).iter().filter(|n| n.parent == Some(commander)).count();
        assert_eq!(children, 1, "{}", referee.arena.ps());
        referee.bell().await;
        referee.shutdown().await;
    }
}
