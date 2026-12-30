//! What a power loss leaves of a journal's files, worked out from the system calls it made.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::io::Write as _;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use futures::TryStreamExt;
use harness_core::AgentId;
use harness_core::Event;
use harness_core::Journal;
use harness_core::Record;
use harness_core::event::Custom;
use serde_json::Value;
use serde_json::json;

/// Names, to the process under `strace`, the directory to work in.
const DIR: &str = "HARNESS_POWER_LOSS_DIR";
/// The file the process logs to, in that directory.
const LOG: &str = "log";
const APPENDS: usize = 40;
/// The system calls that change what a disk holds. A `?` allows for one the platform lacks.
const CALLS: &str = "openat,?mkdir,mkdirat,?unlink,unlinkat,?rename,?renameat,renameat2,write,\
                     pwrite64,writev,pwritev,ftruncate,fallocate,fsync,fdatasync";
/// A disk stores a page of a file whole or not at all.
const PAGE: usize = 4096;

/// Checks that a power loss at any moment takes nothing a journal has acknowledged, keeps any other
/// append whole or not at all, and leaves files the journal opens and appends to again.
///
/// Call it from an ignored test and give that test's name. The test's process is run again under
/// `strace`, which must be installed; it appends to a journal, closing and opening it now and then,
/// while some syncs fail. After each system call that changed a file, this makes the files a power
/// loss could have left then, and opens them. What was not synced may be missing in part: any page
/// of a write, any change of a length, and the latest names in a directory. `open` opens the
/// journal kept in a directory, always at the same path in it.
///
/// Panics saying what a power loss did. It also panics if it finds nothing wrong once all syncs of
/// one file or directory are ignored, since it could then not have found one missing. That leaves
/// out a file removed before the first append, when nothing is acknowledged yet.
pub async fn check_power_loss<J: Journal, F>(test: &str, open: impl Fn(PathBuf) -> F)
where
    F: Future<Output = harness_core::Result<J>>,
{
    if let Some(dir) = std::env::var_os(DIR) {
        return append_and_log(Path::new(&dir), &open).await;
    }
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().canonicalize().unwrap();
    let (trace, disk) = (dir.join("trace"), dir.join("disk"));
    std::fs::create_dir(&disk).unwrap();
    let ran = Command::new("strace")
        .args(["-f", "-y", "-xx", "-s", "99999999", "-o"])
        .arg(&trace)
        .args(["-e", &format!("trace={CALLS}")])
        .args(["-e", "inject=fsync,fdatasync:error=EIO:when=7+5"])
        .arg(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", test])
        .env(DIR, &disk)
        .output()
        .expect("strace runs");
    assert!(ran.status.success(), "{}", String::from_utf8_lossy(&ran.stdout));
    let steps = steps(&std::fs::read_to_string(&trace).unwrap(), &disk);

    let state = dir.join("state");
    if let Some(problem) = first_problem(&steps, None, &state, &open).await {
        panic!("{problem}");
    }
    let mut synced: Vec<&Path> = steps.iter().filter_map(Step::synced).collect();
    synced.sort();
    synced.dedup();
    let mut at_first_append = Disk::default();
    let before = steps.iter().take_while(|step| !matches!(step, Step::Told(..)));
    before.for_each(|step| at_first_append.apply(step));
    synced.retain(|path| *path == Path::new("") || at_first_append.names.contains_key(*path));
    for path in synced {
        let problem = first_problem(&steps, Some(path), &state, &open).await;
        println!("without the syncs of {path:?}: {problem:?}");
        assert!(problem.is_some(), "nothing goes wrong without the syncs of {path:?}");
    }
}

/// The data of append `n`: a few events of very different sizes.
fn data(n: usize) -> Vec<Value> {
    let event =
        |i| json!({"append": n, "event": i, "pad": "x".repeat([9, 5000, 30_000][(n + i) % 3])});
    (0..=n % 4).map(event).collect()
}

async fn append(journal: &impl Journal, n: usize) -> harness_core::Result<()> {
    let agent = agent();
    let event = |data| Custom { agent, kind: "note".into(), data, durable: true };
    let events: Vec<_> = data(n).into_iter().map(|d| Arc::new(Event::from(event(d)))).collect();
    journal.append(&events).await
}

fn agent() -> AgentId {
    "00000000-0000-4000-8000-000000000001".parse().unwrap()
}

/// Appends to the journal in `dir`, and writes what it was told of each append to a log beside the
/// journal's files.
async fn append_and_log<J: Journal, F>(dir: &Path, open: &impl Fn(PathBuf) -> F)
where
    F: Future<Output = harness_core::Result<J>>,
{
    // One write each, as one system call each.
    let mut log = std::fs::File::create(dir.join(LOG)).unwrap();
    let mut journal = None;
    for n in 1..=APPENDS {
        let open_journal = match journal.take() {
            Some(journal) => journal,
            None => reopen(dir, open).await.unwrap(),
        };
        log.write_all(format!("begin {n}").as_bytes()).unwrap();
        let told = match append(&open_journal, n).await {
            Ok(()) => "kept",
            Err(e) if e.to_string().contains("may find its events") => "unsure",
            Err(_) => "not kept",
        };
        log.write_all(format!("{told} {n}").as_bytes()).unwrap();
        // Opening again settles an append it is unsure of either way, so that waits for the next.
        journal = (n % 10 != 0 || told == "unsure").then_some(open_journal);
    }
}

/// Opens the journal in `dir`, once an earlier one there has let go of it.
async fn reopen<J: Journal, F>(dir: &Path, open: &impl Fn(PathBuf) -> F) -> harness_core::Result<J>
where
    F: Future<Output = harness_core::Result<J>>,
{
    for _ in 0..100 {
        if let Ok(journal) = open(dir.into()).await {
            return Ok(journal);
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    open(dir.into()).await
}

/// Something the traced process did, to a path relative to the journal's directory.
enum Step {
    /// Made a file, unless there is one, or a directory.
    Made(PathBuf, Node),
    Unlinked(PathBuf),
    Changed(PathBuf, Change),
    Synced(PathBuf),
    /// Wrote to its log how append `.1` went.
    Told(String, usize),
}

impl Step {
    fn synced(&self) -> Option<&Path> {
        match self {
            Step::Synced(path) => Some(path),
            _ => None,
        }
    }
}

#[derive(Clone)]
enum Change {
    Write { at: usize, bytes: Vec<u8> },
    Truncate(usize),
}

/// The steps in `trace`, the output of `strace`, that were done under `disk`.
fn steps(trace: &str, disk: &Path) -> Vec<Step> {
    let mut unfinished = HashMap::new();
    let mut steps = Vec::new();
    for line in trace.lines() {
        let (thread, call) = line.split_once(' ').unwrap();
        let mut call = call.trim_start().to_string();
        if let Some(start) = call.strip_suffix(" <unfinished ...>") {
            unfinished.insert(thread, start.to_string());
            continue;
        }
        if call.starts_with("<... ") {
            let start = unfinished.remove(thread).unwrap();
            call = start + call.split_once(" resumed>").unwrap().1;
        }
        steps.extend(step(&call, disk));
    }
    steps
}

/// The step that `call` made, if it succeeded and changed something under `disk`. Its strings and
/// the paths of its file descriptors are in hexadecimal.
fn step(call: &str, disk: &Path) -> Option<Step> {
    let (call, result) = call.rsplit_once(" = ")?;
    let (name, args) = call.trim_end().strip_suffix(')')?.split_once('(')?;
    if result.starts_with('-') {
        return None;
    }
    let decoded = |hex: &str| -> Vec<u8> {
        hex.split("\\x").filter_map(|byte| u8::from_str_radix(byte, 16).ok()).collect()
    };
    let quoted = || decoded(args.split('"').nth(1).unwrap());
    let number = || args.rsplit(", ").next().unwrap().parse::<usize>().unwrap();
    let by_path = matches!(name, "openat" | "mkdir" | "mkdirat" | "unlink" | "unlinkat");
    let path = match by_path {
        true => quoted(),
        false => decoded(args.split(['<', '>']).nth(1)?),
    };
    let path = PathBuf::from(String::from_utf8(path).ok()?).strip_prefix(disk).ok()?.to_owned();
    // SQLite's shared memory is made anew by whoever opens the database first.
    if path.to_string_lossy().ends_with("-shm") {
        return None;
    }
    Some(match name {
        "write" if path == Path::new(LOG) => {
            let line = String::from_utf8(quoted()).unwrap();
            let (told, n) = line.rsplit_once(' ').unwrap();
            Step::Told(told.into(), n.parse().unwrap())
        }
        "openat" if !args.contains("O_CREAT") || path == Path::new(LOG) => return None,
        "openat" => Step::Made(path, Node::File(0)),
        "mkdir" | "mkdirat" => Step::Made(path, Node::Dir),
        "unlink" | "unlinkat" => Step::Unlinked(path),
        "pwrite64" => {
            let mut bytes = quoted();
            bytes.truncate(result.parse().unwrap());
            Step::Changed(path, Change::Write { at: number(), bytes })
        }
        "ftruncate" => Step::Changed(path, Change::Truncate(number())),
        "fsync" | "fdatasync" => Step::Synced(path),
        _ => panic!("cannot replay {name} of {path:?}"),
    })
}

#[derive(Clone, Copy)]
enum Node {
    Dir,
    /// An index into [`Disk::files`].
    File(usize),
}

type Names = BTreeMap<PathBuf, Node>;

/// Files and directories as the process sees them, and as the disk has them.
#[derive(Default)]
struct Disk {
    files: Vec<File>,
    names: Names,
    stored_names: Names,
    /// Names made or, if `None`, removed since their directory was synced.
    pending_names: Vec<(PathBuf, Option<Node>)>,
}

#[derive(Default)]
struct File {
    stored: Vec<u8>,
    /// The changes since the last sync.
    pending: Vec<Change>,
}

impl Disk {
    fn apply(&mut self, step: &Step) {
        match step {
            Step::Made(path, _) if self.names.contains_key(path) => {}
            Step::Made(path, node) => {
                let node = match node {
                    Node::Dir => Node::Dir,
                    Node::File(_) => {
                        self.files.push(File::default());
                        Node::File(self.files.len() - 1)
                    }
                };
                self.names.insert(path.clone(), node);
                self.pending_names.push((path.clone(), Some(node)));
            }
            Step::Unlinked(path) => {
                self.names.remove(path);
                self.pending_names.push((path.clone(), None));
            }
            Step::Changed(path, change) => {
                if let Some(Node::File(file)) = self.names.get(path) {
                    self.files[*file].pending.push(change.clone());
                }
            }
            Step::Synced(path) => {
                if let Some(Node::File(file)) = self.names.get(path) {
                    let file = &mut self.files[*file];
                    file.stored = file.after_power_loss(|_| true);
                    file.pending.clear();
                    return;
                }
                let here = |(name, _): &mut (PathBuf, _)| name.parent() == Some(path);
                for (name, node) in self.pending_names.extract_if(.., here) {
                    set(&mut self.stored_names, name, node);
                }
            }
            Step::Told(..) => {}
        }
    }

    /// Make in `dir` what a power loss could leave now.
    fn lose_power(&self, dir: &Path, random: &mut Random) {
        let mut names = self.stored_names.clone();
        let kept = random.below(self.pending_names.len() + 1);
        for (name, node) in &self.pending_names[..kept] {
            set(&mut names, name.clone(), *node);
        }
        let _ = std::fs::remove_dir_all(dir);
        std::fs::create_dir(dir).unwrap();
        // How many of 4 pages are kept: none and all are the likeliest to find something.
        let pages = [0, 0, 1, 2, 3, 4, 4][random.below(7)];
        for (name, node) in names {
            let path = dir.join(name);
            // A name is lost with the directory it is in.
            if path.parent().unwrap().exists() {
                match node {
                    Node::Dir => std::fs::create_dir(path).unwrap(),
                    Node::File(file) => {
                        let bytes = self.files[file].after_power_loss(|change| match change {
                            Change::Write { .. } => random.below(4) < pages,
                            Change::Truncate(_) => random.below(2) == 0,
                        });
                        std::fs::write(path, bytes).unwrap();
                    }
                }
            }
        }
    }
}

fn set(names: &mut Names, name: PathBuf, node: Option<Node>) {
    match node {
        Some(node) => names.insert(name, node),
        None => names.remove(&name),
    };
}

impl File {
    /// The content after a power loss, where `kept` says of each page written and each truncation
    /// since the last sync whether it was stored.
    fn after_power_loss(&self, mut kept: impl FnMut(&Change) -> bool) -> Vec<u8> {
        let mut content = self.stored.clone();
        for change in &self.pending {
            match change {
                Change::Truncate(len) if kept(change) => content.resize(*len, 0),
                Change::Truncate(_) => {}
                Change::Write { at, bytes } => {
                    let mut done = 0;
                    while done < bytes.len() {
                        let start = at + done;
                        let page = (PAGE - start % PAGE).min(bytes.len() - done);
                        if kept(change) {
                            content.resize(content.len().max(start + page), 0);
                            content[start..start + page].copy_from_slice(&bytes[done..done + page]);
                        }
                        done += page;
                    }
                }
            }
        }
        content
    }
}

/// Loses power after each of `steps`, and returns the first thing wrong with what is left, found in
/// the directory `state`. The syncs of the path `ignored` do nothing.
async fn first_problem<J: Journal, F>(
    steps: &[Step],
    ignored: Option<&Path>,
    state: &Path,
    open: &impl Fn(PathBuf) -> F,
) -> Option<String>
where
    F: Future<Output = harness_core::Result<J>>,
{
    let (mut disk, mut random) = (Disk::default(), Random(0x9e37_79b9_7f4a_7c15));
    let (mut kept, mut maybe) = (Vec::new(), Vec::new());
    for (at, step) in steps.iter().enumerate() {
        if step.synced().is_none_or(|path| Some(path) != ignored) {
            disk.apply(step);
        }
        if let Step::Told(told, n) = step {
            match &**told {
                "begin" => maybe.push(*n),
                "unsure" => {}
                "not kept" => maybe.retain(|m| m != n),
                _ => {
                    maybe.clear();
                    kept.push(*n);
                }
            }
        }
        disk.lose_power(state, &mut random);
        if let Err(problem) = check(state, &kept, &maybe, open).await {
            return Some(format!(
                "a power loss after step {at} of {}, with {} appends acknowledged: {problem}",
                steps.len(),
                kept.len()
            ));
        }
    }
    None
}

/// Checks that the journal in `dir` holds the appends `kept`, and besides them nothing but the
/// whole of one of `maybe`, and that what is appended to it now is there too.
async fn check<J: Journal, F>(
    dir: &Path,
    kept: &[usize],
    maybe: &[usize],
    open: &impl Fn(PathBuf) -> F,
) -> Result<(), String>
where
    F: Future<Output = harness_core::Result<J>>,
{
    let journal = match reopen(dir, open).await {
        Ok(journal) => journal,
        // The file may be one that nothing shows to be a journal.
        Err(_) if kept.is_empty() => return Ok(()),
        Err(e) => return Err(format!("the journal does not open: {e}")),
    };
    let acknowledged: Vec<Value> = kept.iter().flat_map(|n| data(*n)).collect();
    let mut expected = load(&journal).await?;
    let more = expected.strip_prefix(&*acknowledged);
    if !more.is_some_and(|more| more.is_empty() || maybe.iter().any(|n| data(*n) == more)) {
        return Err(format!("{} records are left, of {}", expected.len(), acknowledged.len()));
    }
    append(&journal, APPENDS + 1).await.map_err(|e| format!("a new append fails: {e}"))?;
    expected.extend(data(APPENDS + 1));
    drop(journal);
    let journal = reopen(dir, open).await.map_err(|e| format!("it does not open again: {e}"))?;
    match load(&journal).await? == expected {
        true => Ok(()),
        false => Err("a new append changed what was there".into()),
    }
}

async fn load(journal: &impl Journal) -> Result<Vec<Value>, String> {
    let records: harness_core::Result<Vec<Record>> = journal.load(agent()).try_collect().await;
    let records = records.map_err(|e| format!("a record does not load: {e}"))?;
    let data = |record: Record| match &*record.event {
        Event::Custom(custom) => custom.data.clone(),
        other => json!(format!("{other:?}")),
    };
    Ok(records.into_iter().map(data).collect())
}

/// A deterministic xorshift generator, so a failure repeats.
struct Random(u64);

impl Random {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }
}
