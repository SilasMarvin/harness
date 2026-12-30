//! Read-only engineers who answer a question about a directory: `read_file` and `search`, no
//! shell and no edits.

use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use harness_core::Agent;
use harness_core::Cx;
use harness_core::Error;
use harness_core::Result;
use harness_core::Tool;
use harness_core::ToolError;
use harness_middleware::TurnLimit;
use harness_middleware::TurnWarning;
use harness_policies::Chat;
use harness_tools::ReadFileOptions;
use harness_tools::ReadFileTool;
use schemars::JsonSchema;
use serde::Deserialize;

use crate::Seat;
use crate::turns;

pub const ROLE: &str = "Answer from the code, not from guesses: read what you need, cite file:line \
                        for each claim, and keep your answer under 200 words.";

const MAX_TURNS: u32 = 20;
const SEARCH_MAX: usize = 12_000;
const SKIP: [&str; 3] = ["target", "node_modules", "__pycache__"];

/// The template for sub-agent `i`: `eng-{i+1}` on `seats[i]`, reading `root`, with `role` in its
/// instructions.
pub fn subagent(
    root: PathBuf,
    role: String,
    seats: Vec<Seat>,
) -> impl Fn(usize) -> Result<Agent> + Send + Sync {
    move |i| {
        let seat = &seats[i % seats.len()];
        let instructions = format!(
            "You are eng-{}, one of {} engineers given the same message independently. The \
             repository is at {}. You have read_file and search (list files, or find lines \
             containing a text); you cannot run or change anything. A lead combines your reply \
             with the others'. Nobody will answer questions.\n\n{role}",
            i + 1,
            seats.len(),
            root.display(),
        );
        let read = ReadFileTool::new(&root, ReadFileOptions::default())
            .map_err(|e| Error::Failed(e.to_string()))?;
        Ok(Agent::new(seat.provider.clone(), Arc::new(Chat::new(turns())))
            .name(format!("eng-{}", i + 1))
            .instructions(instructions)
            .params(seat.params.clone())
            .tool(Arc::new(read))
            .tool(Arc::new(Search(root.clone())))
            .layer_model(Arc::new(TurnLimit::new(MAX_TURNS)))
            .layer_context(Arc::new(TurnWarning::new(MAX_TURNS, 3, |left| {
                format!("{left} turns left: stop reading and answer.")
            }))))
    }
}

#[derive(Deserialize, JsonSchema)]
pub struct SearchInput {
    /// Text to find, matched case-sensitively within a line. Omit it to list files.
    pattern: Option<String>,
    /// A file or directory under the repository; the whole repository when omitted.
    path: Option<String>,
}

/// Lists files under the root, or the lines containing a text as `file:line: text`.
struct Search(PathBuf);

impl Tool for Search {
    type Input = SearchInput;
    type Output = String;

    fn name(&self) -> &str {
        "search"
    }

    fn description(&self) -> &str {
        "List the files under a path, or, with `pattern`, the lines containing it as \
         `file:line: text`. Skips hidden directories."
    }

    async fn call(&self, input: SearchInput, _cx: Cx) -> Result<String, ToolError> {
        let path = Path::new(input.path.as_deref().unwrap_or_default());
        let path = path.strip_prefix(&self.0).unwrap_or(path);
        let normal = |c: Component| matches!(c, Component::Normal(_) | Component::CurDir);
        if !path.components().all(normal) {
            return Err(ToolError::message("path must be under the repository, without `..`"));
        }
        let mut files = Vec::new();
        walk(&self.0.join(path), &mut files);
        files.sort();
        let mut out = String::new();
        for file in files {
            let name = file.strip_prefix(&self.0).unwrap_or(&file).display().to_string();
            if let Some(pattern) = input.pattern.as_deref().filter(|p| !p.is_empty()) {
                let text = std::fs::read_to_string(&file).unwrap_or_default();
                for (n, line) in text.lines().enumerate().filter(|(_, l)| l.contains(pattern)) {
                    out += &format!("{name}:{}: {}\n", n + 1, line.trim());
                }
            } else {
                out += &format!("{name}\n");
            }
            if out.len() > SEARCH_MAX {
                let cut = &out[..out.floor_char_boundary(SEARCH_MAX)];
                return Ok(format!("{cut}\n… (cut; narrow the path or pattern)"));
            }
        }
        Ok(if out.is_empty() { "nothing found".into() } else { out })
    }
}

/// Every file under `path`, or `path` itself when it is a file, skipping hidden entries.
fn walk(path: &Path, files: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(path) else {
        if path.is_file() {
            files.push(path.to_path_buf());
        }
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with('.') && !SKIP.contains(&name.as_str()) {
            walk(&entry.path(), files);
        }
    }
}
