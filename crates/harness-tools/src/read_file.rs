//! `read_file`: page through a UTF-8 text file.

use std::fmt::Write as _;
use std::path::PathBuf;

use harness_core::Cx;
use harness_core::Tool;
use harness_core::ToolError;
use harness_core::input_schema_for;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;
use serde_json::json;
use tokio_util::sync::CancellationToken;

use crate::BuildError;
use crate::error::execution_failed;
use crate::error::failed;
use crate::error::invalid_arguments;

// Description adapted from Pi; see THIRD_PARTY_NOTICES.
fn description(options: &ReadFileOptions) -> String {
    format!(
        "Read the contents of a regular UTF-8 text file of at most {}. Returns text with one-based line numbers; offset is zero-based. Output is truncated to {} lines or {}, whichever is hit first, plus a continuation footer. Use offset/limit for large files. A line too long for a page of its own is cut, and the rest of it cannot be read.",
        crate::byte_size(options.files.max_file_bytes),
        options.max_lines,
        crate::byte_size(options.max_output_bytes as u64),
    )
}

#[cfg(test)]
const MAX_FILE_BYTES: u64 = 10 * 1024 * 1024;
const MAX_OUTPUT_BYTES: usize = 64 * 1024;
const DEFAULT_LIMIT: usize = 2000;
/// Ends a line too long for a page of its own, which is all its page shows.
const LINE_TRUNCATED_SUFFIX: &str = "… [line truncated, output cap hit]";

/// What `read_file` takes.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReadFileInput {
    /// File path, absolute or relative to the configured working directory. `.` and `..` are
    /// resolved by name, without following symlinks; no ~ or environment-variable expansion.
    pub file_path: PathBuf,
    /// Line number to start reading from (0-indexed)
    #[serde(default)]
    pub offset: usize,
    /// Maximum number of lines to read
    #[serde(default)]
    pub limit: Option<usize>,
}

/// The `read_file` tool. Reads any file the host process can read, unconfined, with its
/// authority.
pub struct ReadFileTool {
    cwd: PathBuf,
    options: ReadFileOptions,
    description: String,
}

/// File and rendered text limits for [`ReadFileTool`].
#[derive(Clone, Debug)]
pub struct ReadFileOptions {
    /// Maximum source file size.
    pub files: crate::FileOptions,
    /// Maximum lines per page. Defaults to 2000.
    pub max_lines: usize,
    /// Maximum rendered line bytes, excluding the continuation footer (at most 256 bytes).
    pub max_output_bytes: usize,
}

impl Default for ReadFileOptions {
    fn default() -> Self {
        Self {
            files: crate::FileOptions::default(),
            max_lines: DEFAULT_LIMIT,
            max_output_bytes: MAX_OUTPUT_BYTES,
        }
    }
}

impl ReadFileTool {
    /// Creates an unconfined reader with an absolute working directory and `options`. A call reads
    /// the path [`resolve_path`](crate::resolve_path) gives for its `file_path` against the
    /// canonical form of `cwd`.
    pub fn new(cwd: impl Into<PathBuf>, options: ReadFileOptions) -> Result<Self, BuildError> {
        options.files.validate()?;
        if options.max_lines == 0 || options.max_output_bytes < 128 {
            return Err(BuildError::InvalidOptions(
                "max_lines must be positive and max_output_bytes at least 128".into(),
            ));
        }
        let description = description(&options);
        Ok(Self { cwd: crate::filesystem::working_directory(cwd.into())?, options, description })
    }
}

impl Tool for ReadFileTool {
    type Input = ReadFileInput;
    type Output = String;

    fn name(&self) -> &str {
        "read_file"
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn input_schema(&self) -> Value {
        let max = self.options.max_lines;
        let limit = json!({"type": "integer", "minimum": 1, "maximum": max, "default": max});
        crate::refine(input_schema_for::<ReadFileInput>(), "limit", limit)
    }

    async fn call(&self, input: ReadFileInput, cx: Cx) -> Result<String, ToolError> {
        let ReadFileInput { file_path, offset, limit } = input;
        let limit = limit.unwrap_or(self.options.max_lines);
        if limit == 0 || limit > self.options.max_lines {
            return Err(invalid_arguments(format!(
                "limit must be in 1..={}",
                self.options.max_lines
            )));
        }
        read_file_with_options(
            crate::resolve_path(&self.cwd, &file_path)?,
            offset,
            limit,
            cx.cancel_token(),
            self.options.clone(),
        )
        .await
    }
}

#[cfg(test)]
async fn read_file(
    path: &std::path::Path,
    offset: usize,
    limit: usize,
    cancel: CancellationToken,
) -> Result<String, ToolError> {
    read_file_with_options(path.into(), offset, limit, cancel, ReadFileOptions::default()).await
}

async fn read_file_with_options(
    path: PathBuf,
    offset: usize,
    limit: usize,
    cancel: CancellationToken,
    options: ReadFileOptions,
) -> Result<String, ToolError> {
    if !path.is_absolute() {
        return Err(failed(json!({"kind":"path_not_absolute", "path":path.display().to_string()})));
    }
    crate::filesystem::check_cancel(&cancel)?;
    tokio::task::spawn_blocking(move || {
        crate::filesystem::check_cancel(&cancel)?;
        let contents = crate::filesystem::read_text(&path, options.files.max_file_bytes)?;
        crate::filesystem::check_cancel(&cancel)?;
        format_page(&contents, offset, limit, &path, options.max_output_bytes)
    })
    .await
    .map_err(|e| execution_failed(format!("read worker: {e}")))?
}

fn format_page(
    contents: &str,
    offset: usize,
    limit: usize,
    path: &std::path::Path,
    max_output_bytes: usize,
) -> Result<String, ToolError> {
    let lines: Vec<&str> = split_lines(contents);
    let line_count = lines.len();
    if offset > line_count {
        return Err(failed(json!({
            "kind": "invalid_offset",
            "path": path.display().to_string(),
            "offset": offset,
            "line_count": line_count,
        })));
    }
    let nominal_end = offset.saturating_add(limit).min(line_count);
    let mut out = String::new();
    let mut actual_end = offset;
    let mut byte_capped = false;
    for raw in &lines[offset..nominal_end] {
        let lineno = actual_end + 1;
        let line_len = formatted_line_len(lineno, raw);
        let remaining = max_output_bytes.saturating_sub(out.len());
        if line_len > remaining {
            // The next page shows the line whole, unless no page can.
            if out.is_empty() {
                emit_partial_line(&mut out, lineno, raw, remaining);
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
            "(showing lines {}–{actual_end} of {line_count}; output cap of {max_output_bytes} bytes hit; pass offset {actual_end} to continue)",
            offset + 1,
        )
    } else if actual_end < line_count {
        writeln!(
            &mut out,
            "(showing lines {}–{actual_end} of {line_count}; pass offset {actual_end} to continue)",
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
    // A rendered line is `{lineno:>6}→{content}\n`: a 6-character line number field, the
    // 3-byte `→`, the content, and the 1-byte `\n`.
    6.max(decimal_digits(lineno)) + "→".len() + content.len() + 1
}

/// Appends to `out` as much of `raw` as fits in `budget` bytes with its line number and
/// [`LINE_TRUNCATED_SUFFIX`].
fn emit_partial_line(out: &mut String, lineno: usize, raw: &str, budget: usize) {
    let overhead = formatted_line_len(lineno, "") + LINE_TRUNCATED_SUFFIX.len();
    let end = raw.floor_char_boundary(budget.saturating_sub(overhead));
    writeln!(out, "{lineno:>6}→{}{LINE_TRUNCATED_SUFFIX}", &raw[..end])
        .expect("writing to String is infallible");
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
    use hegel::generators as gs;
    use tempfile::TempDir;
    use tokio_util::sync::CancellationToken;

    use super::*;

    async fn call(args: Value) -> Result<String, ToolError> {
        let ReadFileInput { file_path, offset, limit } =
            serde_json::from_value(args).map_err(invalid_arguments)?;
        let limit = limit.unwrap_or(DEFAULT_LIMIT);
        if limit == 0 || limit > DEFAULT_LIMIT {
            return Err(invalid_arguments(format!(
                "limit must be in 1..={DEFAULT_LIMIT}, got {limit}"
            )));
        }
        read_file(&file_path, offset, limit, CancellationToken::new()).await
    }

    /// Reads page after page, each from the offset the last one's footer gives.
    #[hegel::test(test_cases = 500)]
    fn following_the_footer_shows_every_line_once(tc: hegel::TestCase) {
        const CAP: usize = 128;
        let line = gs::text().alphabet("aé€").max_size(80);
        let lines: Vec<String> = tc.draw(gs::vecs(line).max_size(12));
        let limit = tc.draw(gs::integers::<usize>().min_value(1).max_value(5));
        let contents: String = lines.iter().map(|line| format!("{line}\n")).collect();
        let (mut offset, mut seen) = (0, 0);
        loop {
            let page = format_page(&contents, offset, limit, "f".as_ref(), CAP).unwrap();
            let (body, footer) = page.trim_end().rsplit_once('\n').unwrap_or(("", page.trim_end()));
            assert!(body.len() < CAP, "{page}");
            for shown in body.lines() {
                let (number, text) = shown.split_once('→').unwrap();
                let line = &lines[seen];
                seen += 1;
                assert_eq!(number.trim().parse(), Ok(seen));
                match text.strip_suffix(LINE_TRUNCATED_SUFFIX) {
                    None => assert_eq!(text, line),
                    Some(start) => {
                        assert!(formatted_line_len(seen, line) > CAP && line.starts_with(start));
                    }
                }
            }
            let Some((_, next)) = footer.split_once("pass offset ") else { break };
            offset = next.strip_suffix(" to continue)").unwrap().parse().unwrap();
            assert_eq!(offset, seen);
        }
        assert_eq!(seen, lines.len());
    }

    #[tokio::test]
    async fn formats_small_file_with_line_numbers() {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("hi.txt");
        tokio::fs::write(&path, "alpha\nbeta\n").await.expect("write");

        let out = call(json!({ "file_path": path })).await.expect("read");
        let body = out;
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
        let rendered = out;
        assert!(rendered.contains("     6→line6"));
        assert!(rendered.contains("     8→line8"));
        assert!(!rendered.contains("line9"));
        assert!(
            rendered.trim_end().ends_with("(showing lines 6–8 of 20; pass offset 8 to continue)")
        );
    }

    #[tokio::test]
    async fn rejects_relative_path() {
        let err = call(json!({ "file_path": "relative/path.txt" }))
            .await
            .expect_err("relative path must be rejected");
        match err {
            ToolError::Failed { value, .. } => {
                let value = value.to_json();
                assert_eq!(value["kind"], "path_not_absolute");
            }
            other => panic!("expected a structured failure, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn rejects_missing_file() {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("ghost.txt");

        let err =
            call(json!({ "file_path": path })).await.expect_err("missing file must be rejected");
        match err {
            ToolError::Failed { value, .. } => {
                let value = value.to_json();
                assert_eq!(value["kind"], "file_not_found")
            }
            other => panic!("expected a structured failure, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn rejects_directory() {
        let dir = TempDir::new().expect("tempdir");
        let err =
            call(json!({ "file_path": dir.path() })).await.expect_err("directory must be rejected");
        match err {
            ToolError::Failed { value, .. } => {
                let value = value.to_json();
                assert_eq!(value["kind"], "is_directory")
            }
            other => panic!("expected a structured failure, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn rejects_non_utf8() {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("bin.dat");
        tokio::fs::write(&path, [0x80u8, 0x81, 0x82]).await.expect("write");

        let err = call(json!({ "file_path": path })).await.expect_err("non-utf8 must be rejected");
        match err {
            ToolError::Failed { value, .. } => {
                let value = value.to_json();
                assert_eq!(value["kind"], "not_utf8")
            }
            other => panic!("expected a structured failure, got {other:?}"),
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
            ToolError::Failed { value, .. } => {
                let value = value.to_json();
                assert_eq!(value["kind"], "file_too_large");
                assert_eq!(value["max_bytes"], MAX_FILE_BYTES);
                assert!(value["size_bytes"].as_u64().expect("size_bytes") > MAX_FILE_BYTES);
            }
            other => panic!("expected a structured failure, got {other:?}"),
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
            ToolError::Failed { value, .. } => {
                let value = value.to_json();
                assert_eq!(value["kind"], "invalid_offset");
                assert_eq!(value["offset"], 99);
                assert_eq!(value["line_count"], 3);
            }
            other => panic!("expected a structured failure, got {other:?}"),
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
        let body = out;
        assert!(body.contains("(showing 0 lines from offset 3 of 3)"));
    }

    #[tokio::test]
    async fn long_line_under_byte_cap_is_not_truncated() {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("long.txt");
        // 5000 characters render to about 5010 bytes, under the 64 KiB cap.
        let long_line: String = "x".repeat(5000);
        tokio::fs::write(&path, format!("{long_line}\n")).await.expect("write");

        let out = call(json!({ "file_path": path })).await.expect("read");
        let body = out;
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
        // One 100 KB line, over the 64 KiB cap.
        let giant_line: String = "y".repeat(100 * 1024);
        tokio::fs::write(&path, format!("{giant_line}\n")).await.expect("write");

        let out = call(json!({ "file_path": path })).await.expect("read");
        let body = out;
        // The output holds the line number prefix, a long run of `y`s from the partial line,
        // the marker and the cap footer. The `y`s show the partial line's content is emitted,
        // not just the marker.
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
        // The output never exceeds the byte budget plus the footer line, about 150 bytes.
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
        assert!(err.to_string().starts_with("invalid arguments:"), "{err}");
    }

    #[tokio::test]
    async fn caps_rendered_output_at_byte_limit() {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("fat.txt");
        // 200 lines of 1000 characters and a line number prefix render to about 200 KiB, over
        // the 64 KiB cap.
        let chunk: String = "x".repeat(1000);
        let body: String = (0..200).map(|_| format!("{chunk}\n")).collect();
        tokio::fs::write(&path, body).await.expect("write");

        let out = call(json!({ "file_path": path, "limit": DEFAULT_LIMIT })).await.expect("read");
        let body = out;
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
        assert!(err.to_string().starts_with("invalid arguments:"), "{err}");
    }

    #[tokio::test]
    async fn strips_carriage_returns_on_crlf_files() {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("crlf.txt");
        tokio::fs::write(&path, "alpha\r\nbeta\r\n").await.expect("write");

        let out = call(json!({ "file_path": path })).await.expect("read");
        let body = out;
        assert!(body.contains("     1→alpha\n"));
        assert!(body.contains("     2→beta\n"));
        assert!(!body.contains('\r'), "no carriage returns in rendered body");
    }
}
