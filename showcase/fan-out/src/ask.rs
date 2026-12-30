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
         `file:line: text`. Skips hidden files and directories, and symbolic links."
    }

    async fn call(&self, input: SearchInput, _cx: Cx) -> Result<String, ToolError> {
        let path = Path::new(input.path.as_deref().unwrap_or_default());
        let path = path.strip_prefix(&self.0).unwrap_or(path);
        let normal = |c: Component| matches!(c, Component::Normal(_) | Component::CurDir);
        if !path.components().all(normal) {
            return Err(ToolError::message("path must be under the repository, without `..`"));
        }
        let path = self.0.join(path);
        // A link in the path leads out as `..` does.
        let inside = path.canonicalize().ok().zip(self.0.canonicalize().ok());
        if inside.is_some_and(|(path, root)| !path.starts_with(root)) {
            return Err(ToolError::message("path is a link to a place outside the repository"));
        }
        let mut files = Vec::new();
        walk(&path, &mut files);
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

/// Every file under `path`, or `path` itself when it is a file, skipping hidden entries and the
/// symbolic links under `path`, which may lead out of it or back into it.
fn walk(path: &Path, files: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(path) else {
        if path.is_file() {
            files.push(path.to_path_buf());
        }
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let link = entry.file_type().is_ok_and(|kind| kind.is_symlink());
        if !link && !name.starts_with('.') && !SKIP.contains(&name.as_str()) {
            walk(&entry.path(), files);
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::symlink;

    use harness_core::Harness;
    use harness_core::NoopJournal;

    use super::*;

    #[tokio::test]
    async fn search_stays_in_the_repository_and_ends_where_links_lead_out_or_back() {
        let dir = tempfile::tempdir().unwrap();
        let (root, outside) = (dir.path().join("repo"), dir.path().join("outside"));
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(root.join("src/a.txt"), "found\n").unwrap();
        std::fs::write(outside.join("b.txt"), "found\n").unwrap();
        symlink(&outside, root.join("out")).unwrap();
        symlink(outside.join("b.txt"), root.join("b.txt")).unwrap();
        symlink(&root, root.join("src/back")).unwrap();

        let harness = Harness::builder(Arc::new(NoopJournal)).build();
        let search = |pattern: Option<&str>, path: Option<&str>| {
            let [pattern, path] = [pattern, path].map(|s| s.map(str::to_string));
            let (search, cx) = (Search(root.clone()), Cx::for_test(&harness));
            async move { search.call(SearchInput { pattern, path }, cx).await }
        };
        assert_eq!(search(None, None).await.unwrap(), "src/a.txt\n");
        assert_eq!(search(Some("found"), None).await.unwrap(), "src/a.txt:1: found\n");
        for link in ["out", "out/b.txt", "b.txt"] {
            let error = search(None, Some(link)).await.unwrap_err();
            assert!(error.to_string().contains("outside"), "{error}");
        }
        harness.shutdown().await;
    }
}
