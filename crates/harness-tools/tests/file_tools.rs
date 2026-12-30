//! Public file and shell tool contracts.
use std::sync::Arc;
use std::time::Duration;

use harness_core::Cx;
use harness_core::DynTool;
use harness_core::Harness;
use harness_core::NoopJournal;
use harness_core::Tool;
use harness_tools::BashOptions;
use harness_tools::BashTool;
use harness_tools::BuildError;
use harness_tools::EditTool;
use harness_tools::FileOptions;
use harness_tools::ReadFileOptions;
use harness_tools::ReadFileTool;
use harness_tools::WriteFileTool;
use harness_tools::apply_edits;
use harness_tools::resolve_path;
use harness_tools::unified_diff;
use serde_json::Value;
use serde_json::json;

fn structured(value: &harness_core::ToolValue) -> Value {
    value.to_json().unwrap()
}

#[tokio::test]
async fn relative_paths_round_trip_utf8_with_exact_editing_and_paging() {
    let dir = tempfile::tempdir().unwrap();
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let cx = Cx::for_test(&harness);
    let write = WriteFileTool::new(dir.path(), FileOptions::default()).unwrap();
    let edit = EditTool::new(dir.path(), FileOptions::default()).unwrap();
    let read =
        ReadFileTool::new(dir.path(), ReadFileOptions { max_lines: 1, ..Default::default() })
            .unwrap();
    let contents = "α\r\nsecond\r\n";
    let out = write
        .invoke(json!({"file_path":"nested/file", "content":contents}), cx.clone())
        .await
        .unwrap();
    assert_eq!(structured(&out)["bytes_written"], contents.len());
    edit.invoke(
        json!({"file_path":"nested/file", "edits":[{"old_text":"second", "new_text":"二"}]}),
        cx.clone(),
    )
    .await
    .unwrap();
    assert_eq!(std::fs::read_to_string(dir.path().join("nested/file")).unwrap(), "α\r\n二\r\n");
    let page = read.invoke(json!({"file_path":"nested/file", "offset":1}), cx).await.unwrap();
    assert!(page.to_string().contains("     2→二\n"));
    assert_eq!(read.input_schema()["properties"]["limit"]["maximum"], 1);
    harness.shutdown().await;
}

#[tokio::test]
async fn file_limits_reject_growth_without_modifying_the_original() {
    let dir = tempfile::tempdir().unwrap();
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let cx = Cx::for_test(&harness);
    let options = FileOptions { max_file_bytes: 4 };
    let write = WriteFileTool::new(dir.path(), options.clone()).unwrap();
    let edit = EditTool::new(dir.path(), options).unwrap();
    write.invoke(json!({"file_path":"file", "content":"xx"}), cx.clone()).await.unwrap();
    assert!(
        write.invoke(json!({"file_path":"file", "content":"12345"}), cx.clone()).await.is_err()
    );
    assert!(
        edit.invoke(
            json!({"file_path":"file", "edits":[{"old_text":"xx", "new_text":"12345"}]}),
            cx.clone()
        )
        .await
        .is_err()
    );
    assert_eq!(std::fs::read_to_string(dir.path().join("file")).unwrap(), "xx");
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    harness.shutdown().await;
}

#[tokio::test]
async fn cancelled_calls_do_not_write_or_spawn() {
    let dir = tempfile::tempdir().unwrap();
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let cx = Cx::for_test(&harness);
    cx.cancel(cx.agent_id()).unwrap();
    let write = WriteFileTool::new(dir.path(), FileOptions::default()).unwrap();
    let error = write
        .invoke(json!({"file_path":"nested/no", "content":"x"}), cx.clone())
        .await
        .unwrap_err();
    assert!(error.to_string().contains("cancelled"));
    assert!(!dir.path().join("nested").exists());
    let bash = BashTool::new(dir.path(), BashOptions::default()).unwrap();
    assert!(bash.invoke(json!({"command":"touch spawned"}), cx).await.is_err());
    assert!(!dir.path().join("spawned").exists());
    harness.shutdown().await;
}

#[tokio::test]
async fn public_schemas_and_parsers_reject_unknown_fields() {
    let dir = tempfile::tempdir().unwrap();
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let cx = Cx::for_test(&harness);
    let tools: Vec<(Box<dyn DynTool>, Value)> = vec![
        (
            Box::new(ReadFileTool::new(dir.path(), ReadFileOptions::default()).unwrap()),
            json!({"file_path":"x", "unknown":true}),
        ),
        (
            Box::new(WriteFileTool::new(dir.path(), FileOptions::default()).unwrap()),
            json!({"file_path":"x", "content":"x", "unknown":true}),
        ),
        (
            Box::new(EditTool::new(dir.path(), FileOptions::default()).unwrap()),
            json!({"file_path":"x", "edits":[{"old_text":"a", "new_text":"b"}], "unknown":true}),
        ),
        (
            Box::new(BashTool::new(dir.path(), BashOptions::default()).unwrap()),
            json!({"command":"true", "unknown":true}),
        ),
    ];
    for (tool, input) in tools {
        assert_eq!(tool.spec().input_schema["additionalProperties"], false);
        assert!(
            tool.invoke(input, cx.clone()).await.unwrap_err().to_string().contains("unknown field")
        );
    }
    assert!(!dir.path().join("x").exists());
    harness.shutdown().await;
}

#[tokio::test]
async fn binary_and_oversized_reads_fail_and_output_limits_apply() {
    let dir = tempfile::tempdir().unwrap();
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let cx = Cx::for_test(&harness);
    std::fs::write(dir.path().join("binary"), [255]).unwrap();
    std::fs::write(dir.path().join("text"), "🦀".repeat(500)).unwrap();
    let read = ReadFileTool::new(
        dir.path(),
        ReadFileOptions { max_output_bytes: 128, ..Default::default() },
    )
    .unwrap();
    assert!(
        read.invoke(json!({"file_path":"binary"}), cx.clone())
            .await
            .unwrap_err()
            .to_string()
            .contains("not_utf8")
    );
    let out = read.invoke(json!({"file_path":"text"}), cx.clone()).await.unwrap();
    assert!(out.to_string().contains("line truncated"));
    assert!(out.to_string().len() <= 128 + 256);
    let small = ReadFileTool::new(
        dir.path(),
        ReadFileOptions { files: FileOptions { max_file_bytes: 4 }, ..Default::default() },
    )
    .unwrap();
    assert!(
        small
            .invoke(json!({"file_path":"text"}), cx)
            .await
            .unwrap_err()
            .to_string()
            .contains("file_too_large")
    );
    harness.shutdown().await;
}

#[test]
fn descriptions_state_the_configured_limits() {
    let dir = tempfile::tempdir().unwrap();
    let files = FileOptions { max_file_bytes: 3 * 1024 * 1024 };
    let read = ReadFileTool::new(
        dir.path(),
        ReadFileOptions { files: files.clone(), max_lines: 70, max_output_bytes: 5000 },
    )
    .unwrap();
    let read = read.description();
    assert!(read.contains("at most 3 MiB"), "{read}");
    assert!(read.contains("70 lines or 5000 bytes"), "{read}");
    let write = WriteFileTool::new(dir.path(), files.clone()).unwrap();
    assert!(write.description().contains("at most 3 MiB"), "{}", write.description());
    let edit = EditTool::new(dir.path(), files).unwrap();
    assert!(edit.description().contains("at most 3 MiB"), "{}", edit.description());
    let bash = BashTool::new(
        dir.path(),
        BashOptions {
            max_output_bytes: 8 * 1024,
            default_timeout: Duration::from_millis(900),
            max_timeout: Duration::from_millis(1800),
            ..BashOptions::default()
        },
    )
    .unwrap();
    let bash = bash.description();
    assert!(bash.contains("first 8 KiB"), "{bash}");
    assert!(bash.contains("at most 1800; the default is 900"), "{bash}");
}

#[test]
fn invalid_configuration_fails_at_construction() {
    let dir = tempfile::tempdir().unwrap();
    assert!(matches!(
        ReadFileTool::new("relative", ReadFileOptions::default()),
        Err(BuildError::NotADirectory(_))
    ));
    assert!(matches!(
        BashTool::new(dir.path().join("absent"), BashOptions::default()),
        Err(BuildError::NotADirectory(_))
    ));
    assert!(matches!(
        WriteFileTool::new(dir.path(), FileOptions { max_file_bytes: 0 }),
        Err(BuildError::InvalidOptions(_))
    ));
    assert!(matches!(
        ReadFileTool::new(dir.path(), ReadFileOptions { max_lines: 0, ..Default::default() }),
        Err(BuildError::InvalidOptions(_))
    ));
    assert!(matches!(
        ReadFileTool::new(
            dir.path(),
            ReadFileOptions { max_output_bytes: 0, ..Default::default() }
        ),
        Err(BuildError::InvalidOptions(_))
    ));
    assert!(matches!(
        BashTool::new(
            dir.path(),
            BashOptions { max_timeout: Duration::from_millis(1), ..Default::default() }
        ),
        Err(BuildError::InvalidOptions(_))
    ));
    let under_a_millisecond =
        BashOptions { default_timeout: Duration::from_micros(500), ..Default::default() };
    assert!(matches!(
        BashTool::new(dir.path(), under_a_millisecond),
        Err(BuildError::InvalidOptions(_))
    ));
}

#[tokio::test]
async fn bash_refuses_a_missing_command_and_a_timeout_out_of_range() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let bash = BashTool::new(std::env::temp_dir(), BashOptions::default()).unwrap();
    for input in [
        json!({}),
        json!({"command":"echo hi", "timeout_ms":0}),
        json!({"command":"echo hi", "timeout_ms":600_001}),
    ] {
        let error = bash.invoke(input, Cx::for_test(&harness)).await.unwrap_err();
        assert!(error.to_string().starts_with("invalid arguments:"), "{error}");
    }
    harness.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn bash_uses_explicit_environment_directory_and_limits() {
    let dir = tempfile::tempdir().unwrap();
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let bash = BashTool::new(
        dir.path(),
        BashOptions {
            max_output_bytes: 4,
            environment: Some(
                [
                    ("PATH".into(), "/usr/bin:/bin".into()),
                    ("KEEP".into(), "keep".into()),
                    ("REMOVE".into(), "secret".into()),
                ]
                .into(),
            ),
            remove_env: vec!["REMOVE".into()],
            ..Default::default()
        },
    )
    .unwrap();
    let out = bash.invoke(json!({"command":"test -z \"$REMOVE\" && printf %s \"$KEEP\" > result; printf abcdef; printf ghijkl >&2"}), Cx::for_test(&harness)).await.unwrap();
    let result = structured(&out);
    assert!(result["stdout"].as_str().unwrap().starts_with("abcd\n"));
    assert!(result["stderr"].as_str().unwrap().starts_with("ghij\n"));
    assert_eq!(result["stdout_truncated"], true);
    assert_eq!(result["stderr_truncated"], true);
    assert_eq!(std::fs::read_to_string(dir.path().join("result")).unwrap(), "keep");
    harness.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn symlink_edits_and_writes_preserve_target_permissions() {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::fs::symlink;
    let dir = tempfile::tempdir().unwrap();
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let cx = Cx::for_test(&harness);
    let path = dir.path().join("target");
    std::fs::write(&path, "before").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
    symlink(&path, dir.path().join("link")).unwrap();
    EditTool::new(dir.path(), FileOptions::default())
        .unwrap()
        .invoke(
            json!({"file_path":"link", "edits":[{"old_text":"before", "new_text":"edited"}]}),
            cx.clone(),
        )
        .await
        .unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "edited");
    WriteFileTool::new(dir.path(), FileOptions::default())
        .unwrap()
        .invoke(json!({"file_path":"link", "content":"written"}), cx)
        .await
        .unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "written");
    assert!(std::fs::symlink_metadata(dir.path().join("link")).unwrap().is_symlink());
    assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o640);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
    harness.shutdown().await;
}

// APFS rejects non-UTF-8 filenames; Linux filesystems support this case.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn non_utf8_working_directory_does_not_panic_after_write() {
    use std::os::unix::ffi::OsStringExt;
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join(std::ffi::OsString::from_vec(vec![0xff]));
    std::fs::create_dir(&cwd).unwrap();
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let cx = Cx::for_test(&harness);
    let out = WriteFileTool::new(&cwd, FileOptions::default())
        .unwrap()
        .invoke(json!({"file_path":"file", "content":"abc"}), cx.clone())
        .await
        .unwrap();
    assert_eq!(structured(&out)["bytes_written"], 3);
    let error = ReadFileTool::new(&cwd, ReadFileOptions::default())
        .unwrap()
        .invoke(json!({"file_path":"absent"}), cx)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("file_not_found"));
    harness.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn fifo_read_and_edit_fail_without_blocking_other_mutations() {
    use std::os::unix::ffi::OsStrExt;
    let dir = tempfile::tempdir().unwrap();
    let fifo = dir.path().join("fifo");
    let path = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
    // SAFETY: path is a NUL-terminated name within the temporary directory.
    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let cx = Cx::for_test(&harness);
    let read = ReadFileTool::new(dir.path(), ReadFileOptions::default()).unwrap();
    let edit = EditTool::new(dir.path(), FileOptions::default()).unwrap();
    let calls = async {
        let error = read.invoke(json!({"file_path":"fifo"}), cx.clone()).await.unwrap_err();
        assert!(error.to_string().contains("not_regular_file"));
        let edits = json!([{"old_text":"a", "new_text":"b"}]);
        let input = json!({"file_path":"fifo", "edits":edits});
        let error = edit.invoke(input, cx.clone()).await.unwrap_err();
        assert!(error.to_string().contains("not_regular_file"));
        let write = WriteFileTool::new(dir.path(), FileOptions::default()).unwrap();
        write.invoke(json!({"file_path":"file", "content":"x"}), cx.clone()).await.unwrap();
    };
    // Only a call that waits for a writer to open the FIFO takes this long. Opening it lets that
    // call end, so the test fails instead of hanging as the runtime waits for its thread.
    if tokio::time::timeout(Duration::from_secs(60), calls).await.is_err() {
        use std::os::unix::fs::OpenOptionsExt;
        let mut open = std::fs::OpenOptions::new();
        let _writer = open.read(true).write(true).custom_flags(libc::O_NONBLOCK).open(&fifo);
        panic!("a file tool blocked opening a FIFO");
    }
    harness.shutdown().await;
}

#[tokio::test]
async fn edit_batch_contract_and_failures_leave_original_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("file");
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let cx = Cx::for_test(&harness);
    let edit = EditTool::new(dir.path(), FileOptions::default()).unwrap();
    assert_eq!(edit.name(), "edit");
    assert_eq!(edit.input_schema()["required"], json!(["file_path", "edits"]));
    for batch in [
        json!([]),
        json!([{"old_text":"a", "new_text":"A"}, {"old_text":"missing", "new_text":"B"}]),
        json!([{"old_text":"ab", "new_text":"A"}, {"old_text":"bc", "new_text":"B"}]),
        json!([{"old_text":"a", "new_text":"A"}, {"old_text":"a", "new_text":"B"}]),
        json!([{"old_text":"", "new_text":"A"}]),
        json!([{"old_text":"abc", "new_text":"abc"}]),
        json!([{"old_text":"a", "new_text":"A", "replace_all":true}]),
    ] {
        std::fs::write(&path, "abc").unwrap();
        assert!(edit.invoke(json!({"file_path":"file", "edits":batch}), cx.clone()).await.is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "abc");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }
    assert!(
        edit.invoke(json!({"file_path":"file", "old_string":"a", "new_string":"A"}), cx.clone())
            .await
            .is_err()
    );
    assert!(
        edit.invoke(
            json!({"file_path":"file", "edits":[{"oldText":"a", "newText":"A"}]}),
            cx.clone()
        )
        .await
        .is_err()
    );
    let out = edit.invoke(json!({"file_path":"file", "edits":[{"old_text":"a", "new_text":"c"},{"old_text":"c", "new_text":"a"}]}), cx.clone()).await.unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "cba");
    let path_text = path.canonicalize().unwrap().display().to_string();
    assert_eq!(
        structured(&out),
        json!({
            "path": path_text,
            "diff": String::from(
                "--- file\n+++ file\n@@ -1 +1 @@\n-abc\n\\ No newline at end of file\n+cba\n\\ No newline at end of file\n"
            ),
        })
    );
    cx.cancel(cx.agent_id()).unwrap();
    assert!(
        edit.invoke(json!({"file_path":"file", "edits":[{"old_text":"c", "new_text":"C"}]}), cx)
            .await
            .is_err()
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "cba");
    harness.shutdown().await;
}

#[tokio::test]
async fn edit_rejects_missing_nonregular_binary_and_oversized_files() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("directory")).unwrap();
    std::fs::write(dir.path().join("binary"), [255]).unwrap();
    std::fs::write(dir.path().join("large"), "abcde").unwrap();
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let cx = Cx::for_test(&harness);
    let edit = EditTool::new(dir.path(), FileOptions { max_file_bytes: 4 }).unwrap();
    for (path, kind) in [
        ("missing", "file_not_found"),
        ("directory", "is_directory"),
        ("binary", "not_utf8"),
        ("large", "file_too_large"),
    ] {
        let error = edit
            .invoke(json!({"file_path":path,"edits":[{"old_text":"a","new_text":"b"}]}), cx.clone())
            .await
            .unwrap_err();
        assert!(error.to_string().contains(kind), "{error}");
    }
    assert_eq!(std::fs::read(dir.path().join("binary")).unwrap(), [255]);
    assert_eq!(std::fs::read_to_string(dir.path().join("large")).unwrap(), "abcde");
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 3);
    harness.shutdown().await;
}

#[tokio::test]
async fn a_guard_can_resolve_an_edit_and_preview_its_result() {
    let dir = tempfile::tempdir().unwrap();
    let canonical = dir.path().canonicalize().unwrap();
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let cx = Cx::for_test(&harness);
    let edit = EditTool::new(dir.path(), FileOptions::default()).unwrap();
    std::fs::write(dir.path().join("file"), "one\ntwo\n").unwrap();
    let input = json!({"file_path":"sub/../file", "edits":[{"old_text":"two", "new_text":"2"}]});

    let parsed: harness_tools::EditInput = serde_json::from_value(input.clone()).unwrap();
    let path = resolve_path(&canonical, &parsed.file_path).unwrap();
    assert_eq!(path, canonical.join("file"));
    let before = std::fs::read_to_string(&path).unwrap();
    let preview = apply_edits(&before, &parsed.edits, 1024).unwrap();
    assert_eq!(preview, "one\n2\n");

    let out = edit.invoke(input, cx).await.unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), preview);
    assert_eq!(structured(&out)["path"], path.display().to_string());
    assert_eq!(structured(&out)["diff"], unified_diff("sub/../file", &before, &preview));
    harness.shutdown().await;
}

#[tokio::test]
async fn write_returns_a_diff_from_the_previous_contents() {
    let dir = tempfile::tempdir().unwrap();
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let cx = Cx::for_test(&harness);
    let write = WriteFileTool::new(dir.path(), FileOptions { max_file_bytes: 8 }).unwrap();

    let out = write.invoke(json!({"file_path":"./f", "content":"a\nb\n"}), cx.clone()).await;
    assert_eq!(structured(&out.unwrap())["diff"], Value::Null, "a new file has no diff");
    let out = write.invoke(json!({"file_path":"f", "content":"a\nc\n"}), cx.clone()).await;
    assert_eq!(structured(&out.unwrap())["diff"], "--- f\n+++ f\n@@ -1,2 +1,2 @@\n a\n-b\n+c\n");
    let out = write.invoke(json!({"file_path":"f", "content":"a\nc\n"}), cx.clone()).await;
    assert_eq!(structured(&out.unwrap())["diff"], "");

    std::fs::write(dir.path().join("binary"), [0xff]).unwrap();
    std::fs::write(dir.path().join("large"), "123456789").unwrap();
    for name in ["binary", "large"] {
        let out = write.invoke(json!({"file_path":name, "content":"text"}), cx.clone()).await;
        assert_eq!(structured(&out.unwrap())["diff"], Value::Null, "{name}");
        assert_eq!(std::fs::read_to_string(dir.path().join(name)).unwrap(), "text");
    }
    harness.shutdown().await;
}

#[tokio::test]
async fn the_diff_a_tool_returns_is_bounded() {
    let dir = tempfile::tempdir().unwrap();
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let cx = Cx::for_test(&harness);
    std::fs::write(dir.path().join("f"), "a long line of the old file\n".repeat(10_000)).unwrap();
    let write = WriteFileTool::new(dir.path(), FileOptions::default()).unwrap();
    let out = write.invoke(json!({"file_path":"f", "content":"new\n"}), cx.clone()).await.unwrap();
    let diff = structured(&out)["diff"].as_str().unwrap().to_string();
    assert!(diff.len() < 65 * 1024 && diff.ends_with("… [diff truncated]\n"), "{}", diff.len());

    let edit = EditTool::new(dir.path(), FileOptions::default()).unwrap();
    let edits = json!([{"old_text":"new", "new_text":"line\n".repeat(20_000)}]);
    let out = edit.invoke(json!({"file_path":"f", "edits":edits}), cx).await.unwrap();
    let diff = structured(&out)["diff"].as_str().unwrap().to_string();
    assert!(diff.len() < 65 * 1024 && diff.ends_with("… [diff truncated]\n"), "{}", diff.len());
    harness.shutdown().await;
}

#[tokio::test]
async fn file_tools_normalise_dot_dot_without_creating_directories() {
    let dir = tempfile::tempdir().unwrap();
    let canonical = dir.path().canonicalize().unwrap();
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let cx = Cx::for_test(&harness);
    let write = WriteFileTool::new(dir.path(), FileOptions::default()).unwrap();
    let read = ReadFileTool::new(dir.path(), ReadFileOptions::default()).unwrap();

    let out = write.invoke(json!({"file_path":"missing/../f", "content":"x\n"}), cx.clone()).await;
    assert_eq!(structured(&out.unwrap())["path"], canonical.join("f").display().to_string());
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    let page = read.invoke(json!({"file_path":"missing/./../f"}), cx).await.unwrap();
    assert!(page.to_string().contains("x"), "{page:?}");
    harness.shutdown().await;
}
