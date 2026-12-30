//! Reading a journal file on open: which of its bytes are acknowledged records, and which are
//! left from an append that never returned.
//!
//! An append writes its lines in one piece and syncs them before the next one starts. So a crash
//! can damage only the last append's lines, by cutting them short or by leaving a hole that reads
//! as zeros, which JSON text never contains. Damage of that shape is dropped, with the rest of
//! its append. Any other damage, and any damage a later append follows, is to acknowledged
//! records, and fails the open. A file that starts with a hole may be of another kind, so its
//! damage is dropped only if the hole is of whole pages and a record of the same append follows.

use std::collections::HashMap;
use std::fs::File;
use std::io::BufRead;
use std::io::BufReader;
use std::io::Read;
use std::io::Seek;
use std::path::Path;

use harness_core::AgentId;
use harness_core::Error;
use serde::Deserialize;

/// Where one record is: its sequence, and its bytes in the file, excluding its newline.
#[derive(Clone, Copy)]
pub(crate) struct Line {
    pub(crate) seq: u64,
    pub(crate) offset: u64,
    pub(crate) len: usize,
}

/// What a journal file holds.
pub(crate) struct Recovered {
    /// Length of the acknowledged records, from the start of the file.
    pub(crate) len: u64,
    /// Whether an unacknowledged append left bytes after them.
    pub(crate) torn: bool,
    /// Whether the last of them is whole but has no newline.
    pub(crate) unterminated: bool,
    /// `None` once the largest sequence number is taken.
    pub(crate) next_seq: Option<u64>,
    pub(crate) lines: HashMap<AgentId, Vec<Line>>,
}

/// The fields of a record the index needs, read without decoding the event.
#[derive(Deserialize)]
struct Header {
    seq: u64,
    #[serde(rename = "ts_millis")]
    _ts_millis: u64,
    /// The record's place in its append, from 1, and how many records the append has. Absent for
    /// an append of one record.
    #[serde(default = "alone")]
    batch: (u64, u64),
    event: EventHeader,
}

#[derive(Deserialize)]
struct EventHeader {
    #[serde(rename = "event")]
    _tag: String,
    agent: AgentId,
}

fn alone() -> (u64, u64) {
    (1, 1)
}

/// How every line this journal writes starts.
const START: &[u8] = b"{\"seq\":";

/// A system writes files back in pages of this size or a multiple of it, and leaves out whole ones.
const PAGE: u64 = 4096;

/// Whether `line` starts as a record does, or was cut before that shows.
fn starts_like_a_record(line: &[u8]) -> bool {
    let shown = line.len().min(START.len());
    line[..shown] == START[..shown]
}

/// The records of an append whose last record has not been read yet.
struct Batch {
    size: u64,
    last_seq: u64,
    lines: Vec<(AgentId, Line)>,
}

/// Reads the journal in `file`, from its start. `path` names it in errors.
pub(crate) fn recover(file: &File, path: &Path) -> Result<Recovered, Error> {
    let mut found = Recovered {
        len: 0,
        torn: false,
        unterminated: false,
        next_seq: Some(0),
        lines: HashMap::new(),
    };
    let mut reader = BufReader::with_capacity(1 << 16, file);
    // Checked before reading a line, which in a file of another kind can be the whole file.
    let first = reader.fill_buf()?.first().copied();
    let starts_with_hole = match first {
        None => return Ok(found),
        Some(0) => match leading_zeros(&mut reader)? {
            None => {
                found.torn = true;
                return Ok(found);
            }
            Some(zeros) => {
                reader.rewind()?;
                zeros.is_multiple_of(PAGE)
            }
        },
        Some(_) => false,
    };
    if !starts_with_hole && first != Some(b'{') {
        return Err(Error::Journal(format!(
            "{}: not a journal: line 1 is not a record",
            path.display()
        )));
    }
    // Whether a record shows that the file is a journal.
    let mut is_journal = !starts_with_hole;

    let mut batch: Option<Batch> = None;
    let mut offset = 0;
    let mut line_no = 0_u64;
    let mut buf = Vec::new();
    loop {
        buf.clear();
        let read = reader.read_until(b'\n', &mut buf)?;
        if read == 0 {
            break;
        }
        line_no += 1;
        let corrupt =
            |why: String| Error::Journal(format!("{}: line {line_no}: {why}", path.display()));
        let ended = buf.last() == Some(&b'\n');
        let body = if ended { &buf[..read - 1] } else { &buf[..] };
        let header = match serde_json::from_slice::<Header>(body) {
            Ok(header) => header,
            Err(e) => {
                let cut = !ended && e.is_eof() && starts_like_a_record(body);
                let hole = body.contains(&0)
                    && (line_no > 1 || starts_with_hole || starts_like_a_record(body));
                if cut || hole {
                    found.torn = true;
                    continue;
                }
                return Err(corrupt(format!("not a record: {e}")));
            }
        };
        let (Header { seq, event, .. }, (place, size)) = (&header, header.batch);
        if place == 0 || place > size {
            return Err(corrupt(format!("record {place} of an append of {size}")));
        }
        if found.torn {
            let first = seq.checked_sub(place - 1);
            if place > 1 && first.is_some() && first == found.next_seq {
                is_journal = true;
                continue;
            }
            return Err(corrupt("a later append follows damaged records".into()));
        }
        let expected = match &batch {
            None => 1,
            Some(batch) if batch.size == size => batch.lines.len() as u64 + 1,
            Some(batch) => {
                return Err(corrupt(format!(
                    "record {place} of an append of {size} inside an append of {}",
                    batch.size
                )));
            }
        };
        if place != expected {
            return Err(corrupt(format!(
                "record {place} of an append of {size}, where record {expected} belongs"
            )));
        }
        let in_order = match &batch {
            None => found.next_seq.is_some_and(|next| *seq >= next),
            Some(batch) => batch.last_seq.checked_add(1) == Some(*seq),
        };
        if !in_order {
            return Err(corrupt(format!("sequence number {seq} is out of order")));
        }
        let pending = batch.get_or_insert_with(|| Batch { size, last_seq: 0, lines: Vec::new() });
        pending.last_seq = *seq;
        pending.lines.push((event.agent, Line { seq: *seq, offset, len: body.len() }));
        offset += read as u64;
        if place == size {
            for (agent, line) in batch.take().into_iter().flat_map(|batch| batch.lines) {
                found.lines.entry(agent).or_default().push(line);
            }
            found.next_seq = seq.checked_add(1);
            found.len = offset;
            found.unterminated = !ended;
        }
    }
    if !is_journal {
        return Err(Error::Journal(format!(
            "{}: no line is a record: either this is not a journal, or a crash damaged its first \
             append and it holds no acknowledged record; if so, delete it",
            path.display()
        )));
    }
    found.torn |= batch.is_some();
    Ok(found)
}

/// How many zeros come before the first other byte; `None` if there is no other byte.
fn leading_zeros(reader: &mut impl Read) -> std::io::Result<Option<u64>> {
    let mut chunk = vec![0; 1 << 16];
    let mut zeros = 0;
    loop {
        let read = reader.read(&mut chunk)?;
        if read == 0 {
            return Ok(None);
        }
        match chunk[..read].iter().position(|byte| *byte != 0) {
            Some(before) => return Ok(Some(zeros + before as u64)),
            None => zeros += read as u64,
        }
    }
}
