//! A line diff for showing the judge what a write changes.

use crate::clip;

/// Above this many line pairs, the diff shows the whole of both texts instead.
const MAX_CELLS: usize = 4_000_000;

/// `old` to `new` as a line diff: removed lines marked `-`, added `+`, and kept ones ` `, with
/// long runs of kept lines elided.
pub(crate) fn diff(old: &str, new: &str) -> String {
    let (a, b): (Vec<&str>, Vec<&str>) = (old.lines().collect(), new.lines().collect());
    if a.len() * b.len() > MAX_CELLS {
        return format!(
            "-{}\n+{}\n",
            clip(old).replace('\n', "\n-"),
            clip(new).replace('\n', "\n+")
        );
    }
    let mut common = vec![vec![0u32; b.len() + 1]; a.len() + 1];
    for i in (0..a.len()).rev() {
        for j in (0..b.len()).rev() {
            common[i][j] = if a[i] == b[j] {
                common[i + 1][j + 1] + 1
            } else {
                common[i + 1][j].max(common[i][j + 1])
            };
        }
    }
    let (mut i, mut j, mut lines) = (0, 0, Vec::new());
    while i < a.len() || j < b.len() {
        if i < a.len() && j < b.len() && a[i] == b[j] {
            lines.push(format!(" {}", a[i]));
            (i, j) = (i + 1, j + 1);
        } else if i < a.len() && (j == b.len() || common[i + 1][j] >= common[i][j + 1]) {
            lines.push(format!("-{}", a[i]));
            i += 1;
        } else {
            lines.push(format!("+{}", b[j]));
            j += 1;
        }
    }
    let mut out = String::new();
    for (k, line) in lines.iter().enumerate() {
        let near = |d: usize| lines.get(d).is_some_and(|l| !l.starts_with(' '));
        let shown = !line.starts_with(' ') || (k.saturating_sub(2)..=k + 2).any(near);
        if shown {
            out.push_str(line);
            out.push('\n');
        } else if !out.ends_with(" …\n") {
            out.push_str(" …\n");
        }
    }
    clip(&out).to_string()
}
