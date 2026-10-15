//! `bash`: run independent shell commands in an explicit working directory.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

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
/// authority. On Unix, timeout or cancellation kills the process group; other platforms kill
/// only the child. Background jobs surviving normal shell exit are left running.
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
        run_bash_with_options(&command, timeout, cx.cancel_token(), self).await
    }
}

enum Outcome {
    Exited(i32),
    TimedOut,
    Cancelled,
}

/// How long readers may keep draining after the main process exits. Background processes that
/// inherited the pipes can hold them open indefinitely, so EOF is not waited for beyond this.
const EXIT_DRAIN_GRACE: Duration = Duration::from_millis(200);

#[cfg(all(test, unix))]
async fn run_bash(
    command: &str,
    timeout: Duration,
    cancel: CancellationToken,
) -> Result<BashOutput, ToolError> {
    let cwd = std::env::current_dir().map_err(ToolError::message)?;
    run_bash_with_options(
        command,
        timeout,
        cancel,
        &BashTool::new(cwd, BashOptions::default()).map_err(ToolError::message)?,
    )
    .await
}

async fn run_bash_with_options(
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
        .arg("-c")
        .arg(command)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    // A dedicated process group lets timeout and cancel kill background jobs along with bash.
    #[cfg(unix)]
    cmd.process_group(0);
    let mut child = cmd.spawn().map_err(|e| execution_failed(format!("spawn bash: {e}")))?;
    let mut group = ProcessGroup::of(&child);

    let stdout =
        child.stdout.take().ok_or_else(|| execution_failed("bash child missing piped stdout"))?;
    let stderr =
        child.stderr.take().ok_or_else(|| execution_failed("bash child missing piped stderr"))?;
    let stdout_capture = Arc::new(Mutex::new(Capture::default()));
    let stderr_capture = Arc::new(Mutex::new(Capture::default()));
    let mut readers = tokio::task::JoinSet::new();
    readers.spawn(read_capped(stdout, stdout_capture.clone(), tool.options.max_output_bytes));
    readers.spawn(read_capped(stderr, stderr_capture.clone(), tool.options.max_output_bytes));

    let outcome = tokio::select! {
        wait = child.wait() => match wait {
            Ok(status) => {
                group.release();
                Outcome::Exited(status.code().unwrap_or(-1))
            }
            Err(e) => return Err(execution_failed(format!("wait bash: {e}"))),
        },
        _ = tokio::time::sleep_until(deadline) => Outcome::TimedOut,
        _ = cancel.cancelled() => Outcome::Cancelled,
    };

    let outcome = match outcome {
        Outcome::Exited(code) => {
            let drain_until = deadline.min(tokio::time::Instant::now() + EXIT_DRAIN_GRACE);
            tokio::select! {
                _ = drain(&mut readers) => {}
                _ = tokio::time::sleep_until(drain_until) => {}
                _ = cancel.cancelled() => return Err(cancelled()),
            }
            Outcome::Exited(code)
        }
        Outcome::TimedOut | Outcome::Cancelled => {
            group.kill();
            let _ = child.start_kill();
            let _ = child.wait().await;
            group.release();
            if let Outcome::Cancelled = outcome {
                return Err(cancelled());
            }
            // Killing the group closes every pipe it held; a process that left the group can
            // still hold one, so draining stays bounded.
            let _ = tokio::time::timeout(EXIT_DRAIN_GRACE, drain(&mut readers)).await;
            Outcome::TimedOut
        }
    };
    readers.abort_all();

    let (exit_code, timed_out) = match outcome {
        Outcome::Exited(code) => (code, false),
        Outcome::TimedOut => (-1, true),
        Outcome::Cancelled => unreachable!("returned above"),
    };
    let (stdout_text, stdout_truncated) = take_capture(&stdout_capture, "stdout")?;
    let (stderr_text, stderr_truncated) = take_capture(&stderr_capture, "stderr")?;

    Ok(BashOutput {
        exit_code,
        timed_out,
        stdout: stdout_text,
        stderr: stderr_text,
        stdout_truncated,
        stderr_truncated,
    })
}

fn cancelled() -> ToolError {
    ToolError::Cancelled(CancelCause::Cancelled)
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

async fn drain(readers: &mut tokio::task::JoinSet<()>) {
    while readers.join_next().await.is_some() {}
}

#[derive(Default)]
struct Capture {
    bytes: Vec<u8>,
    truncated: bool,
    error: Option<std::io::Error>,
}

fn take_capture(capture: &Mutex<Capture>, stream: &str) -> Result<(String, bool), ToolError> {
    let mut capture = capture.lock().expect("capture lock poisoned");
    if let Some(e) = capture.error.take() {
        return Err(execution_failed(format!("read {stream}: {e}")));
    }
    let truncated = capture.truncated;
    Ok((decode_stream(std::mem::take(&mut capture.bytes), truncated), truncated))
}

/// Reads into `capture` as data arrives so partial output survives the reader being aborted.
async fn read_capped<R>(mut reader: R, capture: Arc<Mutex<Capture>>, max_bytes: usize)
where
    R: tokio::io::AsyncRead + Unpin,
{
    let mut chunk = [0u8; 8192];
    loop {
        let n = match reader.read(&mut chunk).await {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) => {
                capture.lock().expect("capture lock poisoned").error = Some(e);
                break;
            }
        };
        let mut capture = capture.lock().expect("capture lock poisoned");
        // Past the cap, keep reading and discarding so the child never blocks on a full pipe.
        let room = max_bytes.saturating_sub(capture.bytes.len());
        if n > room {
            capture.truncated = true;
        }
        capture.bytes.extend_from_slice(&chunk[..n.min(room)]);
    }
}

fn decode_stream(bytes: Vec<u8>, truncated: bool) -> String {
    let mut s = String::from_utf8_lossy(&bytes).into_owned();
    if truncated {
        s.push_str(STREAM_TRUNCATED_SUFFIX);
    }
    s
}

#[cfg(all(test, unix))]
mod tests {
    use std::time::Instant;

    use tokio_util::sync::CancellationToken;

    use super::*;

    async fn call_with_cancel(
        args: Value,
        cancel: CancellationToken,
    ) -> Result<BashOutput, ToolError> {
        let BashInput { command, timeout_ms } =
            serde_json::from_value(args).map_err(invalid_arguments)?;
        let timeout = timeout_ms.map_or(DEFAULT_TIMEOUT, Duration::from_millis);
        if timeout.is_zero() || timeout > MAX_TIMEOUT {
            return Err(invalid_arguments(format!(
                "timeout_ms must be in 1..={}, got {timeout:?}",
                millis(MAX_TIMEOUT)
            )));
        }
        run_bash(&command, timeout, cancel).await
    }

    async fn call(args: Value) -> Result<BashOutput, ToolError> {
        call_with_cancel(args, CancellationToken::new()).await
    }

    fn structured(out: BashOutput) -> Value {
        serde_json::to_value(out).unwrap()
    }

    #[tokio::test]
    async fn captures_stdout_and_zero_exit() {
        let out = call(json!({ "command": "echo hello" })).await.expect("bash");
        let v = structured(out);
        assert_eq!(v["exit_code"], 0);
        assert_eq!(v["stdout"], "hello\n");
        assert_eq!(v["stderr"], "");
        assert_eq!(v["timed_out"], false);
        assert_eq!(v["stdout_truncated"], false);
        assert_eq!(v["stderr_truncated"], false);
    }

    #[tokio::test]
    async fn surfaces_non_zero_exit_code() {
        let out = call(json!({ "command": "exit 7" })).await.expect("bash");
        let v = structured(out);
        assert_eq!(v["exit_code"], 7);
        assert_eq!(v["timed_out"], false);
    }

    #[tokio::test]
    async fn separates_stdout_and_stderr() {
        let out = call(json!({ "command": "echo out; echo err 1>&2" })).await.expect("bash");
        let v = structured(out);
        assert_eq!(v["stdout"], "out\n");
        assert_eq!(v["stderr"], "err\n");
    }

    #[tokio::test]
    async fn truncates_oversized_stdout() {
        let out = call(json!({
            "command": format!("yes x | head -c {}", MAX_STREAM_BYTES + 10_000)
        }))
        .await
        .expect("bash");
        let v = structured(out);
        assert_eq!(v["stdout_truncated"], true);
        let stdout = v["stdout"].as_str().expect("stdout str");
        assert!(stdout.ends_with(STREAM_TRUNCATED_SUFFIX));
        assert!(stdout.len() <= MAX_STREAM_BYTES + STREAM_TRUNCATED_SUFFIX.len());
    }

    #[tokio::test]
    async fn timeout_kills_child_and_marks_timed_out() {
        let start = Instant::now();
        let out = call(json!({ "command": "sleep 10", "timeout_ms": 200 })).await.expect("bash");
        let elapsed = start.elapsed();
        let v = structured(out);
        assert_eq!(v["timed_out"], true);
        assert_eq!(v["exit_code"], -1);
        assert!(elapsed < Duration::from_secs(3), "timeout enforcement: elapsed {elapsed:?}");
    }

    #[tokio::test]
    async fn cancellation_returns_cancelled_error() {
        let cancel = CancellationToken::new();
        let trigger = cancel.clone();
        let fut = tokio::spawn(async move {
            call_with_cancel(json!({ "command": "sleep 10", "timeout_ms": 60000 }), cancel).await
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        trigger.cancel();

        let err = fut.await.expect("join").expect_err("cancellation must error");
        match err {
            ToolError::Cancelled(CancelCause::Cancelled) => {}
            other => panic!("expected Cancelled, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn timeout_kills_background_jobs_holding_pipes() {
        let start = Instant::now();
        let out = call(json!({ "command": "sleep 4 & echo hi; wait", "timeout_ms": 500 }))
            .await
            .expect("bash");
        let elapsed = start.elapsed();
        let v = structured(out);
        assert_eq!(v["timed_out"], true);
        assert_eq!(v["stdout"], "hi\n");
        assert!(elapsed < Duration::from_millis(1500), "elapsed {elapsed:?}");
    }

    #[tokio::test]
    async fn short_timeout_with_background_sleep_returns_promptly() {
        let start = Instant::now();
        let out =
            call(json!({ "command": "sleep 4 & echo hi", "timeout_ms": 500 })).await.expect("bash");
        let elapsed = start.elapsed();
        let v = structured(out);
        assert_eq!(v["stdout"], "hi\n");
        assert!(elapsed < Duration::from_millis(1500), "elapsed {elapsed:?}");
    }

    #[tokio::test]
    async fn cancellation_with_background_job_returns_promptly() {
        let cancel = CancellationToken::new();
        let trigger = cancel.clone();
        let start = Instant::now();
        let fut = tokio::spawn(async move {
            call_with_cancel(json!({ "command": "sleep 4 & sleep 4", "timeout_ms": 60000 }), cancel)
                .await
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        trigger.cancel();

        let err = fut.await.expect("join").expect_err("cancellation must error");
        assert!(matches!(err, ToolError::Cancelled(CancelCause::Cancelled)), "got {err:?}");
        assert!(start.elapsed() < Duration::from_millis(1500), "elapsed {:?}", start.elapsed());
    }

    #[tokio::test]
    async fn exit_with_lingering_background_child_returns_promptly() {
        let start = Instant::now();
        let out = call(json!({ "command": "sleep 4 & echo done", "timeout_ms": 60000 }))
            .await
            .expect("bash");
        let elapsed = start.elapsed();
        let v = structured(out);
        assert_eq!(v["exit_code"], 0);
        assert_eq!(v["timed_out"], false);
        assert_eq!(v["stdout"], "done\n");
        assert!(elapsed < Duration::from_millis(1500), "elapsed {elapsed:?}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn aborting_the_call_kills_background_jobs() {
        let dir = tempfile::tempdir().expect("tempdir");
        let pidfile = dir.path().join("bg.pid");
        let command = format!("sleep 30 & echo $! > {}; wait", pidfile.display());
        let task =
            tokio::spawn(
                async move { call(json!({ "command": command, "timeout_ms": 60000 })).await },
            );

        let pid = loop {
            if let Some(pid) = std::fs::read_to_string(&pidfile)
                .ok()
                .and_then(|s| s.trim().parse::<libc::pid_t>().ok())
            {
                break pid;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        task.abort();
        let _ = task.await;

        let alive = || {
            // SAFETY: signal 0 only checks that the process exists.
            unsafe { libc::kill(pid, 0) == 0 }
        };
        let start = Instant::now();
        while alive() && start.elapsed() < Duration::from_secs(2) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(!alive(), "background job {pid} survived the aborted call");
    }

    #[tokio::test]
    async fn missing_command_invalid_arguments() {
        let err = call(json!({})).await.expect_err("missing command");
        assert!(err.to_string().starts_with("invalid arguments:"), "{err}");
    }

    #[tokio::test]
    async fn timeout_above_cap_invalid_arguments() {
        let err = call(json!({
            "command": "echo hi",
            "timeout_ms": millis(MAX_TIMEOUT) + 1,
        }))
        .await
        .expect_err("timeout above cap");
        assert!(err.to_string().starts_with("invalid arguments:"), "{err}");
    }

    #[tokio::test]
    async fn stdin_is_closed() {
        // `cat` reads from stdin; with stdin=null it sees EOF immediately
        // and exits 0 with no output, rather than blocking forever.
        let out = call(json!({ "command": "cat", "timeout_ms": 2000 })).await.expect("bash");
        let v = structured(out);
        assert_eq!(v["exit_code"], 0);
        assert_eq!(v["stdout"], "");
        assert_eq!(v["timed_out"], false);
    }
}
