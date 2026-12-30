//! Unified diffs, as `edit` and `write_file` return them.

use std::time::Duration;

/// How long to look for a small diff. Comparing two large files with many repeated lines takes
/// time quadratic in their length.
const TIMEOUT: Duration = Duration::from_secs(2);

/// The most bytes of a diff the model is shown, excluding the truncation notice.
const MAX_SHOWN_BYTES: usize = 64 * 1024;

/// Ends a diff cut at [`MAX_SHOWN_BYTES`].
const TRUNCATED: &str = "… [diff truncated]\n";

/// A unified diff from `old` to `new`, line by line, with both sides labelled `label`. Empty when
/// `old` and `new` are equal. A pair of large files that takes more than about two seconds to
/// compare gets a longer diff than it needs, whose lines that were not compared are all replaced.
pub fn unified_diff(label: &str, old: &str, new: &str) -> String {
    diff_within(TIMEOUT, label, old, new)
}

fn diff_within(timeout: Duration, label: &str, old: &str, new: &str) -> String {
    // As in `patch`, only `\n` ends a line. `similar` splits and prints text as if a lone `\r`
    // ended one too.
    let old: Vec<&str> = old.split_inclusive('\n').collect();
    let new: Vec<&str> = new.split_inclusive('\n').collect();
    let diff = similar::TextDiff::configure().timeout(timeout).diff_slices(&old, &new);
    let mut out = String::new();
    for hunk in diff.unified_diff().iter_hunks() {
        if out.is_empty() {
            out = format!("--- {label}\n+++ {label}\n");
        }
        out += &format!("{}\n", hunk.header());
        for change in hunk.iter_changes() {
            out += &change.tag().to_string();
            out += change.value();
            if !change.value().ends_with('\n') {
                out += "\n\\ No newline at end of file\n";
            }
        }
    }
    out
}

/// `diff` as a tool returns it: whole when it is at most [`MAX_SHOWN_BYTES`], otherwise its first
/// lines that fit and a notice that the rest is left out.
pub(crate) fn shown(mut diff: String) -> String {
    if diff.len() > MAX_SHOWN_BYTES {
        let end = diff.as_bytes()[..MAX_SHOWN_BYTES].iter().rposition(|&b| b == b'\n');
        diff.truncate(end.map_or(0, |newline| newline + 1));
        diff.push_str(TRUNCATED);
    }
    diff
}

#[cfg(test)]
mod tests {
    use hegel::generators as gs;

    use super::*;

    /// `old` as `patch` would change it with `diff`, checking every line the diff says it holds.
    fn patched(diff: &str, old: &str) -> String {
        let old: Vec<&str> = old.split_inclusive('\n').collect();
        let (mut at, mut new) = (0, String::new());
        let mut lines = diff.split_inclusive('\n').skip(2).peekable();
        while let Some(line) = lines.next() {
            if let Some(hunk) = line.strip_prefix("@@ -") {
                let range = hunk.split(' ').next().unwrap();
                let (start, len) = range.split_once(',').unwrap_or((range, "1"));
                // An empty range names the line before it.
                let start = start.parse::<usize>().unwrap() - usize::from(len != "0");
                new.extend(old[at..start].iter().copied());
                at = start;
                continue;
            }
            let (tag, mut text) = line.split_at(1);
            if lines.next_if(|next| next.starts_with('\\')).is_some() {
                text = text.strip_suffix('\n').unwrap();
            }
            if tag != "+" {
                assert_eq!(old[at], text, "{diff}");
                at += 1;
            }
            if tag != "-" {
                new.push_str(text);
            }
        }
        new.extend(old[at..].iter().copied());
        new
    }

    #[test]
    fn labels_both_sides_and_is_empty_without_changes() {
        assert_eq!(unified_diff("f", "a\n", "a\n"), "");
        assert_eq!(unified_diff("f", "", "a\n"), "--- f\n+++ f\n@@ -0,0 +1 @@\n+a\n");
    }

    #[hegel::test(test_cases = 1000)]
    fn patching_the_old_text_with_a_diff_gives_the_new_text(tc: hegel::TestCase) {
        let lines = || {
            let line = gs::sampled_from(vec![
                "a",
                "b",
                "c",
                "",
                "-x",
                "+x",
                "@@ -1 +1 @@",
                "\\",
                "é\r",
                "a\rb",
            ]);
            gs::vecs(line).max_size(30)
        };
        let ending = |tc: &hegel::TestCase| if tc.draw(gs::booleans()) { "\n" } else { "" };
        let old = tc.draw(lines()).join("\n") + ending(&tc);
        let new = tc.draw(lines()).join("\n") + ending(&tc);
        // Out of time from the start, a diff is still correct.
        for timeout in [TIMEOUT, Duration::ZERO] {
            let diff = diff_within(timeout, "f", &old, &new);
            assert_eq!(diff.is_empty(), old == new);
            assert_eq!(patched(&diff, &old), new, "{diff}");
        }
    }

    #[test]
    fn a_long_diff_is_cut_after_a_line() {
        let short = "+é\n".repeat(10);
        assert_eq!(shown(short.clone()), short);
        let cut = shown("+é\n".repeat(MAX_SHOWN_BYTES));
        let kept = cut.strip_suffix(TRUNCATED).unwrap();
        assert!(kept.len() <= MAX_SHOWN_BYTES && kept.len() > MAX_SHOWN_BYTES - 4);
        assert!(kept.ends_with("+é\n"));
        assert_eq!(shown("é".repeat(MAX_SHOWN_BYTES)), TRUNCATED);
    }
}
