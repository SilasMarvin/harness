//! `bash` — run a shell command on the local filesystem of the host
//! process. Stateless between calls; cwd is inherited from the parent.

use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use harness_core::Block;
use harness_core::Content;
use harness_core::Cx;
use harness_core::Text;
use harness_core::Tool;
use serde::Deserialize;
use serde_json::Value;
use serde_json::json;
use tokio::io::AsyncReadExt as _;
use tokio_util::sync::CancellationToken;

use crate::error::ToolError;

const DESCRIPTION: &str = r#"Run a bash command. Captures stdout and stderr separately along with the exit code. Each call is independent — shell state (variables, cwd) does not persist between calls. Chain with `&&` or `;` inside a single command when you need sequential steps. stdin is closed.

Output cap: 32 KiB each on stdout and stderr; excess is truncated with a `… [output truncated]` notice. If you need more, refine the command (head/tail/grep before piping back).

Default timeout 120 s, max 600 s. On timeout the process is killed, partial output is returned, and `timed_out` is true."#;

const MAX_STREAM_BYTES: usize = 32 * 1024;
const DEFAULT_TIMEOUT_MS: u64 = 120_000;
const MAX_TIMEOUT_MS: u64 = 600_000;
const STREAM_TRUNCATED_SUFFIX: &str = "\n… [output truncated]\n";

#[derive(Debug, Deserialize)]
struct Args {
    command: String,
    #[serde(default)]
    timeout_ms: Option<u64>,
}

pub struct BashTool;

impl BashTool {
    #[allow(clippy::new_ret_no_self)]
    pub fn new() -> Arc<dyn Tool> {
        Arc::new(Self)
    }
}

#[async_trait]
impl Tool for BashTool {
    fn name(&self) -> &str {
        "bash"
    }

    fn schema(&self) -> Value {
        json!({
            "description": DESCRIPTION,
            "type": "object",
            "properties": {
                "command": {
                    "type": "string",
                    "description": "Shell command to execute via `bash -c`.",
                },
                "timeout_ms": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": MAX_TIMEOUT_MS,
                    "default": DEFAULT_TIMEOUT_MS,
                    "description": "Hard timeout in milliseconds. Default 120000 (2 min); max 600000 (10 min).",
                },
            },
            "required": ["command"],
        })
    }

    async fn call(&self, input: Value, cx: Cx) -> Result<Content, harness_core::Error> {
        let Args { command, timeout_ms } = serde_json::from_value(input)
            .map_err(|e| ToolError::InvalidArguments { message: e.to_string() })?;
        let timeout_ms = timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS);
        if timeout_ms == 0 || timeout_ms > MAX_TIMEOUT_MS {
            return Err(ToolError::InvalidArguments {
                message: format!("timeout_ms must be in 1..={MAX_TIMEOUT_MS}, got {timeout_ms}",),
            }
            .into());
        }
        run_bash(&command, Duration::from_millis(timeout_ms), cx.cancel_token())
            .await
            .map_err(Into::into)
    }
}

enum Outcome {
    Exited(i32),
    TimedOut,
    Cancelled,
}

async fn run_bash(
    command: &str,
    timeout: Duration,
    cancel: CancellationToken,
) -> Result<Content, ToolError> {
    let mut child = tokio::process::Command::new("bash")
        .arg("-c")
        .arg(command)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| ToolError::Execution { message: format!("spawn bash: {e}") })?;

    let stdout = child.stdout.take().ok_or_else(|| ToolError::Execution {
        message: "bash child missing piped stdout".into(),
    })?;
    let stderr = child.stderr.take().ok_or_else(|| ToolError::Execution {
        message: "bash child missing piped stderr".into(),
    })?;
    let stdout_task = tokio::spawn(read_capped(stdout));
    let stderr_task = tokio::spawn(read_capped(stderr));

    let outcome = tokio::select! {
        wait = child.wait() => match wait {
            Ok(status) => {
                let code: Option<i32> = status.code();
                Outcome::Exited(code.unwrap_or(-1))
            }
            Err(e) => {
                return Err(ToolError::Execution {
                    message: format!("wait bash: {e}"),
                });
            }
        },
        _ = tokio::time::sleep(timeout) => Outcome::TimedOut,
        _ = cancel.cancelled() => Outcome::Cancelled,
    };

    if matches!(outcome, Outcome::TimedOut | Outcome::Cancelled) {
        let _ = child.start_kill();
        // Reap the killed child so the read tasks see EOF on the pipes
        // and the process slot isn't held by `kill_on_drop`.
        let _ = child.wait().await;
    }

    let (stdout_bytes, stdout_truncated) = stdout_task
        .await
        .map_err(|e| ToolError::Execution { message: format!("join stdout: {e}") })?
        .map_err(|e| ToolError::Execution { message: format!("read stdout: {e}") })?;
    let (stderr_bytes, stderr_truncated) = stderr_task
        .await
        .map_err(|e| ToolError::Execution { message: format!("join stderr: {e}") })?
        .map_err(|e| ToolError::Execution { message: format!("read stderr: {e}") })?;

    if let Outcome::Cancelled = outcome {
        return Err(ToolError::Cancelled { reason: "cancelled".into() });
    }

    let (exit_code, timed_out) = match outcome {
        Outcome::Exited(code) => (code, false),
        Outcome::TimedOut => (-1, true),
        Outcome::Cancelled => unreachable!("handled above"),
    };

    let stdout_text = decode_stream(stdout_bytes, stdout_truncated);
    let stderr_text = decode_stream(stderr_bytes, stderr_truncated);

    let json = serde_json::to_string(&json!({
        "exit_code": exit_code,
        "timed_out": timed_out,
        "stdout": stdout_text,
        "stderr": stderr_text,
        "stdout_truncated": stdout_truncated,
        "stderr_truncated": stderr_truncated,
    }))
    .expect("serialize result");
    Ok(vec![Box::new(Text { text: json }) as Box<dyn Block>])
}

async fn read_capped<R>(mut reader: R) -> std::io::Result<(Vec<u8>, bool)>
where
    R: tokio::io::AsyncRead + Unpin,
{
    let mut buf = Vec::with_capacity(MAX_STREAM_BYTES.min(8192));
    let mut chunk = [0u8; 8192];
    let mut truncated = false;
    loop {
        let n = reader.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        if buf.len() >= MAX_STREAM_BYTES {
            // Keep draining post-cap so the child doesn't block on a
            // full pipe and so EOF is observed cleanly.
            truncated = true;
            continue;
        }
        let room = MAX_STREAM_BYTES - buf.len();
        if n <= room {
            buf.extend_from_slice(&chunk[..n]);
        } else {
            buf.extend_from_slice(&chunk[..room]);
            truncated = true;
        }
    }
    Ok((buf, truncated))
}

fn decode_stream(bytes: Vec<u8>, truncated: bool) -> String {
    let mut s = String::from_utf8_lossy(&bytes).into_owned();
    if truncated {
        s.push_str(STREAM_TRUNCATED_SUFFIX);
    }
    s
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use harness_core::Content;
    use tokio_util::sync::CancellationToken;

    use super::*;

    async fn call_with_cancel(
        args: Value,
        cancel: CancellationToken,
    ) -> Result<Content, ToolError> {
        let Args { command, timeout_ms } = serde_json::from_value(args)
            .map_err(|e| ToolError::InvalidArguments { message: e.to_string() })?;
        let timeout_ms = timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS);
        if timeout_ms == 0 || timeout_ms > MAX_TIMEOUT_MS {
            return Err(ToolError::InvalidArguments {
                message: format!("timeout_ms must be in 1..={MAX_TIMEOUT_MS}, got {timeout_ms}",),
            });
        }
        run_bash(&command, Duration::from_millis(timeout_ms), cancel).await
    }

    async fn call(args: Value) -> Result<Content, ToolError> {
        call_with_cancel(args, CancellationToken::new()).await
    }

    fn structured(out: Content) -> Value {
        let mut s = String::new();
        for b in out {
            if let Some(t) = b.as_any().downcast_ref::<Text>() {
                s.push_str(&t.text);
            }
        }
        serde_json::from_str(&s).expect("parse structured json")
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
            ToolError::Cancelled { reason } => assert_eq!(reason, "cancelled"),
            other => panic!("expected Cancelled, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn missing_command_invalid_arguments() {
        let err = call(json!({})).await.expect_err("missing command");
        assert!(matches!(err, ToolError::InvalidArguments { .. }));
    }

    #[tokio::test]
    async fn timeout_above_cap_invalid_arguments() {
        let err = call(json!({
            "command": "echo hi",
            "timeout_ms": MAX_TIMEOUT_MS + 1,
        }))
        .await
        .expect_err("timeout above cap");
        assert!(matches!(err, ToolError::InvalidArguments { .. }));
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
