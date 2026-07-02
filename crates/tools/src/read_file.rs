//! `read_file` — page a UTF-8 text file from the local filesystem of
//! the host process.

use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use harness_core::Block;
use harness_core::Content;
use harness_core::Cx;
use harness_core::Text;
use harness_core::Tool;
use serde::Deserialize;
use serde_json::Value;
use serde_json::json;
use tokio_util::sync::CancellationToken;

use crate::error::ToolError;
use crate::error::recoverable;

const DESCRIPTION: &str = r#"Read a UTF-8 text file by absolute path. Returns line-numbered contents (`<line>→<content>`).

`offset` (0-indexed lines) and `limit` paginate large files; default reads up to 2000 lines from line 0. Total rendered output is hard-capped at 64 KiB. If a single line is too long to fit in the remaining budget, the prefix-of-line that fits is shown followed by `… [line truncated, output cap hit]` and the page ends there — the tail of that line is unreachable via this tool. The footer also reports the cap. Most lines are NOT truncated; the per-line cut only fires when a single line genuinely overflows the byte budget.

Binary files are rejected. Max file size is 10 MiB.

Validation errors: `path_not_absolute`, `file_not_found`, `is_directory`, `file_too_large`, `not_utf8`, `invalid_offset`."#;

const MAX_FILE_BYTES: u64 = 10 * 1024 * 1024;
const MAX_OUTPUT_BYTES: usize = 64 * 1024;
const DEFAULT_LIMIT: usize = 2000;
/// Appended in-line when a line doesn't fit in the remaining byte
/// budget; the page ends after the partial line.
const LINE_TRUNCATED_SUFFIX: &str = "… [line truncated, output cap hit]";

#[derive(Debug, Deserialize)]
struct Args {
    file_path: PathBuf,
    #[serde(default)]
    offset: usize,
    #[serde(default)]
    limit: Option<usize>,
}

pub struct ReadFileTool;

impl ReadFileTool {
    #[allow(clippy::new_ret_no_self)]
    pub fn new() -> Arc<dyn Tool> {
        Arc::new(Self)
    }
}

#[async_trait]
impl Tool for ReadFileTool {
    fn name(&self) -> &str {
        "read_file"
    }

    fn schema(&self) -> Value {
        json!({
            "description": DESCRIPTION,
            "type": "object",
            "properties": {
                "file_path": {
                    "type": "string",
                    "description": "Absolute path to the file to read.",
                },
                "offset": {
                    "type": "integer",
                    "minimum": 0,
                    "default": 0,
                    "description": "0-indexed line number to start from.",
                },
                "limit": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": DEFAULT_LIMIT,
                    "default": DEFAULT_LIMIT,
                    "description": "Maximum number of lines to return.",
                },
            },
            "required": ["file_path"],
        })
    }

    async fn call(&self, input: Value, cx: Cx) -> Result<Content, harness_core::Error> {
        let Args { file_path, offset, limit } = serde_json::from_value(input)
            .map_err(|e| ToolError::InvalidArguments { message: e.to_string() })?;
        let limit = limit.unwrap_or(DEFAULT_LIMIT);
        if limit == 0 || limit > DEFAULT_LIMIT {
            return Err(ToolError::InvalidArguments {
                message: format!("limit must be in 1..={DEFAULT_LIMIT}, got {limit}"),
            }
            .into());
        }
        read_file(&file_path, offset, limit, cx.cancel_token()).await.map_err(Into::into)
    }
}

async fn read_file(
    path: &std::path::Path,
    offset: usize,
    limit: usize,
    _cancel: CancellationToken,
) -> Result<Content, ToolError> {
    if !path.is_absolute() {
        return Err(recoverable(json!({
            "kind": "path_not_absolute",
            "path": path.display().to_string(),
        })));
    }
    let metadata = match tokio::fs::metadata(path).await {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(recoverable(json!({
                "kind": "file_not_found",
                "path": path.display().to_string(),
            })));
        }
        Err(e) => {
            return Err(ToolError::Execution { message: format!("stat {}: {e}", path.display()) });
        }
    };
    if metadata.is_dir() {
        return Err(recoverable(json!({
            "kind": "is_directory",
            "path": path.display().to_string(),
        })));
    }
    if metadata.len() > MAX_FILE_BYTES {
        return Err(recoverable(json!({
            "kind": "file_too_large",
            "path": path.display().to_string(),
            "size_bytes": metadata.len(),
            "max_bytes": MAX_FILE_BYTES,
        })));
    }
    let bytes = tokio::fs::read(path)
        .await
        .map_err(|e| ToolError::Execution { message: format!("read {}: {e}", path.display()) })?;
    let contents = std::str::from_utf8(&bytes).map_err(|_| {
        recoverable(json!({
            "kind": "not_utf8",
            "path": path.display().to_string(),
        }))
    })?;
    let page = format_page(contents, offset, limit, path)?;
    Ok(vec![Box::new(Text { text: page }) as Box<dyn Block>])
}

fn format_page(
    contents: &str,
    offset: usize,
    limit: usize,
    path: &std::path::Path,
) -> Result<String, ToolError> {
    let lines: Vec<&str> = split_lines(contents);
    let line_count = lines.len();
    if offset > line_count {
        return Err(recoverable(json!({
            "kind": "invalid_offset",
            "path": path.display().to_string(),
            "offset": offset,
            "line_count": line_count,
        })));
    }
    let nominal_end = (offset + limit).min(line_count);
    let mut out = String::new();
    let mut actual_end = offset;
    let mut byte_capped = false;
    for raw in &lines[offset..nominal_end] {
        let lineno = actual_end + 1;
        let line_len = formatted_line_len(lineno, raw);
        let remaining = MAX_OUTPUT_BYTES.saturating_sub(out.len());
        if line_len > remaining {
            // Line doesn't fit in the remaining byte budget. Emit a
            // partial line (prefix-of-line + truncation marker) if
            // there's room for at least the marker, then stop — the
            // byte cap is hard, the tail of this line is unreachable.
            if emit_partial_line(&mut out, lineno, raw, remaining) {
                actual_end = lineno;
            }
            byte_capped = true;
            break;
        }
        writeln!(&mut out, "{lineno:>6}→{raw}").expect("writing to String is infallible");
        actual_end = lineno;
    }
    let shown = actual_end.saturating_sub(offset);
    if shown == 0 {
        writeln!(&mut out, "(showing 0 lines from offset {offset} of {line_count})")
    } else if byte_capped {
        writeln!(
            &mut out,
            "(showing lines {}–{actual_end} of {line_count}; output cap of {MAX_OUTPUT_BYTES} bytes hit — pass offset to continue)",
            offset + 1,
        )
    } else if actual_end < line_count {
        writeln!(
            &mut out,
            "(showing lines {}–{actual_end} of {line_count}; pass offset to continue)",
            offset + 1,
        )
    } else {
        writeln!(
            &mut out,
            "(showing lines {}–{actual_end} of {line_count})",
            offset + 1,
        )
    }
    .expect("writing to String is infallible");
    Ok(out)
}

fn formatted_line_len(lineno: usize, content: &str) -> usize {
    // Matches the `{lineno:>6}→{content}\n` writeln! template above:
    // 6-char lineno field + 3-byte `→` + content + 1-byte `\n`.
    6.max(decimal_digits(lineno)) + "→".len() + content.len() + 1
}

/// Emit a partial-line render for `raw` into `out` using at most
/// `budget` bytes. Writes as much of `raw` as fits (sliced at a
/// UTF-8 char boundary) followed by [`LINE_TRUNCATED_SUFFIX`] and a
/// trailing `\n`. Returns `true` if anything was written; `false`
/// when `budget` is too small to even hold the line prefix + marker
/// + newline (caller must not advance `actual_end` in that case).
fn emit_partial_line(out: &mut String, lineno: usize, raw: &str, budget: usize) -> bool {
    let overhead = formatted_line_len(lineno, "") + LINE_TRUNCATED_SUFFIX.len();
    if budget <= overhead {
        return false;
    }
    let content_budget = budget - overhead;
    let mut last_end = 0;
    for (i, c) in raw.char_indices() {
        let end = i + c.len_utf8();
        if end > content_budget {
            break;
        }
        last_end = end;
    }
    writeln!(out, "{lineno:>6}→{}{}", &raw[..last_end], LINE_TRUNCATED_SUFFIX,)
        .expect("writing to String is infallible");
    true
}

fn decimal_digits(mut n: usize) -> usize {
    if n == 0 {
        return 1;
    }
    let mut d = 0;
    while n > 0 {
        d += 1;
        n /= 10;
    }
    d
}

fn split_lines(contents: &str) -> Vec<&str> {
    let mut lines: Vec<&str> = contents.split('\n').collect();
    if lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }
    for line in &mut lines {
        if let Some(stripped) = line.strip_suffix('\r') {
            *line = stripped;
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use harness_core::Content;
    use tempfile::TempDir;
    use tokio_util::sync::CancellationToken;

    use super::*;

    async fn call(args: Value) -> Result<Content, ToolError> {
        let Args { file_path, offset, limit } = serde_json::from_value(args)
            .map_err(|e| ToolError::InvalidArguments { message: e.to_string() })?;
        let limit = limit.unwrap_or(DEFAULT_LIMIT);
        if limit == 0 || limit > DEFAULT_LIMIT {
            return Err(ToolError::InvalidArguments {
                message: format!("limit must be in 1..={DEFAULT_LIMIT}, got {limit}"),
            });
        }
        read_file(&file_path, offset, limit, CancellationToken::new()).await
    }

    fn text_of(out: Content) -> String {
        let mut s = String::new();
        for b in out {
            if let Some(t) = b.as_any().downcast_ref::<Text>() {
                s.push_str(&t.text);
            }
        }
        s
    }

    #[tokio::test]
    async fn formats_small_file_with_line_numbers() {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("hi.txt");
        tokio::fs::write(&path, "alpha\nbeta\n").await.expect("write");

        let out = call(json!({ "file_path": path })).await.expect("read");
        let body = text_of(out);
        assert!(body.contains("     1→alpha\n"), "body: {body}");
        assert!(body.contains("     2→beta\n"), "body: {body}");
        assert!(body.trim_end().ends_with("(showing lines 1–2 of 2)"));
    }

    #[tokio::test]
    async fn applies_offset_and_limit() {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("many.txt");
        let body: String = (1..=20).map(|n| format!("line{n}\n")).collect();
        tokio::fs::write(&path, body).await.expect("write");

        let out = call(json!({ "file_path": path, "offset": 5, "limit": 3 })).await.expect("read");
        let rendered = text_of(out);
        assert!(rendered.contains("     6→line6"));
        assert!(rendered.contains("     8→line8"));
        assert!(!rendered.contains("line9"));
        assert!(
            rendered.trim_end().ends_with("(showing lines 6–8 of 20; pass offset to continue)")
        );
    }

    #[tokio::test]
    async fn rejects_relative_path() {
        let err = call(json!({ "file_path": "relative/path.txt" }))
            .await
            .expect_err("relative path must be rejected");
        match err {
            ToolError::Recoverable { value } => {
                assert_eq!(value["kind"], "path_not_absolute");
            }
            other => panic!("expected Recoverable, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn rejects_missing_file() {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("ghost.txt");

        let err =
            call(json!({ "file_path": path })).await.expect_err("missing file must be rejected");
        match err {
            ToolError::Recoverable { value } => assert_eq!(value["kind"], "file_not_found"),
            other => panic!("expected Recoverable, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn rejects_directory() {
        let dir = TempDir::new().expect("tempdir");
        let err =
            call(json!({ "file_path": dir.path() })).await.expect_err("directory must be rejected");
        match err {
            ToolError::Recoverable { value } => assert_eq!(value["kind"], "is_directory"),
            other => panic!("expected Recoverable, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn rejects_non_utf8() {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("bin.dat");
        tokio::fs::write(&path, [0x80u8, 0x81, 0x82]).await.expect("write");

        let err = call(json!({ "file_path": path })).await.expect_err("non-utf8 must be rejected");
        match err {
            ToolError::Recoverable { value } => assert_eq!(value["kind"], "not_utf8"),
            other => panic!("expected Recoverable, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn rejects_file_too_large() {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("big.txt");
        let buf = vec![b'a'; (MAX_FILE_BYTES + 1) as usize];
        tokio::fs::write(&path, buf).await.expect("write");

        let err =
            call(json!({ "file_path": path })).await.expect_err("large file must be rejected");
        match err {
            ToolError::Recoverable { value } => {
                assert_eq!(value["kind"], "file_too_large");
                assert_eq!(value["max_bytes"], MAX_FILE_BYTES);
                assert!(value["size_bytes"].as_u64().expect("size_bytes") > MAX_FILE_BYTES);
            }
            other => panic!("expected Recoverable, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn invalid_offset_past_eof() {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("three.txt");
        tokio::fs::write(&path, "a\nb\nc\n").await.expect("write");

        let err = call(json!({ "file_path": path, "offset": 99 }))
            .await
            .expect_err("offset > line_count must be rejected");
        match err {
            ToolError::Recoverable { value } => {
                assert_eq!(value["kind"], "invalid_offset");
                assert_eq!(value["offset"], 99);
                assert_eq!(value["line_count"], 3);
            }
            other => panic!("expected Recoverable, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn offset_equal_to_line_count_returns_zero_lines() {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("three.txt");
        tokio::fs::write(&path, "a\nb\nc\n").await.expect("write");

        let out = call(json!({ "file_path": path, "offset": 3 }))
            .await
            .expect("offset==line_count is valid");
        let body = text_of(out);
        assert!(body.contains("(showing 0 lines from offset 3 of 3)"));
    }

    #[tokio::test]
    async fn long_line_under_byte_cap_is_not_truncated() {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("long.txt");
        // 5000 chars renders to ~5010 bytes — well under the 64 KiB cap.
        let long_line: String = "x".repeat(5000);
        tokio::fs::write(&path, format!("{long_line}\n")).await.expect("write");

        let out = call(json!({ "file_path": path })).await.expect("read");
        let body = text_of(out);
        assert!(
            body.contains(&long_line),
            "expected the full 5000-x line intact, got: {}…",
            &body[..body.len().min(200)],
        );
        assert!(!body.contains("[line truncated"), "unexpected truncation marker: {body}",);
    }

    #[tokio::test]
    async fn line_exceeding_byte_cap_renders_partial_with_marker() {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("giant.txt");
        // 100 KB single line — well over the 64 KiB byte cap.
        let giant_line: String = "y".repeat(100 * 1024);
        tokio::fs::write(&path, format!("{giant_line}\n")).await.expect("write");

        let out = call(json!({ "file_path": path })).await.expect("read");
        let body = text_of(out);
        // Body should contain the line prefix + a long run of `y`s
        // (the partial-line content) + the marker + the cap footer.
        // The substantial `y`-run check guards against a regression
        // where the slicer emits zero content bytes.
        assert!(
            body.contains("     1→"),
            "expected line-1 prefix, last 200 bytes: {}",
            &body[body.len().saturating_sub(200)..],
        );
        assert!(
            body.contains(&"y".repeat(50_000)),
            "expected a long run of input chars in the partial line",
        );
        assert!(
            body.contains(LINE_TRUNCATED_SUFFIX),
            "expected per-line cap marker, last 200 bytes: {}",
            &body[body.len().saturating_sub(200)..],
        );
        assert!(
            body.contains("lines 1–1 of 1"),
            "footer should pin the lineno range, last 200 bytes: {}",
            &body[body.len().saturating_sub(200)..],
        );
        assert!(
            body.contains("output cap of"),
            "expected output-cap footer, last 200 bytes: {}",
            &body[body.len().saturating_sub(200)..],
        );
        // Hard cap: total output never exceeds the byte budget plus a
        // small footer overhead (~150 bytes for the footer line).
        assert!(
            body.len() <= MAX_OUTPUT_BYTES + 512,
            "body length {} exceeds cap with footer overhead",
            body.len(),
        );
    }

    #[tokio::test]
    async fn limit_above_cap_invalid_arguments() {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("any.txt");
        tokio::fs::write(&path, "a\n").await.expect("write");

        let err = call(json!({ "file_path": path, "limit": DEFAULT_LIMIT + 1 }))
            .await
            .expect_err("limit > cap");
        assert!(matches!(err, ToolError::InvalidArguments { .. }));
    }

    #[tokio::test]
    async fn caps_rendered_output_at_byte_limit() {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("fat.txt");
        // Each line is 1000 chars of payload + line number prefix; 200
        // lines is ~200 KiB rendered — well over the 64 KiB cap.
        let chunk: String = "x".repeat(1000);
        let body: String = (0..200).map(|_| format!("{chunk}\n")).collect();
        tokio::fs::write(&path, body).await.expect("write");

        let out = call(json!({ "file_path": path, "limit": DEFAULT_LIMIT })).await.expect("read");
        let body = text_of(out);
        assert!(
            body.contains("output cap of"),
            "expected output-cap footer, got: {}",
            &body[body.len().saturating_sub(200)..]
        );
        assert!(
            body.len() <= MAX_OUTPUT_BYTES + 256,
            "body length {} exceeds cap {} by more than footer overhead",
            body.len(),
            MAX_OUTPUT_BYTES
        );
    }

    #[tokio::test]
    async fn limit_zero_invalid_arguments() {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("any.txt");
        tokio::fs::write(&path, "a\n").await.expect("write");

        let err = call(json!({ "file_path": path, "limit": 0 })).await.expect_err("limit == 0");
        assert!(matches!(err, ToolError::InvalidArguments { .. }));
    }

    #[tokio::test]
    async fn strips_carriage_returns_on_crlf_files() {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("crlf.txt");
        tokio::fs::write(&path, "alpha\r\nbeta\r\n").await.expect("write");

        let out = call(json!({ "file_path": path })).await.expect("read");
        let body = text_of(out);
        assert!(body.contains("     1→alpha\n"));
        assert!(body.contains("     2→beta\n"));
        assert!(!body.contains('\r'), "no carriage returns in rendered body");
    }
}
