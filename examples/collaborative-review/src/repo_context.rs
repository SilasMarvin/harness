use std::path::Path;
use std::process::Command;

pub struct RepoContext {
    pub diff: String,
    /// Absolute paths to dirty files (empty if not a git repo).
    pub paths: Vec<String>,
}

/// What is dirty in the repository that `dir` is in.
pub fn load(dir: &Path) -> RepoContext {
    let Some(root) = git(dir, &["rev-parse", "--show-toplevel"]) else {
        return RepoContext { diff: String::new(), paths: Vec::new() };
    };
    let root = root.trim_end_matches('\n');
    let diff = git(dir, &["diff", "--no-color", "--no-ext-diff", "--no-relative"]);
    let diff = diff.unwrap_or_default().trim().to_string();
    // Without `-z` git quotes and escapes a name that is not plain ASCII.
    let names = git(dir, &["diff", "--name-only", "--no-relative", "-z"]).unwrap_or_default();
    let paths = names.split_terminator('\0').map(|p| format!("{root}/{p}")).collect();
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

fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).current_dir(dir).output().ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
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

    #[test]
    fn dirty_files_are_named_as_they_are_on_disk() {
        let repo = tempfile::tempdir().unwrap();
        let root = repo.path().canonicalize().unwrap();
        let names = [" leading space", "a \"quoted\" name", "größe.txt"];
        let write = |text: &str| names.map(|name| std::fs::write(root.join(name), text).unwrap());
        write("one\n");
        for args in [["init", "-q"], ["add", "-A"]] {
            assert!(git(&root, &args).is_some());
        }
        write("two\n");
        let context = load(&root);
        assert_eq!(context.paths, names.map(|name| format!("{}/{name}", root.display())));
        assert!(context.diff.contains("+two"));

        let below = root.join("below");
        std::fs::create_dir(&below).unwrap();
        for args in [["config", "diff.external", "false"], ["config", "diff.relative", "true"]] {
            assert!(git(&root, &args).is_some());
        }
        let configured = load(&below);
        assert_eq!((configured.paths, configured.diff), (context.paths, context.diff));
    }
}
