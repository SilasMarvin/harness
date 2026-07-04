use std::process::Command;

pub struct RepoContext {
    pub diff: String,
    /// Absolute paths to dirty files (empty if not a git repo).
    pub paths: Vec<String>,
}

pub fn load() -> RepoContext {
    let Some(root) = git(&["rev-parse", "--show-toplevel"]) else {
        return RepoContext { diff: String::new(), paths: Vec::new() };
    };
    let diff = git(&["diff", "--no-color"]).unwrap_or_default();
    let names = git(&["diff", "--name-only"]).unwrap_or_default();
    let paths = names.lines().filter(|l| !l.is_empty()).map(|p| format!("{root}/{p}")).collect();
    RepoContext { diff, paths }
}

/// Render the repo context as a section to append to an agent kickoff.
pub fn render(ctx: &RepoContext) -> String {
    let mut out = String::new();
    if !ctx.paths.is_empty() {
        out.push_str("\n\nDirty files (absolute paths):\n");
        for p in &ctx.paths {
            out.push_str(&format!("- {p}\n"));
        }
    }
    if !ctx.diff.is_empty() {
        const MAX: usize = 32_000;
        if ctx.diff.len() > MAX {
            out.push_str(&format!(
                "\n\nWorking-tree changes (git diff, truncated to {MAX} bytes):\n```\n{}\n... (truncated, total {} bytes)\n```",
                &ctx.diff[..MAX],
                ctx.diff.len()
            ));
        } else {
            out.push_str(&format!("\n\nWorking-tree changes (git diff):\n```\n{}\n```", ctx.diff));
        }
    }
    out
}

fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}
