//! Batch matching adapted from Pi's edit-diff.ts; see THIRD_PARTY_NOTICES.
use std::ops::Range;

use harness_core::ToolError;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;
use unicode_normalization::UnicodeNormalization;

use crate::error::failed;

/// One replacement in an `edit` call.
#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Edit {
    /// Text to replace, copied exactly from the original file. Must identify one unique region
    /// without overlapping another edit.
    #[schemars(length(min = 1))]
    pub old_text: String,
    /// Replacement text; use an empty string to delete the matched text.
    pub new_text: String,
}

struct Replacement<'a> {
    edit_index: usize,
    range: Range<usize>,
    text: &'a str,
}

fn failure(kind: &str, message: impl Into<String>) -> ToolError {
    failed(json!({"kind": kind, "message": message.into()}))
}

fn lf(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

// ECMAScript trimEnd differs from Rust's whitespace definition at U+0085 and U+FEFF.
fn js_whitespace(ch: char) -> bool {
    matches!(ch, '\u{9}'..='\u{d}' | '\u{20}' | '\u{a0}' | '\u{1680}' |
        '\u{2000}'..='\u{200a}' | '\u{2028}' | '\u{2029}' | '\u{202f}' |
        '\u{205f}' | '\u{3000}' | '\u{feff}')
}

fn fuzzy(text: &str) -> String {
    text.nfkc()
        .collect::<String>()
        .split('\n')
        .map(|line| line.trim_end_matches(js_whitespace))
        .collect::<Vec<_>>()
        .join("\n")
        .chars()
        .map(|ch| match ch {
            '\u{2018}'..='\u{201b}' => '\'',
            '\u{201c}'..='\u{201f}' => '"',
            '\u{2010}'..='\u{2015}' | '\u{2212}' => '-',
            '\u{a0}' | '\u{2002}'..='\u{200a}' | '\u{202f}' | '\u{205f}' | '\u{3000}' => ' ',
            _ => ch,
        })
        .collect()
}

fn append(out: &mut String, text: &str, max_bytes: u64) -> Result<(), ToolError> {
    if (out.len() as u64).saturating_add(text.len() as u64) > max_bytes {
        return Err(failure("file_too_large", "Edited file exceeds the configured byte limit"));
    }
    out.push_str(text);
    Ok(())
}

fn replace_into(
    out: &mut String,
    base: &str,
    replacements: &[Replacement<'_>],
    region: Range<usize>,
    max_bytes: u64,
) -> Result<(), ToolError> {
    let mut cursor = region.start;
    for replacement in replacements {
        append(out, &base[cursor..replacement.range.start], max_bytes)?;
        append(out, replacement.text, max_bytes)?;
        cursor = replacement.range.end;
    }
    append(out, &base[cursor..region.end], max_bytes)
}

/// The contents `edit` writes when applying `edits` to a file holding `original`. Fails as the
/// `edit` call would, including when the result exceeds `max_bytes`.
pub fn apply_edits(original: &str, edits: &[Edit], max_bytes: u64) -> Result<String, ToolError> {
    if edits.is_empty() {
        return Err(failure("empty_edits", "edits must contain at least one replacement"));
    }
    let (bom, original) =
        original.strip_prefix('\u{feff}').map_or(("", original), |s| ("\u{feff}", s));
    let crlf = original.find("\r\n").is_some_and(|at| original.find('\n') == Some(at + 1));
    let original = lf(original);
    let edits: Vec<_> = edits
        .iter()
        .map(|edit| Edit { old_text: lf(&edit.old_text), new_text: lf(&edit.new_text) })
        .collect();
    for (i, edit) in edits.iter().enumerate() {
        if edit.old_text.is_empty() {
            return Err(failure(
                "empty_old_text",
                format!("edits[{i}].old_text must not be empty"),
            ));
        }
    }
    let normalized = fuzzy(&original);
    let needs_fuzzy = edits.iter().any(|edit| {
        !original.contains(&edit.old_text) && normalized.contains(&fuzzy(&edit.old_text))
    });
    let base = if needs_fuzzy { &normalized } else { &original };
    let mut replacements = Vec::with_capacity(edits.len());
    for (i, edit) in edits.iter().enumerate() {
        let needle = fuzzy(&edit.old_text);
        let matched = base
            .find(&edit.old_text)
            .map(|at| at..at + edit.old_text.len())
            .or_else(|| normalized.find(&needle).map(|at| at..at + needle.len()))
            .ok_or_else(|| {
                failure(
                    "text_not_found",
                    format!(
                        "Could not find edits[{i}].old_text; include exact whitespace and newlines"
                    ),
                )
            })?;
        // Pi counts normalized occurrences even when the initial match was exact.
        let occurrences = if needle.is_empty() {
            normalized.encode_utf16().count().saturating_sub(1)
        } else {
            normalized.matches(&needle).count()
        };
        if occurrences > 1 {
            return Err(failure(
                "multiple_matches",
                format!(
                    "edits[{i}].old_text matches {occurrences} regions; provide more context to make it unique"
                ),
            ));
        }
        replacements.push(Replacement { edit_index: i, range: matched, text: &edit.new_text });
    }
    replacements.sort_by_key(|r| r.range.start);
    for pair in replacements.windows(2) {
        if pair[0].range.end > pair[1].range.start {
            return Err(failure(
                "overlapping_edits",
                format!(
                    "edits[{}] and edits[{}] overlap; merge them or target disjoint regions",
                    pair[0].edit_index, pair[1].edit_index
                ),
            ));
        }
    }
    let mut updated = String::new();
    if needs_fuzzy {
        // Rewrite only touched whole lines from the normalized base. Unchanged lines stay intact.
        let original_lines: Vec<_> = original.split_inclusive('\n').collect();
        let mut at = 0;
        let lines: Vec<_> = base
            .split_inclusive('\n')
            .map(|line| {
                let start = at;
                at += line.len();
                start..at
            })
            .collect();
        if lines.len() != original_lines.len() {
            return Err(failure(
                "invalid_normalization",
                "Normalization changed the number of lines",
            ));
        }
        let mut groups: Vec<(Range<usize>, Range<usize>)> = Vec::new();
        for (i, replacement) in replacements.iter().enumerate() {
            let start =
                lines.iter().position(|line| line.contains(&replacement.range.start)).ok_or_else(
                    || failure("invalid_match", "Replacement is outside the original file"),
                )?;
            let end = lines[start..]
                .iter()
                .position(|line| line.end >= replacement.range.end)
                .map(|end| start + end + 1)
                .unwrap_or(lines.len());
            if let Some((region, members)) =
                groups.last_mut().filter(|(region, _)| start < region.end)
            {
                region.end = region.end.max(end);
                members.end = i + 1;
            } else {
                groups.push((start..end, i..i + 1));
            }
        }
        let mut line = 0;
        for (region, members) in groups {
            for original_line in &original_lines[line..region.start] {
                append(&mut updated, original_line, max_bytes)?;
            }
            replace_into(
                &mut updated,
                base,
                &replacements[members],
                lines[region.start].start..lines[region.end - 1].end,
                max_bytes,
            )?;
            line = region.end;
        }
        for original_line in &original_lines[line..] {
            append(&mut updated, original_line, max_bytes)?;
        }
    } else {
        replace_into(&mut updated, base, &replacements, 0..base.len(), max_bytes)?;
    }
    if updated == original {
        return Err(failure("no_changes", "The replacements produced identical content"));
    }
    let mut result = String::new();
    append(&mut result, bom, max_bytes)?;
    for chunk in updated.split_inclusive('\n') {
        if crlf && chunk.ends_with('\n') {
            append(&mut result, &chunk[..chunk.len() - 1], max_bytes)?;
            append(&mut result, "\r\n", max_bytes)?;
        } else {
            append(&mut result, chunk, max_bytes)?;
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edits(pairs: &[(&str, &str)]) -> Vec<Edit> {
        pairs
            .iter()
            .map(|&(old, new)| Edit { old_text: old.into(), new_text: new.into() })
            .collect()
    }

    fn apply(text: &str, pairs: &[(&str, &str)]) -> Result<String, ToolError> {
        apply_edits(text, &edits(pairs), 1024)
    }

    #[test]
    fn disjoint_edits_use_original_positions_in_either_order() {
        for pairs in [[("a", "bb"), ("b", "a")], [("b", "a"), ("a", "bb")]] {
            assert_eq!(apply("a\nb\n", &pairs).unwrap(), "bb\na\n");
        }
    }

    #[test]
    fn edits_cannot_target_text_created_by_an_earlier_edit() {
        assert!(
            apply("original", &[("original", "created"), ("created", "final")])
                .unwrap_err()
                .to_string()
                .contains("text_not_found")
        );
    }

    #[test]
    fn duplicates_nested_and_overlapping_regions_are_rejected() {
        for pairs in [
            vec![("abc", "X"), ("abc", "Y")],
            vec![("abc", "X"), ("bc", "Y")],
            vec![("ab", "X"), ("bc", "Y")],
        ] {
            assert!(apply("abcd", &pairs).unwrap_err().to_string().contains("overlapping_edits"));
        }
        assert!(
            apply("same same", &[("same", "x")])
                .unwrap_err()
                .to_string()
                .contains("multiple_matches")
        );
    }

    #[test]
    fn adjacent_replacements_and_deletions_are_allowed() {
        assert_eq!(apply("abcd", &[("ab", ""), ("cd", "xy")]).unwrap(), "xy");
    }

    #[test]
    fn no_op_is_rejected_only_when_the_whole_batch_is_unchanged() {
        assert_eq!(apply("ab", &[("a", "a"), ("b", "B")]).unwrap(), "aB");
        assert!(apply("ab", &[("a", "a")]).unwrap_err().to_string().contains("no_changes"));
        assert!(apply("ab", &[]).is_err());
        assert!(apply("ab", &[("", "x")]).unwrap_err().to_string().contains("empty_old_text"));
    }

    #[test]
    fn duplicate_counting_includes_fuzzy_equivalents_after_an_exact_match() {
        assert!(
            apply("\"x\"\n“x”", &[("\"x\"", "y")])
                .unwrap_err()
                .to_string()
                .contains("multiple_matches")
        );
    }

    #[test]
    fn fuzzy_edits_preserve_untouched_lines_and_rematch_exact_edits() {
        let text = "keep “quotes”  \n“one” and two  \nend　\n";
        assert_eq!(
            apply(text, &[("\"one\"", "1"), ("two", "2")]).unwrap(),
            "keep “quotes”  \n1 and 2\nend　\n"
        );
    }

    #[test]
    fn normalized_ranges_handle_non_ascii_and_multiple_touched_lines() {
        assert_eq!(
            apply("α\nＡ　“b”\nunchanged  \n", &[("A \"b\"", "β")]).unwrap(),
            "α\nβ\nunchanged  \n"
        );
        assert_eq!(apply("“a”\n“b”\n", &[("\"a\"\n\"b\"", "X\nY")]).unwrap(), "X\nY\n");
    }

    #[test]
    fn fuzzy_overlap_is_checked_in_the_common_normalized_base() {
        assert!(
            apply("“abc”", &[("\"abc\"", "x"), ("bc", "y")])
                .unwrap_err()
                .to_string()
                .contains("overlapping_edits")
        );
    }

    #[test]
    fn bom_and_detected_line_endings_are_restored() {
        assert_eq!(apply("\u{feff}a\r\nb\r\n", &[("a\nb", "A\nB")]).unwrap(), "\u{feff}A\r\nB\r\n");
        assert_eq!(apply("a\nb\r\nc\r", &[("b\r\nc", "B\rC")]).unwrap(), "a\nB\nC\n");
        assert_eq!(apply("a\rb", &[("a\rb", "A\rB")]).unwrap(), "A\nB");
    }

    #[test]
    fn javascript_whitespace_rules_are_explicit() {
        assert_eq!(fuzzy("a\u{85}\nb\u{feff}\n"), "a\u{85}\nb\n");
        assert_eq!(fuzzy("“one” — two　"), "\"one\" - two");
    }

    #[test]
    fn disappearing_whitespace_only_line_is_rejected_like_pi() {
        assert!(
            apply("“x”\n  ", &[("\"x\"", "y")])
                .unwrap_err()
                .to_string()
                .contains("invalid_normalization")
        );
    }

    #[test]
    fn exact_whitespace_replacement_remains_valid() {
        assert_eq!(apply("a ", &[(" ", "-")]).unwrap(), "a-");
        assert!(apply("a b", &[(" ", "-")]).unwrap_err().to_string().contains("multiple_matches"));
    }

    #[test]
    fn byte_limit_counts_bom_and_restored_crlf() {
        assert_eq!(apply_edits("a", &edits(&[("a", "🦀")]), 4).unwrap(), "🦀");
        assert!(apply_edits("a", &edits(&[("a", "🦀")]), 3).is_err());
        assert!(apply_edits("\u{feff}a", &edits(&[("a", "b")]), 3).is_err());
        assert!(apply_edits("a\r\n", &edits(&[("a", "xx")]), 3).is_err());
    }
}
