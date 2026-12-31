//! What is stored and how it is read back.

use std::sync::Arc;

use futures::StreamExt;
use futures::TryStreamExt;
use harness_core::AgentId;
use harness_core::Event;
use harness_core::Journal;
use harness_core::Lineage;
use harness_core::Message;
use harness_core::Record;
use harness_core::event::ContextCheckpoint;
use harness_journal_postgres::PostgresJournal;
use serde_json::Value;
use serde_json::json;

use crate::support::Db;
use crate::support::PATIENT;
use crate::support::events;
use crate::support::load;
use crate::support::note;
use crate::support::pool_of;
use crate::support::refusal;

fn checkpoint(agent: AgentId) -> Arc<Event> {
    Arc::new(Event::from(ContextCheckpoint {
        agent,
        version: ContextCheckpoint::VERSION,
        lineage: Lineage::root(),
        messages: vec![Arc::new(Message::user("summary"))],
        turn: 0,
        last_stop: None,
        last_usage: None,
        interrupted: false,
    }))
}

#[tokio::test]
#[ignore = "needs PostgreSQL: mise run postgres"]
async fn an_event_is_stored_as_the_text_it_serializes_to() {
    let db = Db::new().await;
    let journal = db.journal().await;
    let agent = AgentId::new();
    let nested = |levels| (0..levels).fold(json!(1), |inner, _| json!([inner]));
    let unknown = json!({
        "event": "of_another_build", "agent": agent, "z": 1.0, "a": {"\0": [null, 1e300]},
    });
    let written = [
        note(agent, "a \0 and a \\u0000, \u{2028}, \u{fffd}, 日本語 🦀"),
        note(agent, json!({"\0key": {"z": 1, "a": 2, "": 3}})),
        note(agent, json!([0.1 + 0.2, -0.0, 5e-324, f64::MAX, 1e21, 1.0, u64::MAX, i64::MIN])),
        note(agent, nested(255)),
        Arc::new(serde_json::from_value(unknown).unwrap()),
    ];
    journal.append(&written).await.unwrap();
    let sql = "SELECT array_agg(event ORDER BY seq) FROM {s}.harness_records";
    let stored: Vec<String> = db.get(sql).await;
    let expected: Vec<String> = written.iter().map(|event| event.to_json().unwrap()).collect();
    assert_eq!(stored, expected);
    let loaded = load(&journal, agent).await;
    let loaded: Vec<String> = loaded.iter().map(|r| r.event.to_json().unwrap()).collect();
    assert_eq!(loaded, expected);
    assert!(matches!(*load(&journal, agent).await[4].event, Event::Unknown(_)));
}

#[tokio::test]
#[ignore = "needs PostgreSQL: mise run postgres"]
async fn a_large_append_keeps_its_order_over_several_pages() {
    let db = Db::new().await;
    let journal = db.journal().await;
    let (a, b) = (AgentId::new(), AgentId::new());
    let written: Vec<_> =
        (0..2000).map(|number| note(if number % 3 == 0 { a } else { b }, number)).collect();
    journal.append(&written).await.unwrap();
    let of = |keep: fn(i32) -> bool| (0..2000).filter(|n| keep(*n)).collect::<Vec<_>>();
    assert_eq!(events(&journal, a).await, of(|n| n % 3 == 0));
    assert_eq!(events(&journal, b).await, of(|n| n % 3 != 0));
}

#[tokio::test]
#[ignore = "needs PostgreSQL: mise run postgres"]
async fn a_stream_holds_no_connection_and_ends_where_the_agent_was() {
    let db = Db::new().await;
    // Its one connection serves the appends while the streams wait.
    let journal = PostgresJournal::open(pool_of(db.options(), 1), &db.schema, PATIENT);
    let journal = journal.await.unwrap();
    let agent = AgentId::new();
    let numbers = |range: std::ops::Range<i32>| range.map(|n| note(agent, n)).collect::<Vec<_>>();
    journal.append(&numbers(0..100)).await.unwrap();
    journal.append(&[checkpoint(agent)]).await.unwrap();
    journal.append(&numbers(100..300)).await.unwrap();
    let mut whole = journal.load(agent);
    let mut resume = journal.load_resume(agent);
    let mut back = journal.load_back(agent, None);
    whole.next().await.unwrap().unwrap();
    back.next().await.unwrap().unwrap();
    let first = resume.next().await.unwrap().unwrap();
    assert!(matches!(*first.event, Event::ContextCheckpoint(_)));
    // No stream sees these, the checkpoint included.
    journal.append(&[checkpoint(agent)]).await.unwrap();
    journal.append(&numbers(300..400)).await.unwrap();
    let data = |record: Record| record.event.to_json().unwrap();
    let rest: Vec<String> = resume.map_ok(data).try_collect().await.unwrap();
    let expected: Vec<String> =
        numbers(100..300).iter().map(|event| event.to_json().unwrap()).collect();
    assert_eq!(rest, expected);
    assert_eq!(whole.try_collect::<Vec<_>>().await.unwrap().len(), 300);
    assert_eq!(back.try_collect::<Vec<_>>().await.unwrap().len(), 300);
    let resume: Vec<Record> = journal.load_resume(agent).try_collect().await.unwrap();
    assert_eq!(resume.len(), 101, "a new one starts at the newest checkpoint");
}

/// A read of a few of an agent's records among many, whether those of other agents were appended
/// before the agent's or after.
#[tokio::test]
#[ignore = "needs PostgreSQL: mise run postgres"]
async fn an_agent_is_read_without_the_records_around_what_is_read() {
    let db = Db::new().await;
    let pool = pool_of(db.options(), 1);
    let journal = PostgresJournal::open(pool.clone(), &db.schema, PATIENT).await.unwrap();
    let (first, last) = (AgentId::new(), AgentId::new());
    for agent in [first, AgentId::new(), last] {
        journal.append(&[checkpoint(agent)]).await.unwrap();
        journal.append(&(0..3000).map(|n| note(agent, n)).collect::<Vec<_>>()).await.unwrap();
        journal.append(&[checkpoint(agent), note(agent, 1), note(agent, 2)]).await.unwrap();
    }
    db.run("ANALYZE {s}.harness_records").await;
    let checkpoint = journal.load_resume(first).try_next().await.unwrap().unwrap().seq;
    db.close(pool).await;
    // Rows and index entries read, which a server process counts by the time it ends.
    let read = "SELECT (SELECT sum(seq_tup_read + idx_tup_fetch) FROM pg_stat_user_tables
            WHERE schemaname = '{s}')::bigint
        + (SELECT sum(idx_tup_read) FROM pg_stat_user_indexes WHERE schemaname = '{s}')::bigint";
    let reads = ["load_resume", "load_from", "load", "load_back"];
    for (what, agent) in reads.iter().flat_map(|what| [(*what, first), (*what, last)]) {
        let before: i64 = db.get(read).await;
        let pool = pool_of(db.options(), 1);
        let journal = PostgresJournal::open(pool.clone(), &db.schema, PATIENT).await.unwrap();
        let records = match what {
            "load_resume" => journal.load_resume(agent),
            "load_from" if agent == first => journal.load_from(agent, checkpoint),
            "load_from" => journal.load_from(agent, checkpoint).take(3).boxed(),
            "load" => journal.load(agent).take(3).boxed(),
            _ => journal.load_back(agent, None).take(3).boxed(),
        };
        assert_eq!(records.try_collect::<Vec<Record>>().await.unwrap().len(), 3);
        db.close(pool).await;
        let read = db.get::<i64>(read).await - before;
        // The last three records, or a page of 64.
        let most = if what == "load_resume" { 30 } else { 200 };
        let which = if agent == first { "first" } else { "last" };
        assert!(read < most, "{what} of the {which} agent read {read}");
    }
}

#[tokio::test]
#[ignore = "needs PostgreSQL: mise run postgres"]
async fn every_agent_is_listed_over_several_pages() {
    let db = Db::new().await;
    let journal = db.journal().await;
    let agents: Vec<AgentId> = (0..2500).map(|_| AgentId::new()).rev().collect();
    let written: Vec<_> = agents.iter().map(|agent| note(*agent, 1)).collect();
    journal.append(&written).await.unwrap();
    let listed: Vec<AgentId> = journal.agents().try_collect().await.unwrap();
    assert!(listed == agents, "in the order of their first records");
}

#[tokio::test]
#[ignore = "needs PostgreSQL: mise run postgres"]
async fn a_record_that_does_not_load_is_named_but_not_quoted() {
    let db = Db::new().await;
    let journal = db.journal().await;
    let agent = AgentId::new();
    journal.append(&[note(agent, 1), note(agent, 2), note(agent, 3)]).await.unwrap();
    // The error of parsing this quotes what stands in the place of a boolean.
    let damaged = json!({"event": "interrupted", "agent": agent, "note": "a secret"});
    let quotes = Event::from_json(&damaged.to_string()).unwrap_err().to_string();
    assert!(quotes.contains("a secret"), "{quotes}");
    let update = "UPDATE {s}.harness_records SET event = '...' WHERE seq =
        (SELECT min(seq) + 1 FROM {s}.harness_records) RETURNING seq";
    let seq: i64 = db.get(&update.replace("...", &damaged.to_string())).await;
    let mut records = journal.load(agent);
    records.next().await.unwrap().unwrap();
    let why = refusal(records.next().await.unwrap().map(drop));
    assert!(why.contains(&format!("record {seq} ")), "{why}");
    assert!(!why.contains("secret"), "{why}");
}

/// Core's own reason, which can quote the event, is left out.
#[tokio::test]
#[ignore = "needs PostgreSQL: mise run postgres"]
async fn an_event_core_refuses_is_named_but_not_quoted() {
    let db = Db::new().await;
    let journal = db.journal().await;
    let agent = AgentId::new();
    let deep = (0..300).fold(json!("a secret"), |inner, _| Value::Array(vec![inner]));
    let why = refusal(journal.append(&[note(agent, 1), note(agent, deep)]).await);
    assert_eq!(why, "`custom` cannot be journaled: Event::to_json refuses it");
    assert!(load(&journal, agent).await.is_empty());
}
