//! Batch matching adapted from Pi's edit-diff.ts; see THIRD_PARTY_NOTICES.
use std::borrow::Cow;
use std::ops::Range;

use harness_core::ToolError;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;
use unicode_normalization::IsNormalized;
use unicode_normalization::UnicodeNormalization;
use unicode_normalization::char::canonical_combining_class;
use unicode_normalization::is_nfkc_quick;

use crate::error::failed;

const BOM: char = '\u{feff}';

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

/// A replacement of `range` of the file, which `edits[edit]` matched, with `text`.
struct Replacement {
    edit: usize,
    range: Range<usize>,
    text: String,
}

fn failure(kind: &str, message: impl Into<String>) -> ToolError {
    failed(json!({"kind": kind, "message": message.into()}))
}

fn lf(text: &str) -> Cow<'_, str> {
    if text.contains('\r') {
        text.replace("\r\n", "\n").replace('\r', "\n").into()
    } else {
        text.into()
    }
}

/// A file's text with every line ending as `\n`, and where each byte of it came from.
struct Lines<'a> {
    text: Cow<'a, str>,
    /// The offsets in `text` of the newlines written `\r\n` in the file, in order.
    shortened: Vec<usize>,
}

impl<'a> Lines<'a> {
    fn new(file: &'a str) -> Self {
        let shortened = file.match_indices("\r\n").enumerate().map(|(i, (at, _))| at - i).collect();
        Self { text: lf(file), shortened }
    }

    /// The range of the file that `range` of `text` came from.
    fn in_file(&self, range: Range<usize>) -> Range<usize> {
        let offset = |at| at + self.shortened.partition_point(|&newline| newline < at);
        offset(range.start)..offset(range.end)
    }
}

// ECMAScript trimEnd differs from Rust's whitespace definition at U+0085 and U+FEFF.
fn js_whitespace(ch: char) -> bool {
    matches!(ch, '\u{9}'..='\u{d}' | '\u{20}' | '\u{a0}' | '\u{1680}' |
        '\u{2000}'..='\u{200a}' | '\u{2028}' | '\u{2029}' | '\u{202f}' |
        '\u{205f}' | '\u{3000}' | '\u{feff}')
}

/// A character as fuzzy matching compares it, after NFKC.
fn folded(ch: char) -> char {
    match ch {
        '\u{2018}'..='\u{201b}' => '\'',
        '\u{201c}'..='\u{201f}' => '"',
        '\u{2010}'..='\u{2015}' | '\u{2212}' => '-',
        '\u{a0}' | '\u{2002}'..='\u{200a}' | '\u{202f}' | '\u{205f}' | '\u{3000}' => ' ',
        _ => ch,
    }
}

/// Whether NFKC never joins `ch` to the text before it.
fn starts_segment(ch: char) -> bool {
    if ch.is_ascii() {
        return true;
    }
    std::iter::once(ch).nfkd().next().is_none_or(|first| {
        canonical_combining_class(first) == 0
            && is_nfkc_quick(std::iter::once(first)) != IsNormalized::Maybe
    })
}

/// Text as fuzzy matching compares it: in NFKC, with typographic quotes, dashes and spaces as
/// their ASCII forms and without the whitespace that ends each line. Newlines are kept, and every
/// piece of it is mapped to the source text it came from.
#[derive(Default)]
struct Fuzzy {
    text: String,
    source_len: usize,
    pieces: Vec<Piece>,
}

/// Consecutive source text and what it became.
struct Piece {
    text: Range<usize>,
    source: Range<usize>,
    /// Whether each character became itself, so a match may start or end between any two. A match
    /// covers any other piece whole or not at all.
    verbatim: bool,
}

impl Fuzzy {
    fn new(source: &str) -> Self {
        let mut fuzzy = Self { source_len: source.len(), ..Self::default() };
        let mut at = 0;
        for line in source.split_inclusive('\n') {
            let content = line.strip_suffix('\n').unwrap_or(line);
            fuzzy.push_line(content, at);
            at += content.len();
            if content.len() < line.len() {
                fuzzy.push("\n", at..at + 1, true);
                at += 1;
            }
        }
        fuzzy
    }

    fn push_line(&mut self, line: &str, at: usize) {
        let start = self.text.len();
        let mut rest = line;
        while let Some(first) = rest.chars().next() {
            let begun = first.len_utf8();
            let len = rest[begun..]
                .char_indices()
                .find(|&(_, ch)| starts_segment(ch))
                .map_or(rest.len(), |(i, _)| begun + i);
            let (segment, tail) = rest.split_at(len);
            let from = at + line.len() - rest.len();
            if segment.len() == 1 {
                self.push(segment, from..from + len, true);
            } else {
                let text: String = segment.nfkc().map(folded).collect();
                self.push(&text, from..from + len, text == segment && len == begun);
            }
            rest = tail;
        }
        let trimmed = self.text[start..].trim_end_matches(js_whitespace).len();
        self.truncate(start + trimmed);
    }

    fn push(&mut self, text: &str, source: Range<usize>, verbatim: bool) {
        let start = self.text.len();
        self.text.push_str(text);
        match self.pieces.last_mut() {
            Some(last) if verbatim && last.verbatim && last.source.end == source.start => {
                last.text.end = self.text.len();
                last.source.end = source.end;
            }
            _ => self.pieces.push(Piece { text: start..self.text.len(), source, verbatim }),
        }
    }

    /// Drop the text from `len` on.
    fn truncate(&mut self, len: usize) {
        self.text.truncate(len);
        while let Some(last) = self.pieces.last_mut()
            && last.text.end > len
        {
            if last.text.start < len {
                let kept = len - last.text.start;
                last.text.end = len;
                if last.verbatim {
                    last.source.end = last.source.start + kept;
                }
                break;
            }
            self.pieces.pop();
        }
    }

    /// Where in the source the text from `at` on starts, or `None` inside a piece that matches only
    /// whole.
    fn source_start(&self, at: usize) -> Option<usize> {
        let piece = self.pieces.partition_point(|piece| piece.text.end <= at);
        match self.pieces.get(piece) {
            None => Some(self.source_len),
            Some(piece) if piece.verbatim => Some(piece.source.start + (at - piece.text.start)),
            Some(piece) => (piece.text.start == at).then_some(piece.source.start),
        }
    }

    /// Where in the source the text before `at` ends, or `None` inside a piece that matches only
    /// whole.
    fn source_end(&self, at: usize) -> Option<usize> {
        let after = self.pieces.partition_point(|piece| piece.text.start < at);
        match after.checked_sub(1).map(|piece| &self.pieces[piece]) {
            None => Some(0),
            Some(piece) if piece.verbatim => Some(piece.source.start + (at - piece.text.start)),
            Some(piece) => (piece.text.end == at).then_some(piece.source.end),
        }
    }

    /// The ranges of the source that match `old_text` when both are compared as [`Fuzzy`] text.
    /// Whitespace that `old_text` ends a line with stands for whatever whitespace ends that line
    /// of the source, so such a match has to end the line too, and one that starts with a line of
    /// whitespace has to start with a whole line.
    fn matches<'s>(&'s self, old_text: &str) -> impl Iterator<Item = Range<usize>> + use<'s> {
        let needle = Self::new(old_text).text;
        let first_is_blank = old_text.split('\n').next().is_some_and(|line| {
            !line.is_empty() && needle.split('\n').next().is_some_and(str::is_empty)
        });
        let ends_line = old_text.ends_with(js_whitespace) && !old_text.ends_with('\n');
        let len = needle.len();
        let bytes = self.text.as_bytes();
        // Whitespace alone matches only exactly.
        let searched = if needle.contains(|ch| !js_whitespace(ch)) { bytes } else { &[] };
        occurrences(searched, needle.into_bytes()).filter_map(move |start| {
            let end = start + len;
            if ends_line && bytes.get(end).is_some_and(|&next| next != b'\n')
                || first_is_blank && start > 0 && bytes[start - 1] != b'\n'
            {
                return None;
            }
            let from =
                if first_is_blank { self.source_end(start) } else { self.source_start(start) };
            let to = if ends_line { self.source_start(end) } else { self.source_end(end) };
            Some(from?..to?)
        })
    }
}

/// Every offset at which `needle` occurs in `text`, overlapping occurrences included, in linear
/// time. An empty `needle` needs an empty `text`.
fn occurrences(text: &[u8], needle: Vec<u8>) -> impl Iterator<Item = usize> {
    // `borders[i]` is the length of the longest proper prefix of `needle[..=i]` that also ends it.
    let mut borders = vec![0; needle.len()];
    let mut border = 0;
    for i in 1..needle.len() {
        while border > 0 && needle[i] != needle[border] {
            border = borders[border - 1];
        }
        if needle[i] == needle[border] {
            border += 1;
        }
        borders[i] = border;
    }
    let mut matched = 0;
    text.iter().enumerate().filter_map(move |(i, byte)| {
        while matched > 0 && (matched == needle.len() || *byte != needle[matched]) {
            matched = borders[matched - 1];
        }
        if *byte == needle[matched] {
            matched += 1;
        }
        (matched == needle.len()).then(|| i + 1 - needle.len())
    })
}

/// The only item of `matches`, `None` when there is none, or a failure when there are several.
fn only(
    mut matches: impl Iterator<Item = Range<usize>>,
    edit: usize,
) -> Result<Option<Range<usize>>, ToolError> {
    let first = matches.next();
    if first.is_some() && matches.next().is_some() {
        return Err(failure(
            "multiple_matches",
            format!(
                "edits[{edit}].old_text matches more than one region; provide more context to make it unique"
            ),
        ));
    }
    Ok(first)
}

/// The first line ending in `text`, if it has one.
fn line_ending(text: &str) -> Option<&'static str> {
    let at = text.find(['\r', '\n'])?;
    Some(match &text.as_bytes()[at..] {
        [b'\r', b'\n', ..] => "\r\n",
        [b'\r', ..] => "\r",
        _ => "\n",
    })
}

/// The contents `edit` writes when applying `edits` to a file holding `original`. Fails as the
/// `edit` call would, including when the result exceeds `max_bytes`.
///
/// Each `old_text` must match exactly one region of `original`, line endings aside. One that
/// matches none is compared again after NFKC, with typographic quotes, dashes and spaces as ASCII
/// and the whitespace at the end of each line ignored. Only the matched regions change. A
/// replacement's newlines are written as the first line ending in the region it replaces, or else
/// the first in the file.
pub fn apply_edits(original: &str, edits: &[Edit], max_bytes: u64) -> Result<String, ToolError> {
    if edits.is_empty() {
        return Err(failure("empty_edits", "edits must contain at least one replacement"));
    }
    let (bom, file) = original.split_at(if original.starts_with(BOM) { BOM.len_utf8() } else { 0 });
    let lines = Lines::new(file);
    let mut fuzzy = None;
    let mut replacements = Vec::with_capacity(edits.len());
    for (i, edit) in edits.iter().enumerate() {
        let (old_text, new_text) = (lf(&edit.old_text), lf(&edit.new_text));
        if old_text.is_empty() {
            return Err(failure(
                "empty_old_text",
                format!("edits[{i}].old_text must not be empty"),
            ));
        }
        let exact = occurrences(lines.text.as_bytes(), old_text.as_bytes().to_vec())
            .map(|start| start..start + old_text.len());
        let matched = match only(exact, i)? {
            Some(matched) => Some(matched),
            None => {
                let fuzzy = fuzzy.get_or_insert_with(|| Fuzzy::new(&lines.text));
                only(fuzzy.matches(&old_text), i)?
            }
        };
        let range = lines.in_file(matched.ok_or_else(|| {
            failure(
                "text_not_found",
                format!(
                    "Could not find edits[{i}].old_text; include exact whitespace and newlines"
                ),
            )
        })?);
        let newline = line_ending(&file[range.clone()]).or_else(|| line_ending(file));
        let text = match newline {
            Some(newline) if newline != "\n" => new_text.replace('\n', newline),
            _ => new_text.into_owned(),
        };
        replacements.push(Replacement { edit: i, range, text });
    }
    replacements.sort_by_key(|r| r.range.start);
    for pair in replacements.windows(2) {
        if pair[0].range.end > pair[1].range.start {
            return Err(failure(
                "overlapping_edits",
                format!(
                    "edits[{}] and edits[{}] overlap; merge them or target disjoint regions",
                    pair[0].edit, pair[1].edit
                ),
            ));
        }
    }
    let removed: usize = replacements.iter().map(|r| r.range.len()).sum();
    let added: usize = replacements.iter().map(|r| r.text.len()).sum();
    let len = original.len() - removed + added;
    if len as u64 > max_bytes {
        return Err(failure("file_too_large", "Edited file exceeds the configured byte limit"));
    }
    let mut updated = String::with_capacity(len);
    updated.push_str(bom);
    let mut kept = 0;
    for replacement in &replacements {
        updated.push_str(&file[kept..replacement.range.start]);
        updated.push_str(&replacement.text);
        kept = replacement.range.end;
    }
    updated.push_str(&file[kept..]);
    if updated == original {
        return Err(failure("no_changes", "The replacements produced identical content"));
    }
    Ok(updated)
}

#[cfg(test)]
mod tests {
    use hegel::generators as gs;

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

    fn kind(result: Result<String, ToolError>) -> String {
        match result.unwrap_err() {
            ToolError::Failed(harness_core::ToolValue::Json(value)) => {
                value["kind"].as_str().unwrap().into()
            }
            other => panic!("{other:?}"),
        }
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
    fn a_unique_exact_match_wins_over_fuzzy_ones() {
        assert_eq!(apply("\"x\"\n“x”", &[("\"x\"", "y")]).unwrap(), "y\n“x”");
        assert_eq!(apply("foo bar foobar\n", &[("foo ", "baz ")]).unwrap(), "baz bar foobar\n");
        assert_eq!(
            kind(apply("‘x’\n“x” “x”", &[("\"x\"", "y")])),
            "multiple_matches",
            "two fuzzy matches are ambiguous"
        );
    }

    #[test]
    fn overlapping_occurrences_are_ambiguous() {
        assert_eq!(kind(apply("aaa", &[("aa", "b")])), "multiple_matches");
        let text = "fn a() {\n  if x {\n}\n}\n}\n";
        assert_eq!(kind(apply(text, &[("}\n}", "END")])), "multiple_matches");
        assert_eq!(kind(apply("“a“a“", &[("\"a\"", "b")])), "multiple_matches");
    }

    #[test]
    fn whitespace_the_file_lacks_matches_only_at_the_end_of_a_line() {
        for (text, old) in [
            ("x = 10\n", "x = 1 "),
            ("ab", "  "),
            ("a\nb\n", "  \n"),
            ("a\nb\n", " \nb"),
            ("a b", "a b c "),
        ] {
            assert_eq!(kind(apply(text, &[(old, "X")])), "text_not_found", "{text:?} {old:?}");
        }
        assert_eq!(apply("x = 1\ny\n", &[("x = 1 ", "x = 2")]).unwrap(), "x = 2\ny\n");
        assert_eq!(apply("x\t\t\ny\n", &[("x ", "z")]).unwrap(), "z\ny\n");
        assert_eq!(apply("a\n\t\nb\n", &[(" \nb", "c")]).unwrap(), "a\nc\n");
        assert_eq!(apply("a \nb", &[("a\nb", "c")]).unwrap(), "c");
    }

    #[test]
    fn a_character_matches_whole_or_not_at_all() {
        assert_eq!(kind(apply("½", &[("1", "2")])), "text_not_found");
        assert_eq!(apply("½ m²", &[("m2", "m")]).unwrap(), "½ m");
        assert_eq!(apply("caf\u{e9}", &[("e\u{301}", "e")]).unwrap(), "cafe");
        assert_eq!(apply("cafe\u{301}!", &[("\u{e9}", "e")]).unwrap(), "cafe!");
    }

    #[test]
    fn fuzzy_edits_change_only_the_matched_text() {
        assert_eq!(
            apply("area = \"m²\" # “old” ½ ™\n", &[("\"old\"", "\"new\"")]).unwrap(),
            "area = \"m²\" # \"new\" ½ ™\n"
        );
        let text = "keep “quotes”  \n“one” and two  \nend　\n";
        assert_eq!(
            apply(text, &[("\"one\"", "1"), ("two", "2")]).unwrap(),
            "keep “quotes”  \n1 and 2  \nend　\n"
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
    fn overlap_is_checked_between_exact_and_fuzzy_matches() {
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
        assert_eq!(apply("a\r\nb\r\n", &[("b", "x\ny")]).unwrap(), "a\r\nx\r\ny\r\n");
        assert_eq!(apply("a\rb", &[("a\rb", "A\rB")]).unwrap(), "A\rB");
    }

    #[test]
    fn mixed_line_endings_are_kept_outside_the_match() {
        assert_eq!(apply("a\nb\r\nc\rd\n", &[("b\nc", "B\nC\nD")]).unwrap(), "a\nB\r\nC\r\nD\rd\n");
        assert_eq!(apply("a\r\nb\nc\n", &[("c", "C")]).unwrap(), "a\r\nb\nC\n");
    }

    #[test]
    fn javascript_whitespace_rules_are_explicit() {
        assert_eq!(Fuzzy::new("a\u{85}\nb\u{feff}\n").text, "a\u{85}\nb\n");
        assert_eq!(Fuzzy::new("“one” — two　").text, "\"one\" - two");
    }

    #[test]
    fn a_blank_last_line_is_left_as_it_is() {
        assert_eq!(apply("“x”\n  ", &[("\"x\"", "y")]).unwrap(), "y\n  ");
    }

    #[test]
    fn exact_whitespace_replacement_remains_valid() {
        assert_eq!(apply("a ", &[(" ", "-")]).unwrap(), "a-");
        assert_eq!(apply("a b", &[(" ", "-")]).unwrap(), "a-b");
        assert_eq!(kind(apply("a b c", &[(" ", "-")])), "multiple_matches");
    }

    #[test]
    fn byte_limit_counts_bom_and_restored_crlf() {
        assert_eq!(apply_edits("a", &edits(&[("a", "🦀")]), 4).unwrap(), "🦀");
        assert!(apply_edits("a", &edits(&[("a", "🦀")]), 3).is_err());
        assert!(apply_edits("\u{feff}a", &edits(&[("a", "b")]), 3).is_err());
        assert!(apply_edits("a\r\n", &edits(&[("a", "xx")]), 3).is_err());
    }

    /// What [`Fuzzy::text`] is defined to hold.
    fn fuzzy(text: &str) -> String {
        let text: String = text.nfkc().collect();
        let lines: Vec<_> =
            text.split('\n').map(|line| line.trim_end_matches(js_whitespace)).collect();
        lines.join("\n").chars().map(folded).collect()
    }

    /// Text of characters that line endings, whitespace, NFKC and composition treat specially.
    fn texts() -> impl gs::PrintableGenerator<String> {
        gs::text().alphabet("ab1\n\r \t“\"½²é\u{301}\u{a0}\u{1100}\u{1161}\u{11a8}ｶﾞ").max_size(10)
    }

    #[hegel::test(test_cases = 1000)]
    fn fuzzy_text_is_the_normalized_text_and_maps_to_its_source(tc: hegel::TestCase) {
        let source = if tc.draw(gs::booleans()) {
            tc.draw(texts())
        } else {
            tc.draw(gs::text().max_size(20))
        };
        let source = lf(&source);
        let mapped = Fuzzy::new(&source);
        assert_eq!(mapped.text, fuzzy(&source));
        for piece in &mapped.pieces {
            let (text, from) = (&mapped.text[piece.text.clone()], &source[piece.source.clone()]);
            if piece.verbatim {
                assert_eq!(text, from);
            } else {
                // The `x` keeps whitespace at the end of `from` from being dropped.
                assert!(fuzzy(&format!("{from}x")).starts_with(text), "{from:?} became {text:?}");
            }
        }
    }

    /// One edit against every region of the file it could mean.
    #[hegel::test(test_cases = 3000)]
    fn an_edit_replaces_the_one_region_it_matches_and_nothing_else(tc: hegel::TestCase) {
        let file = tc.draw(texts());
        let ends: Vec<usize> = file
            .char_indices()
            .map(|(at, _)| at)
            .chain([file.len()])
            .filter(|&at| !(file[..at].ends_with('\r') && file[at..].starts_with('\n')))
            .collect();
        let old = if tc.draw(gs::booleans()) {
            let from = tc.draw(gs::sampled_from(ends.clone()));
            let to = tc.draw(gs::sampled_from(ends.clone()));
            file[from.min(to)..from.max(to)].to_string()
        } else {
            tc.draw(texts())
        };
        tc.assume(!old.is_empty());
        let regions = |same: &dyn Fn(&str) -> bool| -> Vec<Range<usize>> {
            let pairs = ends.iter().flat_map(|&from| ends.iter().map(move |&to| from..to));
            pairs.filter(|r| r.start < r.end && same(&file[r.clone()])).collect()
        };
        let replaced = |r: &Range<usize>| [&file[..r.start], "NEW", &file[r.end..]].concat();
        let result = apply(&file, &[(&old, "NEW")]);
        match &regions(&|region| lf(region) == lf(&old))[..] {
            [region] => assert_eq!(result.unwrap(), replaced(region)),
            [] => {
                if let Ok(result) = result {
                    let similar = regions(&|region| fuzzy(&lf(region)) == fuzzy(&lf(&old)));
                    assert!(similar.iter().any(|r| replaced(r) == result), "{result:?}");
                }
            }
            _ => assert_eq!(kind(result), "multiple_matches"),
        }
    }
}
