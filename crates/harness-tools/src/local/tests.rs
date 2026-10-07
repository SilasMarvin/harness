use harness_core::text_of;

use super::*;

fn fixture() -> (tempfile::TempDir, Vec<Arc<LocalTool>>) {
    let dir = tempfile::tempdir().unwrap();
    let tools = with_environment(
        dir.path().to_path_buf(),
        dir.path().to_path_buf(),
        BTreeMap::from([(OsString::from("PATH"), OsString::from("/usr/bin:/bin"))]),
    );
    (dir, tools)
}
async fn call(tools: &[Arc<LocalTool>], name: &str, input: Value) -> Result<Content, String> {
    tools.iter().find(|t| t.name() == name).unwrap().execute(input, CancellationToken::new()).await
}

#[test]
fn pi_golden_truncation_and_edit_fixtures() {
    let oracle: Value = serde_json::from_str(include_str!("../../tests/pi-0.84.4.json")).unwrap();
    for case in oracle["truncation"].as_array().unwrap() {
        for (key, tail) in [("head", false), ("tail", true)] {
            assert_eq!(
                serde_json::to_value(truncate::truncate(
                    case["text"].as_str().unwrap(),
                    tail,
                    OutputLimits::default()
                ))
                .unwrap(),
                case[key],
                "{key}"
            );
        }
    }
    for case in oracle["edits"].as_array().unwrap() {
        let edits: Vec<edit::Edit> = serde_json::from_value(case["edits"].clone()).unwrap();
        let result = edit::apply(case["text"].as_str().unwrap(), &edits, "fixture.txt");
        if let Some(error) = case["error"].as_str() {
            assert_eq!(result.unwrap_err(), error);
            continue;
        }
        let written = result.unwrap();
        assert_eq!(written, case["result"]["newContent"]);
    }
}
#[tokio::test]
async fn write_read_edit_and_failed_batch_preserve_file() {
    let (dir, tools) = fixture();
    let output =
        call(&tools, "write", json!({"path":"notes/a.txt","content":"é😀\nalpha\nbeta\n"}))
            .await
            .unwrap();
    assert_eq!(text_of(&output), "Successfully wrote 15 bytes to notes/a.txt");
    let output =
        call(&tools, "read", json!({"path":"notes/a.txt","offset":2,"limit":1})).await.unwrap();
    assert_eq!(text_of(&output), "alpha\n\n[2 more lines in file. Use offset=3 to continue.]");
    let before = std::fs::read(dir.path().join("notes/a.txt")).unwrap();
    assert!(call(&tools,"edit",json!({"path":"notes/a.txt","edits":[{"oldText":"alpha","newText":"A"},{"oldText":"missing","newText":"X"}]})).await.is_err());
    assert_eq!(std::fs::read(dir.path().join("notes/a.txt")).unwrap(), before);
    let output=call(&tools,"edit",json!({"path":"notes/a.txt","edits":[{"oldText":"alpha","newText":"beta"},{"oldText":"beta","newText":"alpha"}]})).await.unwrap();
    assert_eq!(text_of(&output), "Successfully replaced 2 block(s) in notes/a.txt.");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("notes/a.txt")).unwrap(),
        "é😀\nbeta\nalpha\n"
    );
}
#[tokio::test]
async fn reads_large_files_without_harness_size_cap_and_pages_exactly() {
    let (dir, tools) = fixture();
    let text = "x".repeat(11 * 1024 * 1024) + "\nlast";
    std::fs::write(dir.path().join("big"), text).unwrap();
    let output = call(&tools, "read", json!({"path":"big"})).await.unwrap();
    assert_eq!(
        text_of(&output),
        "[Line 1 is 11.0MB, exceeds 50.0KB limit. Use bash: sed -n '1p' big | head -c 51200]"
    );
    assert_eq!(
        text_of(&call(&tools, "read", json!({"path":"big","offset":2})).await.unwrap()),
        "last"
    );
    assert_eq!(
        call(&tools, "read", json!({"path":"big","offset":3})).await.err().unwrap(),
        "Offset 3 is beyond end of file (2 lines total)"
    );
    let many = (1..=2001).map(|i| i.to_string()).collect::<Vec<_>>().join("\n");
    std::fs::write(dir.path().join("many"), many).unwrap();
    let output = call(&tools, "read", json!({"path":"many"})).await.unwrap();
    assert!(
        text_of(&output).ends_with("[Showing lines 1-2000 of 2001. Use offset=2001 to continue.]")
    );
}
#[tokio::test]
async fn crlf_bom_fuzzy_and_symlink_serialization() {
    let (dir, tools) = fixture();
    let path = dir.path().join("file");
    std::fs::write(&path, "\u{feff}keep  \r\nhello “world”  \r\nend  \r\n").unwrap();
    call(
        &tools,
        "edit",
        json!({"path":"file","edits":[{"oldText":"hello \"world\"","newText":"bye"}]}),
    )
    .await
    .unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "\u{feff}keep  \r\nbye\r\nend  \r\n");
    std::os::unix::fs::symlink(&path, dir.path().join("alias")).unwrap();
    let write = tools.iter().find(|t| t.name() == "write").unwrap().clone();
    let first = write.execute(json!({"path":"file","content":"first"}), CancellationToken::new());
    let second =
        write.execute(json!({"path":"alias","content":"second"}), CancellationToken::new());
    let (a, b) = tokio::join!(first, second);
    a.unwrap();
    b.unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "second");
}
#[tokio::test]
async fn bash_text_errors_timeout_cwd_and_spill() {
    let (dir, tools) = fixture();
    assert_eq!(
        text_of(&call(&tools, "bash", json!({"command":"printf hello"})).await.unwrap()),
        "hello"
    );
    assert_eq!(
        text_of(&call(&tools, "bash", json!({"command":"true"})).await.unwrap()),
        "(no output)"
    );
    assert_eq!(
        call(&tools, "bash", json!({"command":"printf fail; exit 7"})).await.err().unwrap(),
        "fail\n\nCommand exited with code 7"
    );
    assert_eq!(
        call(&tools, "bash", json!({"command":"printf start; sleep 2","timeout":0.05}))
            .await
            .err()
            .unwrap(),
        "start\n\nCommand timed out after 0.05 seconds"
    );
    assert_eq!(
        call(&tools, "bash", json!({"command":"true","timeout":0})).await.err().unwrap(),
        "Invalid timeout: must be a finite number of seconds"
    );
    let cwd = call(&tools, "bash", json!({"command":"pwd"})).await.unwrap();
    assert_eq!(text_of(&cwd).trim(), dir.path().canonicalize().unwrap().to_str().unwrap());
    let output=call(&tools,"bash",json!({"command":"i=0; while [ $i -lt 2001 ]; do printf 'line %s\\n' \"$i\"; i=$((i+1)); done"})).await.unwrap();
    let text = text_of(&output);
    let path = spill_path(&text);
    let full = std::fs::read_to_string(path).unwrap();
    assert!(full.starts_with("line 0\n"));
    assert!(full.ends_with("line 2000\n"));
    assert_eq!(full.lines().count(), 2001);
    assert!(text_of(&output).starts_with("line 1\n"));
    std::fs::remove_file(path).unwrap();
}
#[tokio::test]
async fn bash_cancellation_kills_background_process_group() {
    let (dir, tools) = fixture();
    let bash = tools.iter().find(|t| t.name() == "bash").unwrap().clone();
    let cancel = CancellationToken::new();
    let task = tokio::spawn({
        let cancel = cancel.clone();
        async move {
            bash.execute(
                json!({"command":"printf started; (sleep 0.3; printf survived > survived) & wait"}),
                cancel,
            )
            .await
        }
    });
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    cancel.cancel();
    assert!(task.await.unwrap().err().unwrap().ends_with("Command aborted"));
    tokio::time::sleep(std::time::Duration::from_millis(350)).await;
    assert!(!dir.path().join("survived").exists());
}
#[tokio::test]
async fn images_are_detected_by_magic_and_resize_notes_match() {
    use std::io::Cursor;

    use base64::Engine;
    use image::DynamicImage;
    use image::ImageFormat;
    let (dir, tools) = fixture();
    for (format, name, w, h) in [
        (ImageFormat::Png, "wrong.txt", 2, 3),
        (ImageFormat::Bmp, "bitmap", 2, 3),
        (ImageFormat::Png, "wide", 4000, 100),
    ] {
        let mut bytes = Cursor::new(Vec::new());
        DynamicImage::new_rgba8(w, h).write_to(&mut bytes, format).unwrap();
        std::fs::write(dir.path().join(name), bytes.get_ref()).unwrap();
        let output = call(&tools, "read", json!({"path":name})).await.unwrap();
        let image =
            output.iter().find_map(|b| b.as_any().downcast_ref::<harness_core::Image>()).unwrap();
        let decoded = image::load_from_memory(
            &base64::engine::general_purpose::STANDARD.decode(&image.data).unwrap(),
        )
        .unwrap();
        assert_eq!(decoded.width(), w.min(2000));
        assert_eq!(decoded.height(), if w > 2000 { h / 2 } else { h });
        if w > 2000 {
            assert!(
                text_of(&output).contains("displayed at 2000x50. Multiply coordinates by 2.00")
            );
        }
        if name == "bitmap" {
            assert!(text_of(&output).contains("converted from image/bmp to image/png"));
        }
    }
}

#[tokio::test]
async fn caller_configuration_changes_limits_and_environment_without_auto_registration() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("page"), "one\ntwo\nthree\nfour").unwrap();
    let bash_options = BashOptions {
        output: OutputLimits { max_lines: 2, max_bytes: 100 },
        environment: Some(BTreeMap::from([
            ("PATH".into(), "/usr/bin:/bin".into()),
            ("FIXTURE_KEY".into(), "synthetic-value".into()),
            ("FIXTURE_KEEP".into(), "retained".into()),
        ])),
        remove_env: vec!["FIXTURE_KEY".into()],
        output_directory: dir.path().to_path_buf(),
        ..Default::default()
    };
    let read_tool = LocalTool::new(
        dir.path().into(),
        LocalToolOptions::Read(ReadFileOptions {
            output: OutputLimits { max_lines: 2, max_bytes: 100 },
            ..Default::default()
        }),
    )
    .unwrap();
    let bash_tool =
        LocalTool::new(dir.path().into(), LocalToolOptions::Bash(bash_options)).unwrap();
    assert!(read_tool.description().contains("2 lines"));
    let read = read_tool.execute(json!({"path":"page"}), CancellationToken::new()).await.unwrap();
    assert_eq!(text_of(&read), "one\ntwo\n\n[Showing lines 1-2 of 4. Use offset=3 to continue.]");
    let bash = bash_tool
        .execute(
            json!({"command":"printf '%s:%s' \"${FIXTURE_KEY-unset}\" \"$FIXTURE_KEEP\""}),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(text_of(&bash), "unset:retained");
    let output = bash_tool
        .execute(json!({"command":"printf 'a\\nb\\nc\\n'"}), CancellationToken::new())
        .await
        .unwrap();
    let text = text_of(&output);
    let path = Path::new(spill_path(&text));
    assert!(path.starts_with(dir.path()));
    assert_eq!(std::fs::read_to_string(path).unwrap(), "a\nb\nc\n");
    assert!(text_of(&output).starts_with("b\nc\n\n[Showing lines 2-3 of 3."));
}

#[test]
fn rejected_configuration_and_path_resolution() {
    assert!(crate::ReadFileTool::new("relative").is_err());
    assert!(
        crate::ReadFileTool::with_options(
            "/fixture",
            ReadFileOptions {
                output: OutputLimits { max_lines: 0, max_bytes: 1 },
                ..Default::default()
            }
        )
        .is_err()
    );
    let cwd = Path::new("/fixture/project");
    let home = Path::new("/fixture/home");
    for (input, expected) in [
        ("../a", "/fixture/a"),
        ("@~/a", "/fixture/home/a"),
        ("/other/a", "/other/a"),
        ("file:///some/a", "/some/a"),
        ("a\u{202f}b", "/fixture/project/a b"),
    ] {
        assert_eq!(paths::resolve(input, cwd, home).unwrap(), PathBuf::from(expected));
    }
}

#[tokio::test]
async fn sustained_stdout_and_stderr_are_both_drained() {
    let dir = tempfile::tempdir().unwrap();
    let tool = LocalTool::new(
        dir.path().into(),
        LocalToolOptions::Bash(BashOptions {
            environment: Some(BTreeMap::from([("PATH".into(), "/usr/bin:/bin".into())])),
            output_directory: dir.path().into(),
            ..Default::default()
        }),
    )
    .unwrap();
    let output = tokio::time::timeout(std::time::Duration::from_secs(15), tool.execute(
        json!({"command":"(i=0; while [ $i -lt 12000 ]; do printf 'stdout-record\\n'; i=$((i+1)); done) & (i=0; while [ $i -lt 12000 ]; do printf 'stderr-record\\n' >&2; i=$((i+1)); done) & wait", "timeout":10}),
        CancellationToken::new(),
    )).await.expect("both pipes must make progress").unwrap();
    let full = std::fs::read_to_string(spill_path(&text_of(&output))).unwrap();
    assert_eq!(full.matches("stdout-record\n").count(), 12000);
    assert_eq!(full.matches("stderr-record\n").count(), 12000);
}

fn spill_path(text: &str) -> &str {
    text.rsplit_once("Full output: ").unwrap().1.trim_end_matches(']')
}

#[test]
fn fuzzy_edit_preserves_next_line_character_like_js_trim_end() {
    let edits = vec![edit::Edit { old_text: "alpha\nomega".into(), new_text: "changed".into() }];
    assert_eq!(
        edit::apply("alpha\u{0085}\nomega", &edits, "fixture.txt").unwrap_err(),
        "Could not find the exact text in fixture.txt. The old text must match exactly including all whitespace and newlines."
    );
    for whitespace in ['\u{000b}', '\u{00a0}', '\u{1680}', '\u{2028}', '\u{2029}', '\u{feff}'] {
        assert_eq!(
            edit::apply(&format!("alpha{whitespace}\nomega"), &edits, "fixture.txt").unwrap(),
            "changed"
        );
    }
}
