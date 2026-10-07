//! Pi 0.84.4's local tool contracts on the harness Tool interface.
//! These tools have the OS user's authority; their working directory is not a sandbox.
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::ffi::OsString;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::Weak;

use async_trait::async_trait;
use harness_core::Content;
use harness_core::Cx;
use harness_core::Tool;
use harness_core::text_content;
use serde_json::Value;
use serde_json::json;
use tokio_util::sync::CancellationToken;

mod bash;

mod diff;
mod edit;
mod images;
mod options;
mod paths;
pub use options::BashOptions;
pub use options::ImageOptions;
pub use options::LocalToolOptions;
pub use options::OutputLimits;
mod truncate;

pub struct Output {
    pub content: Content,
    pub details: Option<Value>,
}
struct Shared {
    options: LocalToolOptions,
    cwd: PathBuf,
    home: PathBuf,
    environment: BTreeMap<OsString, OsString>,
}

#[derive(Default)]
struct MutationQueues {
    registration: tokio::sync::Mutex<()>,
    queues: Mutex<HashMap<PathBuf, Weak<tokio::sync::Mutex<()>>>>,
}
fn mutation_queues() -> &'static MutationQueues {
    static QUEUES: OnceLock<MutationQueues> = OnceLock::new();
    QUEUES.get_or_init(MutationQueues::default)
}

pub struct LocalTool {
    name: String,
    description: String,
    schema: Value,
    shared: Arc<Shared>,
}

/// A shared working directory and file mutation queue for explicitly selected local tools.
pub struct LocalTools {
    tools: Vec<Arc<LocalTool>>,
}
impl LocalTools {
    pub fn new(cwd: impl Into<PathBuf>) -> Result<Self, String> {
        Self::with_options(cwd, LocalToolOptions::default())
    }
    pub fn with_options(
        cwd: impl Into<PathBuf>,
        options: LocalToolOptions,
    ) -> Result<Self, String> {
        options.validate()?;
        let cwd = cwd.into();
        if !cwd.is_absolute() {
            return Err("local tool working directory must be absolute".into());
        }
        let home = options
            .home
            .clone()
            .or_else(|| std::env::var_os("HOME").map(PathBuf::from))
            .unwrap_or_else(|| cwd.clone());
        let mut environment =
            options.environment.clone().unwrap_or_else(|| std::env::vars_os().collect());
        for name in &options.remove_env {
            environment.remove(name);
        }
        let shared = Arc::new(Shared { cwd, home, environment, options });
        let definitions: Vec<Value> =
            serde_json::from_str(include_str!("pi-schemas.json")).expect("embedded Pi schemas");
        let tools = definitions
            .into_iter()
            .map(|def| {
                let name = def["name"].as_str().expect("name").to_owned();
                let mut description = def["description"].as_str().expect("description").to_owned();
                let limits = if name == "bash" {
                    shared.options.bash_output
                } else {
                    shared.options.read_output
                };
                description = description
                    .replace("2000 lines", &format!("{} lines", limits.max_lines))
                    .replace("50KB", &format!("{}KB", limits.max_bytes as f64 / 1024.0));
                let mut schema = def["schema"].clone();
                if name == "bash" {
                    if let Some(timeout) = shared.options.bash.default_timeout {
                        let text = format!(
                            "Timeout in seconds (optional, default {})",
                            timeout.as_secs_f64()
                        );
                        schema["properties"]["timeout"]["description"] = json!(text);
                        description = description.replace(
                            "no default timeout",
                            &format!("default {} seconds", timeout.as_secs_f64()),
                        );
                    }
                }
                Arc::new(LocalTool { name, description, schema, shared: shared.clone() })
            })
            .collect();
        Ok(Self { tools })
    }
    pub fn read(&self) -> Arc<LocalTool> {
        self.tools[0].clone()
    }
    pub fn write(&self) -> Arc<LocalTool> {
        self.tools[1].clone()
    }
    pub fn edit(&self) -> Arc<LocalTool> {
        self.tools[2].clone()
    }
    pub fn bash(&self) -> Arc<LocalTool> {
        self.tools[3].clone()
    }
}
#[cfg(test)]
fn with_environment(
    cwd: PathBuf,
    home: PathBuf,
    environment: BTreeMap<OsString, OsString>,
) -> Vec<Arc<LocalTool>> {
    LocalTools::with_options(
        cwd,
        LocalToolOptions { home: Some(home), environment: Some(environment), ..Default::default() },
    )
    .unwrap()
    .tools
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
    pub async fn execute(&self, input: Value, cancel: CancellationToken) -> Result<Output, String> {
        if self.name == "bash" {
            let command = string(&input, "command")?;
            let (text, details) = bash::run(
                command,
                &self.shared.cwd,
                &self.shared.environment,
                number(&input, "timeout")?,
                cancel,
                &self.shared.options.bash,
                self.shared.options.bash_output,
            )
            .await?;
            return Ok(Output { content: text_content(text), details });
        }
        let input = if self.name == "edit" { edit::prepare(input) } else { input };
        let path = string(&input, "path")?.to_owned();
        let absolute = paths::resolve(&path, &self.shared.cwd, &self.shared.home)?;
        let name = self.name.clone();
        let options = self.shared.options.clone();
        let guard = if name != "read" {
            let registration = mutation_queues().registration.lock().await;
            let key = match tokio::fs::canonicalize(&absolute).await {
                Ok(p) => p,
                Err(e) if matches!(e.raw_os_error(), Some(libc::ENOENT) | Some(libc::ENOTDIR)) => {
                    absolute.clone()
                }
                Err(e) => return Err(paths::io_error(&e, "realpath", &absolute)),
            };
            let queue = {
                let mut queues = mutation_queues().queues.lock().map_err(|e| e.to_string())?;
                queues.retain(|_, v| v.strong_count() > 0);
                let queue = queues
                    .get(&key)
                    .and_then(Weak::upgrade)
                    .unwrap_or_else(|| Arc::new(tokio::sync::Mutex::new(())));
                queues.insert(key, Arc::downgrade(&queue));
                queue
            };
            // Register lock acquisition before allowing another same-file operation to enqueue.
            let queued = queue.lock_owned();
            tokio::pin!(queued);
            let immediate = std::future::poll_fn(|cx| {
                use std::future::Future;
                std::task::Poll::Ready(match queued.as_mut().poll(cx) {
                    std::task::Poll::Ready(guard) => Some(guard),
                    std::task::Poll::Pending => None,
                })
            })
            .await;
            drop(registration);
            let guard = match immediate {
                Some(guard) => guard,
                None => queued.await,
            };
            Some(guard)
        } else {
            None
        };
        let work = tokio::task::spawn_blocking(move || {
            // Own the mutation lock in the worker until even an uncancellable filesystem write
            // settles.
            let _guard = guard;
            aborted(&cancel)?;
            match name.as_str() {
                "read" => {
                    let absolute = paths::read_variant(absolute);
                    let bytes = std::fs::read(&absolute)
                        .map_err(|e| paths::io_error(&e, "open", &absolute))?;
                    aborted(&cancel)?;
                    if let Some(mime) = images::mime(&bytes) {
                        let content = images::read(&bytes, mime, &options.images);
                        aborted(&cancel)?;
                        return Ok(Output { content, details: None });
                    }
                    let text = String::from_utf8_lossy(&bytes);
                    let (text, details) = truncate::read_page(
                        &text,
                        &path,
                        number(&input, "offset")?,
                        number(&input, "limit")?,
                        options.read_output,
                    )?;
                    Ok(Output {
                        content: text_content(text),
                        details: details.map(|t| json!({"truncation":t})),
                    })
                }
                "write" => {
                    let content = string(&input, "content")?;
                    let parent = absolute.parent().unwrap_or(Path::new("/"));
                    std::fs::create_dir_all(parent)
                        .map_err(|e| paths::io_error(&e, "mkdir", parent))?;
                    aborted(&cancel)?;
                    std::fs::write(&absolute, content)
                        .map_err(|e| paths::io_error(&e, "open", &absolute))?;
                    aborted(&cancel)?;
                    Ok(Output {
                        content: text_content(format!(
                            "Successfully wrote {} bytes to {path}",
                            content.encode_utf16().count()
                        )),
                        details: None,
                    })
                }
                "edit" => {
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
                    let bytes = std::fs::read(&absolute)
                        .map_err(|e| paths::io_error(&e, "open", &absolute))?;
                    aborted(&cancel)?;
                    let (final_text, old, new) =
                        edit::apply(&String::from_utf8_lossy(&bytes), &edits, &path)?;
                    aborted(&cancel)?;
                    std::fs::write(&absolute, final_text)
                        .map_err(|e| paths::io_error(&e, "open", &absolute))?;
                    aborted(&cancel)?;
                    Ok(Output {
                        content: text_content(format!(
                            "Successfully replaced {} block(s) in {path}.",
                            edits.len()
                        )),
                        details: Some(diff::details(&path, &old, &new)),
                    })
                }
                _ => Err("Unknown local tool".into()),
            }
        });
        work.await.map_err(|e| e.to_string())?
    }
}
fn access_edit(absolute: &Path, path: &str) -> Result<(), String> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(absolute.as_os_str().as_bytes()).map_err(|e| e.to_string())?;
    // SAFETY: c is a valid NUL-terminated path and access does not retain it.
    if unsafe { libc::access(c.as_ptr(), libc::R_OK | libc::W_OK) } == 0 {
        return Ok(());
    }
    let error = std::io::Error::last_os_error();
    let code = match error.raw_os_error() {
        Some(libc::ENOENT) => "ENOENT",
        Some(libc::EACCES) => "EACCES",
        Some(libc::ENOTDIR) => "ENOTDIR",
        Some(libc::EPERM) => "EPERM",
        _ => "EIO",
    };
    Err(format!("Could not edit file: {path}. Error code: {code}."))
}
#[async_trait]
impl Tool for LocalTool {
    fn name(&self) -> &str {
        &self.name
    }
    fn description(&self) -> &str {
        &self.description
    }
    fn schema(&self) -> Value {
        self.schema.clone()
    }
    async fn call(&self, input: Value, cx: Cx) -> harness_core::Result<Content> {
        self.execute(input, cx.cancel_token())
            .await
            .map(|o| o.content)
            .map_err(harness_core::Error::Tool)
    }
}

#[cfg(test)]
mod tests;
