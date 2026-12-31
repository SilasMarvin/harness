//! Runs functions in forked processes.
//!
//! Libraries keep state for the whole process, such as the counter that seeds tokio's random
//! generators. A run in a process that has made no other run finds all of it as it was at the
//! start, so it depends on its plan alone. A run that hangs or aborts takes only its own process
//! with it.

use std::fs::File;
use std::io::Read;
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::fd::FromRawFd;
use std::time::Duration;
use std::time::Instant;

use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::sched::panic_message;

/// Why a process returned nothing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Died {
    /// It was still running when its time was up.
    Hung,
    /// It ended without an answer, with this wait status.
    Ended(i32),
}

struct Child {
    pid: libc::pid_t,
    output: File,
}

/// Forks a child that writes to the other end of [`Child::output`] and exits.
///
/// The calling process must have no other thread: a lock one held would stay locked in the child.
fn fork(work: impl FnOnce(&mut File)) -> Child {
    let threads = std::fs::read_dir("/proc/self/task").expect("Linux").count();
    assert_eq!(threads, 1, "a process with several threads cannot be forked");
    let mut ends = [0; 2];
    // SAFETY: `ends` has room for the two descriptors, which are owned from here on.
    let (output, mut input) = unsafe {
        assert_eq!(libc::pipe2(ends.as_mut_ptr(), libc::O_CLOEXEC), 0, "a pipe");
        (File::from_raw_fd(ends[0]), File::from_raw_fd(ends[1]))
    };
    // SAFETY: the process has one thread, so the child's memory is in a consistent state.
    match unsafe { libc::fork() } {
        0 => {
            drop(output);
            // SAFETY: the call changes only when this process is killed.
            unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) };
            let work = std::panic::AssertUnwindSafe(|| work(&mut input));
            let done = std::panic::catch_unwind(work);
            if let Err(panic) = &done {
                eprintln!("a simulated process panicked: {}", panic_message(&**panic));
            }
            let status = i32::from(done.is_err());
            // SAFETY: the parent's exit handlers and buffers are not this process's to run.
            unsafe { libc::_exit(status) }
        }
        pid => {
            assert!(pid > 0, "a process");
            Child { pid, output }
        }
    }
}

impl Child {
    fn kill(&self) {
        // SAFETY: the child has not been waited for, so its id is still its own.
        unsafe { libc::kill(self.pid, libc::SIGKILL) };
    }

    fn wait(&self) -> i32 {
        let mut status = 0;
        // SAFETY: `status` outlives the call.
        unsafe { libc::waitpid(self.pid, &raw mut status, 0) };
        status
    }
}

/// The indices of the files that can be read, waiting for one for up to `limit`.
fn readable(files: &[&File], limit: Duration) -> Vec<usize> {
    let one = |f: &&File| libc::pollfd { fd: f.as_raw_fd(), events: libc::POLLIN, revents: 0 };
    let mut polled: Vec<libc::pollfd> = files.iter().map(one).collect();
    let limit = i32::try_from(limit.as_millis()).unwrap_or(i32::MAX).saturating_add(1);
    // SAFETY: `polled` is a valid array of its length.
    unsafe { libc::poll(polled.as_mut_ptr(), polled.len() as libc::nfds_t, limit) };
    (0..polled.len()).filter(|&i| polled[i].revents != 0).collect()
}

/// What `f` returns in a process of its own.
pub fn isolated<T: Serialize + DeserializeOwned>(
    limit: Duration,
    f: impl FnOnce() -> T,
) -> Result<T, Died> {
    let mut child = fork(|input| {
        let output = serde_json::to_vec(&f()).expect("a result is plain data");
        input.write_all(&output).expect("the parent reads");
    });
    let until = Instant::now() + limit;
    let mut bytes = Vec::new();
    let mut chunk = vec![0; 1 << 16];
    loop {
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            child.kill();
            child.wait();
            return Err(Died::Hung);
        }
        if readable(&[&child.output], left).is_empty() {
            continue;
        }
        match child.output.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => bytes.extend_from_slice(&chunk[..n]),
            Err(e) => panic!("reading a child's output: {e}"),
        }
    }
    let status = child.wait();
    serde_json::from_slice(&bytes).map_err(|_| Died::Ended(status))
}

/// Runs `work` in `jobs` processes, which number themselves from 0, and gives `each` what they
/// send as they send it. They are stopped once `each` returns false.
pub fn pool<T: Serialize + DeserializeOwned>(
    jobs: usize,
    work: impl Fn(usize, &mut dyn FnMut(T)),
    mut each: impl FnMut(T) -> bool,
) {
    let start = |job| {
        fork(|input| {
            work(job, &mut |sent| {
                let mut line = serde_json::to_vec(&sent).expect("a result is plain data");
                line.push(b'\n');
                input.write_all(&line).expect("the parent reads");
            });
        })
    };
    let mut children: Vec<(Child, Vec<u8>)> = (0..jobs).map(|i| (start(i), Vec::new())).collect();
    let mut chunk = vec![0; 1 << 16];
    let mut going = true;
    while going && !children.is_empty() {
        let files: Vec<&File> = children.iter().map(|(c, _)| &c.output).collect();
        for at in readable(&files, Duration::from_secs(1)).into_iter().rev() {
            let (child, line) = &mut children[at];
            let n = child.output.read(&mut chunk).expect("reading a worker's output");
            if n == 0 {
                let status = child.wait();
                assert_eq!(status, 0, "a worker failed");
                children.remove(at);
                continue;
            }
            for byte in &chunk[..n] {
                if *byte == b'\n' {
                    let sent = serde_json::from_slice(line).expect("a worker sends whole lines");
                    going &= each(sent);
                    line.clear();
                } else {
                    line.push(*byte);
                }
            }
        }
    }
    for (child, _) in children {
        child.kill();
        child.wait();
    }
}
