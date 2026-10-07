//! Pi 0.84.4's local tool contracts on the harness Tool interface.
//! Ported from earendil-works/pi b79e4cc834970cca69daebffab7df1da7d1e52c4; see LICENSE.pi.
//! These tools have the OS user's authority; their working directory is not a sandbox.
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::Path;
use std::path::PathBuf;
#[cfg(test)]
use std::sync::Arc;

use async_trait::async_trait;
use harness_core::Content;
use harness_core::Cx;
use harness_core::Tool;
use harness_core::text_content;
use serde_json::Value;
use serde_json::json;
use tokio_util::sync::CancellationToken;

mod bash;

mod edit;
mod images;
mod mutation;
pub(crate) mod options;
mod paths;
pub use options::BashOptions;
pub use options::FileOptions;
pub use options::ImageOptions;
use options::LocalToolOptions;
pub use options::OutputLimits;
pub use options::ReadFileOptions;
mod truncate;

pub(crate) struct LocalTool {
    description: String,
    schema: Value,
    options: LocalToolOptions,
    cwd: PathBuf,
    home: PathBuf,
    environment: BTreeMap<OsString, OsString>,
}

impl LocalTool {
    pub(crate) fn new(cwd: PathBuf, options: LocalToolOptions) -> Result<Self, String> {
        options.validate()?;
        let name = options.name();
        if !cwd.is_absolute() {
            return Err("local tool working directory must be absolute".into());
        }
        let home = options
            .files()
            .and_then(|files| files.home.clone())
            .or_else(|| std::env::var_os("HOME").map(PathBuf::from))
            .unwrap_or_else(|| cwd.clone());
        let environment = if let LocalToolOptions::Bash(bash) = &options {
            let mut environment =
                bash.environment.clone().unwrap_or_else(|| std::env::vars_os().collect());
            for name in &bash.remove_env {
                environment.remove(name);
            }
            environment
        } else {
            BTreeMap::new()
        };
        let definitions: Vec<Value> =
            serde_json::from_str(include_str!("pi-schemas.json")).expect("embedded tool schemas");
        let def =
            definitions.into_iter().find(|def| def["name"] == name).expect("builtin tool name");
        let limits = options.output();
        let mut description = def["description"]
            .as_str()
            .expect("description")
            .to_owned()
            .replace("2000 lines", &format!("{} lines", limits.max_lines))
            .replace("50KB", &format!("{}KB", limits.max_bytes as f64 / 1024.0));
        let mut schema = def["schema"].clone();
        if let LocalToolOptions::Bash(bash) = &options
            && let Some(timeout) = bash.default_timeout
        {
            let note = format!("Timeout in seconds (optional, default {})", timeout.as_secs_f64());
            schema["properties"]["timeout"]["description"] = json!(note);
            description.push_str(&format!(" Default timeout: {} seconds.", timeout.as_secs_f64()));
        }
        Ok(Self { description, schema, options, cwd, home, environment })
    }
}
#[cfg(test)]
fn with_environment(
    cwd: PathBuf,
    home: PathBuf,
    environment: BTreeMap<OsString, OsString>,
) -> Vec<Arc<LocalTool>> {
    let files = FileOptions { home: Some(home) };
    [
        LocalToolOptions::Read(ReadFileOptions { files: files.clone(), ..Default::default() }),
        LocalToolOptions::Write(files.clone()),
        LocalToolOptions::Edit(files),
        LocalToolOptions::Bash(BashOptions {
            environment: Some(environment),
            ..Default::default()
        }),
    ]
    .into_iter()
    .map(|options| Arc::new(LocalTool::new(cwd.clone(), options).unwrap()))
    .collect()
}

fn string<'a>(input: &'a Value, name: &str) -> Result<&'a str, String> {
    input
        .get(name)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("Invalid argument: {name} must be a string"))
}
fn number(input: &Value, name: &str) -> Result<Option<f64>, String> {
    match input.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => {
            v.as_f64().map(Some).ok_or_else(|| format!("Invalid argument: {name} must be a number"))
        }
    }
}
fn aborted(cancel: &CancellationToken) -> Result<(), String> {
    if cancel.is_cancelled() { Err("Operation aborted".into()) } else { Ok(()) }
}

impl LocalTool {
    pub async fn execute(
        &self,
        input: Value,
        cancel: CancellationToken,
    ) -> Result<Content, String> {
        if let LocalToolOptions::Bash(options) = &self.options {
            let command = string(&input, "command")?;
            let text = bash::run(
                command,
                &self.cwd,
                &self.environment,
                number(&input, "timeout")?,
                cancel,
                options,
            )
            .await?;
            return Ok(text_content(text));
        }
        let input = if matches!(self.options, LocalToolOptions::Edit(_)) {
            edit::prepare(input)
        } else {
            input
        };
        let path = string(&input, "path")?.to_owned();
        let absolute = paths::resolve(&path, &self.cwd, &self.home)?;
        let options = self.options.clone();
        let guard = if matches!(options, LocalToolOptions::Write(_) | LocalToolOptions::Edit(_)) {
            let guard = mutation::lock(&absolute, &cancel).await?;
            Some(guard)
        } else {
            None
        };
        let work = tokio::task::spawn_blocking(move || {
            // Own the mutation lock in the worker until even an uncancellable filesystem write
            // settles.
            let _guard = guard;
            aborted(&cancel)?;
            match options {
                LocalToolOptions::Read(options) => {
                    let absolute = paths::read_variant(absolute);
                    paths::access(&absolute, false)
                        .map_err(|e| paths::io_error(&e, "access", &absolute))?;
                    let bytes = paths::read(&absolute)?;
                    aborted(&cancel)?;
                    if let Some(mime) = images::mime(&bytes) {
                        let content = images::read(&bytes, mime, &options.images);
                        aborted(&cancel)?;
                        return Ok(content);
                    }
                    let text = String::from_utf8_lossy(&bytes);
                    let text = truncate::read_page(
                        &text,
                        &path,
                        number(&input, "offset")?,
                        number(&input, "limit")?,
                        options.output,
                    )?;
                    Ok(text_content(text))
                }
                LocalToolOptions::Write(_) => {
                    let content = string(&input, "content")?;
                    let parent = absolute.parent().unwrap_or(Path::new("/"));
                    std::fs::create_dir_all(parent)
                        .map_err(|e| paths::io_error(&e, "mkdir", parent))?;
                    aborted(&cancel)?;
                    std::fs::write(&absolute, content)
                        .map_err(|e| paths::io_error(&e, "open", &absolute))?;
                    aborted(&cancel)?;
                    Ok(text_content(format!(
                        "Successfully wrote {} bytes to {path}",
                        content.encode_utf16().count()
                    )))
                }
                LocalToolOptions::Edit(_) => {
                    let edits: Vec<edit::Edit> = serde_json::from_value(
                        input.get("edits").cloned().unwrap_or(Value::Null),
                    )
                    .map_err(|_| {
                        "Edit tool input is invalid. edits must contain at least one replacement."
                            .to_string()
                    })?;
                    if edits.is_empty() {
                        return Err("Edit tool input is invalid. edits must contain at least one replacement.".into());
                    }
                    access_edit(&absolute, &path)?;
                    aborted(&cancel)?;
                    let bytes = paths::read(&absolute)?;
                    aborted(&cancel)?;
                    let final_text = edit::apply(&String::from_utf8_lossy(&bytes), &edits, &path)?;
                    aborted(&cancel)?;
                    std::fs::write(&absolute, final_text)
                        .map_err(|e| paths::io_error(&e, "open", &absolute))?;
                    aborted(&cancel)?;
                    Ok(text_content(format!(
                        "Successfully replaced {} block(s) in {path}.",
                        edits.len()
                    )))
                }
                LocalToolOptions::Bash(_) => unreachable!("Bash runs asynchronously"),
            }
        });
        work.await.map_err(|e| e.to_string())?
    }
}
fn access_edit(absolute: &Path, path: &str) -> Result<(), String> {
    paths::access(absolute, true).map_err(|error| {
        let code = paths::error_code(&error);
        format!("Could not edit file: {path}. Error code: {code}.")
    })
}
#[async_trait]
impl Tool for LocalTool {
    fn name(&self) -> &str {
        self.options.name()
    }
    fn description(&self) -> &str {
        &self.description
    }
    fn schema(&self) -> Value {
        self.schema.clone()
    }
    async fn call(&self, input: Value, cx: Cx) -> harness_core::Result<Content> {
        self.execute(input, cx.cancel_token()).await.map_err(harness_core::Error::Tool)
    }
}

#[cfg(all(test, unix))]
mod tests;
