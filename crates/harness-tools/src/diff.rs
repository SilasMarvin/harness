//! Unified diffs, as `edit` and `write_file` return them.

/// A unified diff from `old` to `new`, line by line, with both sides labelled `label`. Empty when
/// `old` and `new` are equal.
pub fn unified_diff(label: &str, old: &str, new: &str) -> String {
    similar::TextDiff::from_lines(old, new).unified_diff().header(label, label).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_both_sides_and_is_empty_without_changes() {
        assert_eq!(unified_diff("f", "a\n", "a\n"), "");
        assert_eq!(unified_diff("f", "", "a\n"), "--- f\n+++ f\n@@ -0,0 +1 @@\n+a\n");
    }
}
