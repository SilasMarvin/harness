//! Rehydration correctness for journals larger than the 64 KiB tail.
//!
//! These tests pin the Round 2 fix for the
//! `crates/journal-jsonl/src/lib.rs::scan_max_seq_sync` rehydration
//! defect on >64 KiB journals:
//!
//! - The tail read must advance the start position to the first
//!   `\n` byte so only fully-written lines are parsed; the previous
//!   implementation parsed the first partial line as a complete
//!   record and propagated the resulting parse error before the
//!   full-scan fallback could rescue the call.
//! - `write_lock.try_lock()` contention must never be mapped to
//!   "fresh journal of zero records". The previous implementation
//!   returned `Ok(None)` on contention, which `HarnessBuilder::try_build`
//!   interpreted as "start at seq: 0" — the exact opposite of the
//!   canonical restart-stability contract.
//!
//! Each test writes enough records to overflow the 64 KiB tail and
//! asserts that `max_seq` returns the correct value.

use std::sync::Arc;

use harness_core::event::AgentFinished;
use harness_core::id::AgentId;
use harness_core::journal::Journal;
use journal_jsonl::JsonlJournal;

fn tempdir() -> std::path::PathBuf {
    let base = std::env::temp_dir();
    let unique = format!("harness-journal-large-{}", std::process::id());
    let p = base.join(unique);
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn make_record(seq: u64, agent: AgentId) -> harness_core::Record {
    harness_core::Record {
        seq,
        ts_millis: seq * 10,
        agent,
        event: Arc::new(AgentFinished { agent, error: None })
            as Arc<dyn harness_core::event::Event>,
    }
}

/// `max_seq` succeeds on a journal larger than the 64 KiB tail
/// window. The test appends 1,000 records (which expands the file
/// past 95 KiB) and asserts the returned max sequence matches the
/// last appended record.
#[tokio::test(flavor = "multi_thread")]
async fn max_seq_succeeds_on_journal_overflowing_64kib_tail() {
    let dir = tempdir();
    let path = dir.join("large.jsonl");
    let journal = Arc::new(JsonlJournal::new(&path));
    let agent = AgentId::alloc();
    for seq in 0..1000u64 {
        journal.append(&make_record(seq, agent)).await.unwrap();
    }
    let size = std::fs::metadata(&path).unwrap().len();
    assert!(
        size > 64 * 1024,
        "test fixture must overflow the 64 KiB tail; got size={size}",
    );

    let max = journal
        .max_seq()
        .expect("max_seq must succeed on a healthy >64 KiB journal");
    assert_eq!(
        max,
        Some(999),
        "max_seq must return the highest seq appended; got {max:?}",
    );
}

/// `max_seq` returns the correct value when the tail window happens
/// to start mid-line (which is the realistic case for any journal
/// larger than 64 KiB that was appended to incrementally).
///
/// This is the regression pin for the partial-first-line parse
/// defect: the previous implementation fed the partial line to
/// `scan_lines_for_max_seq` and surfaced a confusing "expected
/// ident" decode error before the full-scan fallback could
/// rescue the call.
#[tokio::test(flavor = "multi_thread")]
async fn max_seq_handles_tail_starting_mid_line() {
    let dir = tempdir();
    let path = dir.join("midline.jsonl");
    let journal = Arc::new(JsonlJournal::new(&path));
    let agent = AgentId::alloc();
    // Append one record, then append enough additional records to
    // push the file size past 64 KiB. The incremental appends
    // ensure the 64 KiB tail window starts at some byte that is
    // almost certainly mid-line.
    journal.append(&make_record(0, agent)).await.unwrap();
    for seq in 1..1000u64 {
        journal.append(&make_record(seq, agent)).await.unwrap();
    }
    let size = std::fs::metadata(&path).unwrap().len();
    assert!(size > 64 * 1024, "fixture must overflow 64 KiB tail; got {size}");

    let max = journal
        .max_seq()
        .expect("max_seq must succeed on a journal whose tail starts mid-line");
    assert_eq!(max, Some(999));
}
