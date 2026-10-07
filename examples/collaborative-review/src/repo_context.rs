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
            let mut end = MAX;
            while !ctx.diff.is_char_boundary(end) {
                end -= 1;
            }
            out.push_str(&format!(
                "\n\nWorking-tree changes (git diff, truncated to {end} bytes):\n```\n{}\n... (truncated, total {} bytes)\n```",
                &ctx.diff[..end],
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncated_diff_ends_at_a_utf8_boundary() {
        let prefix = "x".repeat(31_999);
        let ctx = RepoContext { diff: format!("{prefix}…more"), paths: Vec::new() };
        let rendered = render(&ctx);
        assert!(rendered.contains("truncated to 31999 bytes"));
        assert!(rendered.contains(&format!("```\n{prefix}\n... (truncated")));
        assert!(!rendered.contains('…'));
    }
}
