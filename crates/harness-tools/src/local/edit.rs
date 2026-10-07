// Pi 0.84.4 edit semantics; see LICENSE.pi.
use serde::Deserialize;
use serde_json::Value;
use serde_json::json;
use unicode_normalization::UnicodeNormalization;

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Edit {
    pub old_text: String,
    pub new_text: String,
}

fn lf(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}
// ECMAScript WhiteSpace and LineTerminator, used by String.prototype.trimEnd.
// Rust's Unicode White_Space additionally includes U+0085, which JS preserves.
fn is_js_whitespace(c: char) -> bool {
    matches!(c, '\u{0009}'..='\u{000d}' | '\u{0020}' | '\u{00a0}' | '\u{1680}'
        | '\u{2000}'..='\u{200a}' | '\u{2028}' | '\u{2029}' | '\u{202f}'
        | '\u{205f}' | '\u{3000}' | '\u{feff}')
}
fn fuzzy(text: &str) -> String {
    let normalized: String = text.nfkc().collect();
    normalized
        .split('\n')
        .map(|line| line.trim_end_matches(is_js_whitespace))
        .collect::<Vec<_>>()
        .join("\n")
        .chars()
        .map(|c| match c {
            '\u{2018}'..='\u{201b}' => '\'',
            '\u{201c}'..='\u{201f}' => '"',
            '\u{2010}'..='\u{2015}' | '\u{2212}' => '-',
            '\u{a0}' | '\u{2002}'..='\u{200a}' | '\u{202f}' | '\u{205f}' | '\u{3000}' => ' ',
            c => c,
        })
        .collect()
}

pub fn prepare(mut input: Value) -> Value {
    if let Some(text) = input.get("edits").and_then(Value::as_str)
        && let Ok(parsed) = serde_json::from_str::<Value>(text)
    {
        input["edits"] = parsed;
    }
    if input.get("edits").is_some_and(Value::is_object) {
        input["edits"] = json!([input["edits"].clone()]);
    }
    if input.get("oldText").is_some_and(Value::is_string)
        && input.get("newText").is_some_and(Value::is_string)
    {
        let mut edits = input["edits"].as_array().cloned().unwrap_or_default();
        edits.push(json!({"oldText":input["oldText"],"newText":input["newText"]}));
        input["edits"] = json!(edits);
        if let Some(map) = input.as_object_mut() {
            map.remove("oldText");
            map.remove("newText");
        }
    }
    input
}

pub fn apply(raw: &str, edits: &[Edit], path: &str) -> Result<String, String> {
    if edits.is_empty() {
        return Err(
            "Edit tool input is invalid. edits must contain at least one replacement.".into()
        );
    }
    let bom = raw.starts_with('\u{feff}');
    let raw = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let crlf = raw.find("\r\n").zip(raw.find('\n')).is_some_and(|(a, b)| a < b);
    let original = lf(raw);
    let edits: Vec<_> = edits
        .iter()
        .map(|e| Edit { old_text: lf(&e.old_text), new_text: lf(&e.new_text) })
        .collect();
    let multiple = edits.len() > 1;
    for (i, e) in edits.iter().enumerate() {
        if e.old_text.is_empty() {
            return Err(if multiple {
                format!("edits[{i}].oldText must not be empty in {path}.")
            } else {
                format!("oldText must not be empty in {path}.")
            });
        }
    }
    let use_fuzzy = edits
        .iter()
        .any(|e| !original.contains(&e.old_text) && fuzzy(&original).contains(&fuzzy(&e.old_text)));
    let base = if use_fuzzy { fuzzy(&original) } else { original.clone() };
    let mut matches = Vec::new();
    for (i, e) in edits.iter().enumerate() {
        let needle =
            if base.contains(&e.old_text) { e.old_text.clone() } else { fuzzy(&e.old_text) };
        let found = base.find(&needle);
        let Some(start) = found else {
            return Err(if multiple {
                format!(
                    "Could not find edits[{i}] in {path}. The oldText must match exactly including all whitespace and newlines."
                )
            } else {
                format!(
                    "Could not find the exact text in {path}. The old text must match exactly including all whitespace and newlines."
                )
            });
        };
        let fuzzy_needle = fuzzy(&e.old_text);
        let count = if fuzzy_needle.is_empty() {
            fuzzy(&base).encode_utf16().count().saturating_sub(1)
        } else {
            fuzzy(&base).matches(&fuzzy_needle).count()
        };
        if count > 1 {
            return Err(if multiple {
                format!(
                    "Found {count} occurrences of edits[{i}] in {path}. Each oldText must be unique. Please provide more context to make it unique."
                )
            } else {
                format!(
                    "Found {count} occurrences of the text in {path}. The text must be unique. Please provide more context to make it unique."
                )
            });
        }
        matches.push((start, start + needle.len(), i, e.new_text.clone()));
    }
    matches.sort_by_key(|m| m.0);
    for pair in matches.windows(2) {
        if pair[0].1 > pair[1].0 {
            return Err(format!(
                "edits[{}] and edits[{}] overlap in {path}. Merge them into one edit or target disjoint regions.",
                pair[0].2, pair[1].2
            ));
        }
    }
    let replace = |source: &str, offset: usize, selected: &[(usize, usize, usize, String)]| {
        let mut text = source.to_string();
        for (start, end, _, new) in selected.iter().rev() {
            text.replace_range(start - offset..end - offset, new);
        }
        text
    };
    let new = if use_fuzzy {
        let old_lines: Vec<_> = original.split_inclusive('\n').collect();
        let base_lines: Vec<_> = base.split_inclusive('\n').collect();
        let mut spans = Vec::new();
        let mut offset = 0;
        for line in &base_lines {
            spans.push((offset, offset + line.len()));
            offset += line.len();
        }
        type Replacement = (usize, usize, usize, String);
        type ReplacementGroup = (usize, usize, Vec<Replacement>);
        let mut groups: Vec<ReplacementGroup> = Vec::new();
        for m in &matches {
            let first = spans
                .iter()
                .position(|s| m.0 >= s.0 && m.0 < s.1)
                .ok_or("Replacement range is outside the base content.")?;
            let last = spans
                .iter()
                .position(|s| s.1 >= m.1)
                .ok_or("Replacement range is outside the base content.")?
                + 1;
            if let Some(g) = groups.last_mut()
                && first < g.1
            {
                g.1 = g.1.max(last);
                g.2.push(m.clone());
                continue;
            }
            groups.push((first, last, vec![m.clone()]));
        }
        if old_lines.len() != base_lines.len() {
            return Err("Cannot preserve unchanged lines because the base content has a different line count.".into());
        }
        let mut out = String::new();
        let mut cursor = 0;
        for (first, last, m) in groups {
            out.push_str(&old_lines[cursor..first].concat());
            out.push_str(&replace(&base[spans[first].0..spans[last - 1].1], spans[first].0, &m));
            cursor = last;
        }
        out.push_str(&old_lines[cursor..].concat());
        out
    } else {
        replace(&base, 0, &matches)
    };
    if new == original {
        return Err(if multiple {
            format!("No changes made to {path}. The replacements produced identical content.")
        } else {
            format!(
                "No changes made to {path}. The replacement produced identical content. This might indicate an issue with special characters or the text not existing as expected."
            )
        });
    }
    let mut final_text = if crlf { new.replace('\n', "\r\n") } else { new.clone() };
    if bom {
        final_text.insert(0, '\u{feff}');
    }
    Ok(final_text)
}
