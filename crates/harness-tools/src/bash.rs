//! `bash`: run independent shell commands in an explicit working directory.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use futures::FutureExt as _;
use futures::future::FusedFuture as _;
use harness_core::CancelCause;
use harness_core::Cx;
use harness_core::Tool;
use harness_core::ToolError;
use harness_core::input_schema_for;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;
use serde_json::json;
use tokio::io::AsyncReadExt as _;
use tokio_util::sync::CancellationToken;

use crate::BuildError;
use crate::error::execution_failed;
use crate::error::invalid_arguments;

// Description adapted from Pi; see THIRD_PARTY_NOTICES.
fn description(options: &BashOptions) -> String {
    format!(
        "Execute a bash command in the configured working directory. Calls are independent and stdin is closed. Returns an object with stdout and stderr as separate fields, the exit status, whether the command timed out, and whether each stream was truncated. Each stream is truncated to its first {}. Excess output is discarded; full output is not saved. Optionally provide timeout_ms in milliseconds, at most {}; the default is {}.",
        crate::byte_size(options.max_output_bytes as u64),
        millis(options.max_timeout),
        millis(options.default_timeout),
    )
}

/// `duration` in whole milliseconds, as the model sees timeouts.
fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

const MAX_STREAM_BYTES: usize = 32 * 1024;
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_TIMEOUT: Duration = Duration::from_secs(600);
const STREAM_TRUNCATED_SUFFIX: &str = "\n… [output truncated]\n";

/// What `bash` takes.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BashInput {
    /// Shell command to execute
    pub command: String,
    /// Timeout in milliseconds (optional; uses the default shown in this schema)
    #[serde(default)]
    pub timeout_ms: Option<u64>,
}

/// What `bash` returns.
#[derive(Debug, Serialize, JsonSchema)]
pub struct BashOutput {
    /// The exit status, or -1 if the command timed out or was killed by a signal.
    pub exit_code: i32,
    /// Whether the command ran past its timeout and was killed.
    pub timed_out: bool,
    /// Standard output, up to the configured byte limit.
    pub stdout: String,
    /// Standard error, up to the configured byte limit.
    pub stderr: String,
    /// Whether standard output was cut at the limit.
    pub stdout_truncated: bool,
    /// Whether standard error was cut at the limit.
    pub stderr_truncated: bool,
}

/// The `bash` tool. Runs each command with `bash -c`, unconfined, with the host process's
/// authority.
///
/// On Unix the shell leads its own session, so a program that would prompt on the terminal fails
/// instead, and timeout, cancellation or dropping the call kills its process group. A process that
/// leaves the group, as `setsid` or `set -m` make one do, survives that. Other platforms kill only
/// the shell.
///
/// A call returns when the shell exits. Background jobs are left running, with nothing reading
/// what they write to the call's output.
pub struct BashTool {
    cwd: PathBuf,
    options: BashOptions,
    environment: BTreeMap<OsString, OsString>,
    description: String,
}

/// Execution limits and environment for [`BashTool`].
#[derive(Clone, Debug)]
pub struct BashOptions {
    /// Captured bytes per stream, excluding the truncation notice. Defaults to 32 KiB.
    pub max_output_bytes: usize,
    /// Timeout of a call that sets none, at least a millisecond. Defaults to 120 seconds.
    pub default_timeout: Duration,
    /// Largest timeout a call may set. Defaults to 600 seconds. The model sees both in whole
    /// milliseconds.
    pub max_timeout: Duration,
    /// Complete environment. None snapshots the host environment at construction.
    pub environment: Option<BTreeMap<OsString, OsString>>,
    /// Names removed from the selected environment.
    pub remove_env: Vec<OsString>,
}

impl Default for BashOptions {
    fn default() -> Self {
        Self {
            max_output_bytes: MAX_STREAM_BYTES,
            default_timeout: DEFAULT_TIMEOUT,
            max_timeout: MAX_TIMEOUT,
            environment: None,
            remove_env: Vec::new(),
        }
    }
}

impl BashTool {
    /// Creates an unconfined shell tool with an absolute working directory and `options`.
    pub fn new(cwd: impl Into<PathBuf>, options: BashOptions) -> Result<Self, BuildError> {
        if options.max_output_bytes == 0
            || millis(options.default_timeout) == 0
            || options.default_timeout > options.max_timeout
            || std::time::Instant::now().checked_add(options.max_timeout).is_none()
        {
            return Err(BuildError::InvalidOptions(
                "output limit and timeouts must be positive; default timeout must not exceed a representable maximum".into(),
            ));
        }
        let mut environment =
            options.environment.clone().unwrap_or_else(|| std::env::vars_os().collect());
        for name in &options.remove_env {
            environment.remove(name);
        }
        let description = description(&options);
        Ok(Self {
            cwd: crate::filesystem::working_directory(cwd.into())?,
            options,
            environment,
            description,
        })
    }
}

impl Tool for BashTool {
    type Input = BashInput;
    type Output = BashOutput;

    fn name(&self) -> &str {
        "bash"
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn input_schema(&self) -> Value {
        let timeout = json!({
            "type": "integer",
            "minimum": 1,
            "maximum": millis(self.options.max_timeout),
            "default": millis(self.options.default_timeout),
        });
        crate::refine(input_schema_for::<BashInput>(), "timeout_ms", timeout)
    }

    async fn call(&self, input: BashInput, cx: Cx) -> Result<BashOutput, ToolError> {
        let BashInput { command, timeout_ms } = input;
        let timeout = timeout_ms.map_or(self.options.default_timeout, Duration::from_millis);
        if timeout.is_zero() || timeout > self.options.max_timeout {
            return Err(invalid_arguments(format!(
                "timeout_ms must be in 1..={}",
                millis(self.options.max_timeout)
            )));
        }
        run(&command, timeout, cx.cancel_token(), self).await
    }
}

enum Outcome {
    Exited(i32),
    TimedOut,
    Cancelled,
}

/// How long to wait for what may never come: the end of output that a background process holds
/// open, or the death of a killed process that the kernel or another user's authority keeps alive.
const GRACE: Duration = Duration::from_millis(200);

async fn run(
    command: &str,
    timeout: Duration,
    cancel: CancellationToken,
    tool: &BashTool,
) -> Result<BashOutput, ToolError> {
    crate::filesystem::check_cancel(&cancel)?;
    let deadline = tokio::time::Instant::now()
        .checked_add(timeout)
        .ok_or_else(|| invalid_arguments("timeout cannot be represented as a deadline"))?;
    let mut cmd = tokio::process::Command::new("bash");
    cmd.current_dir(&tool.cwd)
        .env_clear()
        .envs(&tool.environment)
        // `--` keeps a command that starts with `-` from being read as an option.
        .args(["-c", "--"])
        .arg(command)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    // A session of its own is also a process group of its own.
    #[cfg(unix)]
    // SAFETY: `setsid` is async-signal-safe and touches no memory.
    unsafe {
        cmd.pre_exec(|| match libc::setsid() {
            -1 => Err(std::io::Error::last_os_error()),
            _ => Ok(()),
        });
    }
    let mut child = cmd.spawn().map_err(|e| execution_failed(format!("spawn bash: {e}")))?;
    let mut group = ProcessGroup::of(&child);

    let limit = tool.options.max_output_bytes;
    let stdout =
        child.stdout.take().ok_or_else(|| execution_failed("bash child missing piped stdout"))?;
    let stderr =
        child.stderr.take().ok_or_else(|| execution_failed("bash child missing piped stderr"))?;
    let (mut stdout, mut stderr) = (Capture::new(stdout, limit), Capture::new(stderr, limit));

    let outcome = {
        let reading =
            async { tokio::join!(stdout.read_to_end(), stderr.read_to_end()) }.map(drop).fuse();
        tokio::pin!(reading);
        // An exit that is already there wins over a deadline or a cancel seen at the same time.
        let outcome = tokio::select! {
            biased;
            status = child.wait() => {
                let status = status.map_err(|e| execution_failed(format!("wait bash: {e}")))?;
                group.release();
                Outcome::Exited(status.code().unwrap_or(-1))
            }
            _ = cancel.cancelled() => Outcome::Cancelled,
            _ = tokio::time::sleep_until(deadline) => Outcome::TimedOut,
            // Reads for as long as the others are pending.
            Some(()) = (&mut reading).map(|()| None) => unreachable!("reading ends no call"),
        };
        let rest = async {
            if !reading.is_terminated() {
                reading.await;
            }
        };
        match outcome {
            Outcome::Exited(_) => {
                let until = deadline.min(tokio::time::Instant::now() + GRACE);
                tokio::select! {
                    _ = rest => {}
                    _ = tokio::time::sleep_until(until) => {}
                    _ = cancel.cancelled() => {}
                }
            }
            Outcome::TimedOut | Outcome::Cancelled => {
                group.kill();
                let _ = child.start_kill();
                let dead = async {
                    if child.wait().await.is_ok() {
                        group.release();
                    }
                };
                let _ = tokio::time::timeout(GRACE, async { tokio::join!(dead, rest) }).await;
            }
        }
        outcome
    };
    let (exit_code, timed_out) = match outcome {
        Outcome::Exited(code) => (code, false),
        Outcome::TimedOut => (-1, true),
        Outcome::Cancelled => return Err(ToolError::Cancelled(CancelCause::Cancelled)),
    };
    stdout.read_ready();
    stderr.read_ready();
    let (stdout, stdout_truncated) = stdout.finish("stdout")?;
    let (stderr, stderr_truncated) = stderr.finish("stderr")?;
    Ok(BashOutput { exit_code, timed_out, stdout, stderr, stdout_truncated, stderr_truncated })
}

/// The process group bash leads. Dropping it while held kills the whole group, so abandoning a
/// call (for example by aborting its task) does not leave background jobs running.
struct ProcessGroup {
    #[cfg(unix)]
    pgid: Option<libc::pid_t>,
}

impl ProcessGroup {
    fn of(child: &tokio::process::Child) -> Self {
        #[cfg(unix)]
        return Self { pgid: child.id().and_then(|p| libc::pid_t::try_from(p).ok()) };
        #[cfg(not(unix))]
        {
            let _ = child;
            Self {}
        }
    }

    /// Kills every process in the group. A no-op once released.
    fn kill(&self) {
        #[cfg(unix)]
        if let Some(pgid) = self.pgid {
            // SAFETY: `killpg` has no memory-safety preconditions. The group id is only held
            // while its leader is unreaped, so it cannot have been reused by another group.
            unsafe {
                libc::killpg(pgid, libc::SIGKILL);
            }
        }
    }

    /// Stops tracking the group. Called once the leader is reaped, after which its id may be
    /// reused.
    fn release(&mut self) {
        #[cfg(unix)]
        {
            self.pgid = None;
        }
    }
}

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        self.kill();
    }
}

/// One output stream of the shell and the first `limit` bytes it gave.
struct Capture<R> {
    pipe: R,
    limit: usize,
    bytes: Vec<u8>,
    truncated: bool,
    error: Option<std::io::Error>,
}

impl<R> Capture<R> {
    fn new(pipe: R, limit: usize) -> Self {
        Self { pipe, limit, bytes: Vec::new(), truncated: false, error: None }
    }

    fn keep(&mut self, read: &[u8]) {
        let room = self.limit - self.bytes.len();
        self.truncated |= read.len() > room;
        self.bytes.extend_from_slice(&read[..read.len().min(room)]);
    }

    /// Reads until the stream ends. What was read is kept when this is dropped before then.
    async fn read_to_end(&mut self)
    where
        R: tokio::io::AsyncRead + Unpin,
    {
        let mut chunk = [0u8; 8192];
        loop {
            match self.pipe.read(&mut chunk).await {
                Ok(0) => break,
                // Past the limit, keep reading so the child never blocks on a full pipe.
                Ok(n) => self.keep(&chunk[..n]),
                Err(e) => {
                    self.error = Some(e);
                    break;
                }
            }
        }
    }

    /// Reads what is in the pipe now, which holds all a process that has exited wrote and
    /// `read_to_end` had no time to read.
    #[cfg(unix)]
    fn read_ready(&mut self)
    where
        R: std::os::fd::AsFd,
    {
        use std::io::Read as _;

        // The copy shares the pipe's non-blocking mode.
        let Ok(pipe) = self.pipe.as_fd().try_clone_to_owned() else { return };
        let mut pipe = std::fs::File::from(pipe);
        let mut chunk = [0u8; 8192];
        // A background process may write faster than this reads.
        while !self.truncated {
            match pipe.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => self.keep(&chunk[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
    }

    #[cfg(not(unix))]
    fn read_ready(&mut self) {}

    /// The captured text, and whether it is cut.
    fn finish(self, stream: &str) -> Result<(String, bool), ToolError> {
        match self.error {
            Some(e) => Err(execution_failed(format!("read {stream}: {e}"))),
            None => Ok((decode(&self.bytes, self.truncated), self.truncated)),
        }
    }
}

/// `bytes` as text. A truncated stream loses the character its limit cut and gets a notice.
fn decode(bytes: &[u8], truncated: bool) -> String {
    if !truncated {
        return String::from_utf8_lossy(bytes).into_owned();
    }
    let mut text = String::new();
    let mut chunks = bytes.utf8_chunks().peekable();
    while let Some(chunk) = chunks.next() {
        text.push_str(chunk.valid());
        let invalid = chunk.invalid();
        let cut = chunks.peek().is_none()
            && std::str::from_utf8(invalid).is_err_and(|e| e.error_len().is_none());
        if !invalid.is_empty() && !cut {
            text.push(char::REPLACEMENT_CHARACTER);
        }
    }
    text + STREAM_TRUNCATED_SUFFIX
}

#[cfg(all(test, unix))]
mod tests {
    use std::path::Path;

    use hegel::generators as gs;

    use super::*;

    /// Longer than any test waits unless what it tests is broken.
    const NEVER: Duration = Duration::from_secs(60);

    fn tool() -> BashTool {
        BashTool::new(std::env::temp_dir(), BashOptions::default()).unwrap()
    }

    async fn call_with(
        command: &str,
        timeout: Duration,
        cancel: CancellationToken,
    ) -> Result<BashOutput, ToolError> {
        tokio::time::timeout(NEVER, run(command, timeout, cancel, &tool()))
            .await
            .expect("the call returns")
    }

    async fn call(command: &str) -> BashOutput {
        call_with(command, 2 * NEVER, CancellationToken::new()).await.expect("bash")
    }

    /// The process id a command writes to `path`, once it is there.
    async fn written_pid(path: &Path) -> libc::pid_t {
        loop {
            let text = std::fs::read_to_string(path).unwrap_or_default();
            if let Some(pid) = text.strip_suffix('\n') {
                return pid.parse().unwrap();
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// Whether `pid` runs. A zombie nothing has reaped does not.
    fn runs(pid: libc::pid_t) -> bool {
        let state = std::process::Command::new("ps")
            .args(["-o", "stat=", "-p", &pid.to_string()])
            .output()
            .expect("ps");
        let state = String::from_utf8(state.stdout).unwrap();
        !state.trim().is_empty() && !state.trim().starts_with('Z')
    }

    async fn dies(pid: libc::pid_t) {
        tokio::time::timeout(NEVER, async {
            while runs(pid) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("process {pid} survived"));
    }

    fn kill(pid: &str) {
        // SAFETY: `kill` has no memory-safety preconditions.
        unsafe { libc::kill(pid.trim().parse().unwrap(), libc::SIGKILL) };
    }

    #[tokio::test]
    async fn captures_each_stream_and_the_exit_status() {
        let out = call("echo out; echo err >&2; exit 7").await;
        assert_eq!((out.exit_code, out.timed_out), (7, false));
        assert_eq!((out.stdout.as_str(), out.stdout_truncated), ("out\n", false));
        assert_eq!((out.stderr.as_str(), out.stderr_truncated), ("err\n", false));
    }

    #[tokio::test]
    async fn a_command_may_start_with_a_dash() {
        let out = call("-x; echo ran").await;
        assert_eq!((out.exit_code, out.stdout.as_str()), (0, "ran\n"));
    }

    #[tokio::test]
    async fn truncates_oversized_stdout() {
        let out = call(&format!("yes x | head -c {}", MAX_STREAM_BYTES + 10_000)).await;
        assert!(out.stdout_truncated);
        let kept = out.stdout.strip_suffix(STREAM_TRUNCATED_SUFFIX).unwrap();
        assert_eq!(kept, "x\n".repeat(MAX_STREAM_BYTES / 2));
    }

    #[hegel::test(test_cases = 500)]
    fn a_cut_stream_keeps_every_whole_character(tc: hegel::TestCase) {
        let text = tc.draw(gs::text().alphabet("aé€😀\n").max_size(20));
        let limit = tc.draw(gs::integers::<usize>().min_value(0).max_value(text.len()));
        let mut capture = Capture::new((), limit);
        for chunk in text.as_bytes().chunks(3) {
            capture.keep(chunk);
        }
        let (kept, truncated) = capture.finish("stdout").unwrap();
        assert_eq!(truncated, limit < text.len());
        let whole = &text[..text.floor_char_boundary(limit)];
        let notice = if truncated { STREAM_TRUNCATED_SUFFIX } else { "" };
        assert_eq!(kept, format!("{whole}{notice}"));
    }

    #[test]
    fn bytes_that_are_not_text_are_replaced() {
        assert_eq!(decode(b"a\xffb\xe2\x82", false), "a\u{fffd}b\u{fffd}");
        assert_eq!(
            decode(b"a\xffb\xff", true),
            format!("a\u{fffd}b\u{fffd}{STREAM_TRUNCATED_SUFFIX}")
        );
    }

    #[tokio::test]
    async fn timeout_kills_the_shell_and_its_background_jobs() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("pid");
        // The job holds the call's output open.
        let command = format!("sleep 600 & echo $! > {}; echo hi; wait", pidfile.display());
        let out = call_with(&command, Duration::from_millis(500), CancellationToken::new()).await;
        let out = out.expect("bash");
        assert_eq!((out.exit_code, out.timed_out), (-1, true));
        // Whether the shell got this far within its timeout is up to the machine.
        if let Ok(pid) = std::fs::read_to_string(&pidfile).unwrap_or_default().trim().parse() {
            dies(pid).await;
        }
    }

    #[tokio::test]
    async fn cancelling_kills_the_shell_and_its_background_jobs() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("pid");
        let command = format!("sleep 600 & echo $! > {}; wait", pidfile.display());
        let cancel = CancellationToken::new();
        let (result, pid) = tokio::join!(call_with(&command, 2 * NEVER, cancel.clone()), async {
            let pid = written_pid(&pidfile).await;
            cancel.cancel();
            pid
        });
        let error = result.expect_err("cancelled");
        assert!(matches!(error, ToolError::Cancelled(CancelCause::Cancelled)), "{error:?}");
        dies(pid).await;
    }

    #[tokio::test]
    async fn dropping_the_call_kills_the_shell_and_its_background_jobs() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("pid");
        let command = format!("sleep 600 & echo $! > {}; wait", pidfile.display());
        let pid = tokio::select! {
            _ = call(&command) => panic!("the shell waits for its job"),
            pid = written_pid(&pidfile) => pid,
        };
        dies(pid).await;
    }

    #[tokio::test]
    async fn returns_when_the_shell_exits_while_a_background_job_holds_its_output() {
        let out = call("sleep 600 & echo $!").await;
        assert_eq!((out.exit_code, out.timed_out), (0, false));
        kill(&out.stdout);
    }

    #[tokio::test]
    async fn a_process_that_left_the_group_does_not_hold_up_a_cancel() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("pid");
        // With `set -m`, a background job gets a process group of its own.
        let command = format!("set -m; sleep 600 & echo $! > {}; wait", pidfile.display());
        let cancel = CancellationToken::new();
        let (result, pid) = tokio::join!(call_with(&command, 2 * NEVER, cancel.clone()), async {
            let pid = written_pid(&pidfile).await;
            cancel.cancel();
            pid
        });
        assert!(result.is_err());
        kill(&pid.to_string());
    }

    /// The runtime's only thread is held until the shell is gone and its deadline has passed, so
    /// the call sees the exit, the deadline and the output all at once.
    #[tokio::test]
    async fn a_shell_that_exited_reports_its_status_and_all_it_wrote() {
        let deadline = Duration::from_millis(1);
        // Repeated, as a call that polled these in random order would often get it right.
        for _ in 0..12 {
            let dir = tempfile::tempdir().unwrap();
            let pidfile = dir.path().join("pid");
            // Little enough to fit in the smallest pipe, which nothing reads yet.
            let command = format!("echo out; echo err >&2; echo $$ > {}", pidfile.display());
            let (out, ()) =
                tokio::join!(call_with(&command, deadline, CancellationToken::new()), async {
                    let pid = loop {
                        let text = std::fs::read_to_string(&pidfile).unwrap_or_default();
                        match text.strip_suffix('\n') {
                            Some(pid) => break pid.parse().unwrap(),
                            None => std::thread::sleep(Duration::from_millis(1)),
                        }
                    };
                    // SAFETY: `info` is a valid place for the result, whose bytes may all be zero.
                    let waited = unsafe {
                        let mut info: libc::siginfo_t = std::mem::zeroed();
                        libc::waitid(libc::P_PID, pid, &mut info, libc::WEXITED | libc::WNOWAIT)
                    };
                    assert_eq!(waited, 0);
                    std::thread::sleep(2 * deadline);
                });
            let out = out.expect("bash");
            assert_eq!((out.exit_code, out.timed_out), (0, false));
            assert_eq!((out.stdout.as_str(), out.stderr.as_str()), ("out\n", "err\n"));
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn the_shell_leads_its_own_session() {
        let out =
            call("read -r _ _ _ _ _ session _ < /proc/$$/stat; echo $((session == $$))").await;
        assert_eq!(out.stdout, "1\n");
    }

    #[tokio::test]
    async fn stdin_is_closed() {
        let out = call("cat").await;
        assert_eq!((out.exit_code, out.stdout.as_str()), (0, ""));
    }
}
