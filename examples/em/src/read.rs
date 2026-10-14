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
const TIMEOUT: Duration = Duration::from_secs(600);

/// Run `program` with `args` in `dir`, no shell between; its exit code and its stdout followed by
/// its stderr, cut to `max` bytes. The process is killed when the call is cancelled or after ten
/// minutes.
pub(crate) async fn run(
    dir: &Path,
    program: &str,
    args: &[&str],
    max: usize,
    cx: &Cx,
) -> Result<(i32, String), ToolError> {
    let mut command = tokio::process::Command::new(program);
    let output = command.args(args).current_dir(dir).kill_on_drop(true).output();
    let cancel = cx.cancel_token();
    let out = tokio::select! {
        out = tokio::time::timeout(TIMEOUT, output) => out
            .map_err(|_| ToolError::message(format!("{program} timed out")))?
            .map_err(|e| ToolError::message(format!("{program}: {e}")))?,
        () = cancel.cancelled() => return Err(Error::Cancelled.into()),
    };
    let text =
        format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    Ok((out.status.code().unwrap_or(-1), clip(&text, max)))
}

/// `text` cut to `max` bytes on a character boundary.
fn clip(text: &str, max: usize) -> String {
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
    /// A file or directory in the repository to search; the whole repository when empty.
    #[serde(default)]
    pub path: String,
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
        let path = if input.path.is_empty() { "." } else { &input.path };
        let args = ["grep", "-n", "-I", "--untracked", "-E", "-e", &input.pattern, "--", path];
        match run(&self.0, "git", &args, OUTPUT_MAX, &cx).await? {
            (0, matches) => Ok(matches),
            (1, _) => Ok("(no matches)".into()),
            (_, error) => Err(ToolError::message(error)),
        }
    }
}

/// What `list` takes.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct ListInput {
    /// A directory in the repository; the whole repository when empty.
    #[serde(default)]
    pub path: String,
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
        let path = if input.path.is_empty() { "." } else { &input.path };
        let args = ["ls-files", "--cached", "--others", "--exclude-standard", "--", path];
        match run(&self.0, "git", &args, OUTPUT_MAX, &cx).await? {
            (0, files) if files.is_empty() => Ok("(no files)".into()),
            (0, files) => Ok(files),
            (_, error) => Err(ToolError::message(error)),
        }
    }
}
