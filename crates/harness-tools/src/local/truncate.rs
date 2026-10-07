// Ported from Pi 0.84.4; see LICENSE.pi and tests/CONTRACT.md.
use serde::Deserialize;
use serde::Serialize;

use super::OutputLimits;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Truncation {
    pub content: String,
    pub truncated: bool,
    pub truncated_by: Option<String>,
    pub total_lines: usize,
    pub total_bytes: usize,
    pub output_lines: usize,
    pub output_bytes: usize,
    pub last_line_partial: bool,
    pub first_line_exceeds_limit: bool,
    pub max_lines: usize,
    pub max_bytes: usize,
}

pub fn size(bytes: usize) -> String {
    if bytes < 1024 {
        format!("{bytes}B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1}KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1}MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

pub fn truncate(text: &str, tail: bool, limits: OutputLimits) -> Truncation {
    let OutputLimits { max_lines, max_bytes } = limits;
    let lines: Vec<_> = text.split_terminator('\n').collect();
    let mut result = Truncation {
        content: text.into(),
        truncated: false,
        truncated_by: None,
        total_lines: lines.len(),
        total_bytes: text.len(),
        output_lines: lines.len(),
        output_bytes: text.len(),
        last_line_partial: false,
        first_line_exceeds_limit: false,
        max_lines: max_lines,
        max_bytes: max_bytes,
    };
    if lines.len() <= max_lines && text.len() <= max_bytes {
        return result;
    }
    result.truncated = true;
    let mut kept = Vec::new();
    let mut bytes = 0;
    let mut by = "lines";
    for index in 0..lines.len().min(max_lines) {
        let line = lines[if tail { lines.len() - 1 - index } else { index }];
        let length = line.len() + usize::from(!kept.is_empty());
        if bytes + length > max_bytes {
            by = "bytes";
            if kept.is_empty() {
                if tail {
                    let mut start = line.len().saturating_sub(max_bytes);
                    while !line.is_char_boundary(start) {
                        start += 1;
                    }
                    kept.push(&line[start..]);
                    result.last_line_partial = true;
                } else {
                    result.first_line_exceeds_limit = true;
                }
            }
            break;
        }
        kept.push(line);
        bytes += length;
    }
    if kept.len() >= max_lines && bytes <= max_bytes {
        by = "lines";
    }
    if tail {
        kept.reverse();
    }
    result.content = kept.join("\n");
    result.output_lines = kept.len();
    result.output_bytes = result.content.len();
    result.truncated_by = Some(by.into());
    result
}

pub fn read_page(
    text: &str,
    path: &str,
    offset: Option<f64>,
    limit: Option<f64>,
    limits: OutputLimits,
) -> Result<(String, Option<Truncation>), String> {
    let max_bytes = limits.max_bytes;
    let lines: Vec<_> = text.split('\n').collect();
    let start = offset.filter(|n| *n != 0.0).map(|n| (n - 1.0).max(0.0)).unwrap_or(0.0);
    if start >= lines.len() as f64 {
        return Err(format!(
            "Offset {} is beyond end of file ({} lines total)",
            offset.unwrap_or(0.0),
            lines.len()
        ));
    }
    // Array.slice truncates fractional indices toward zero and counts negative ends from EOF.
    let end = limit.map(|n| (start + n).min(lines.len() as f64)).unwrap_or(lines.len() as f64);
    let end_index =
        if end < 0.0 { (lines.len() as f64 + end.trunc()).max(0.0) as usize } else { end as usize };
    let start_index = start as usize;
    let selected = if end_index < start_index {
        String::new()
    } else {
        lines[start_index..end_index].join("\n")
    };
    let truncation = truncate(&selected, false, limits);
    let display = start + 1.0;
    let mut output = truncation.content.clone();
    if truncation.first_line_exceeds_limit {
        output = format!(
            "[Line {display} is {}, exceeds {} limit. Use bash: sed -n '{display}p' {path} | head -c {max_bytes}]",
            size(lines[start_index].len()),
            size(max_bytes)
        );
    } else if truncation.truncated {
        let last = display + truncation.output_lines as f64 - 1.0;
        let byte_note = if truncation.truncated_by.as_deref() == Some("bytes") {
            format!(" ({} limit)", size(max_bytes))
        } else {
            String::new()
        };
        output.push_str(&format!(
            "\n\n[Showing lines {display}-{last} of {}{byte_note}. Use offset={} to continue.]",
            lines.len(),
            last + 1.0
        ));
    } else if limit.is_some() && end < lines.len() as f64 {
        output.push_str(&format!(
            "\n\n[{} more lines in file. Use offset={} to continue.]",
            lines.len() as f64 - end,
            end + 1.0
        ));
    }
    let details = truncation.truncated.then_some(truncation);
    Ok((output, details))
}
