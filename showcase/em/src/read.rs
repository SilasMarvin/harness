use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;

use harness_core::Cx;
use harness_core::Error;
use harness_core::Tool;
use harness_core::ToolError;
use schemars::JsonSchema;
use serde::Deserialize;

const OUTPUT_MAX: usize = 16_000;
/// Keeps git from escaping the names of files that are not plain ASCII.
pub(crate) const NAMES: &str = "core.quotePath=false";
const TIMEOUT: Duration = Duration::from_secs(600);

/// What a process left behind.
pub(crate) struct Ran {
    /// The exit code; -1 for a process a signal ended.
    pub(crate) code: i32,
    pub(crate) stdout: String,
    pub(crate) stderr: String,
}

/// Run `program` with `args` in `dir`, no shell between. The process is killed when the call is
/// cancelled or after ten minutes.
pub(crate) async fn run(
    dir: &Path,
    program: &str,
    args: &[&str],
    cx: &Cx,
) -> Result<Ran, ToolError> {
    let mut command = tokio::process::Command::new(program);
    let output = command.args(args).current_dir(dir).kill_on_drop(true).output();
    let cancel = cx.cancel_token();
    let out = tokio::select! {
        out = tokio::time::timeout(TIMEOUT, output) => out
            .map_err(|_| ToolError::message(format!("{program} timed out")))?
            .map_err(|e| ToolError::message(format!("{program}: {e}")))?,
        () = cancel.cancelled() => return Err(Error::Cancelled.into()),
    };
    Ok(Ran {
        code: out.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    })
}

/// `text` cut to `max` bytes on a character boundary.
pub(crate) fn clip(text: &str, max: usize) -> String {
    match text.char_indices().find(|(i, _)| *i >= max) {
        Some((cut, _)) => format!("{}\n… (cut)", &text[..cut]),
        None => text.to_string(),
    }
}

/// What `grep` takes.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct GrepInput {
    /// An extended regular expression, matched against each line.
    pub pattern: String,
    /// A file or directory in the repository to search; the whole repository when omitted.
    pub path: Option<String>,
}

/// `grep`: `git grep` over tracked and untracked files that are not ignored.
pub struct GrepTool(pub PathBuf);

impl Tool for GrepTool {
    type Input = GrepInput;
    type Output = String;

    fn name(&self) -> &str {
        "grep"
    }

    fn description(&self) -> &str {
        "Search the repository's files for a regular expression; matching lines as \
         path:line:text."
    }

    async fn call(&self, input: GrepInput, cx: Cx) -> Result<String, ToolError> {
        let path = input.path.as_deref().unwrap_or(".");
        let grep = ["-c", NAMES, "grep", "-n", "-I", "--untracked"];
        // Whatever the user's own configuration says.
        let plain = ["--no-color", "--no-column", "--no-full-name", "--no-recurse-submodules"];
        let args = [&grep[..], &plain, &["-E", "-e", &input.pattern, "--", path]].concat();
        let ran = run(&self.0, "git", &args, &cx).await?;
        match ran.code {
            0 => Ok(clip(&ran.stdout, OUTPUT_MAX)),
            1 => Ok("(no matches)".into()),
            _ => Err(ToolError::message(clip(&ran.stderr, OUTPUT_MAX))),
        }
    }
}

/// What `list` takes.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct ListInput {
    /// A directory in the repository; the whole repository when omitted.
    pub path: Option<String>,
}

/// `list`: the repository's files, tracked and untracked, that are not ignored.
pub struct ListTool(pub PathBuf);

impl Tool for ListTool {
    type Input = ListInput;
    type Output = String;

    fn name(&self) -> &str {
        "list"
    }

    fn description(&self) -> &str {
        "List the repository's files under a directory, one path per line."
    }

    async fn call(&self, input: ListInput, cx: Cx) -> Result<String, ToolError> {
        let path = input.path.as_deref().unwrap_or(".");
        let args =
            ["-c", NAMES, "ls-files", "--cached", "--others", "--exclude-standard", "--", path];
        let ran = run(&self.0, "git", &args, &cx).await?;
        match ran.code {
            0 if ran.stdout.is_empty() => Ok("(no files)".into()),
            0 => Ok(clip(&ran.stdout, OUTPUT_MAX)),
            _ => Err(ToolError::message(clip(&ran.stderr, OUTPUT_MAX))),
        }
    }
}
