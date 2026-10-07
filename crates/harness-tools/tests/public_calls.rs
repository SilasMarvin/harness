//! Public Tool::call contract, using only temporary files and a synthetic shell environment.
#![cfg(unix)]

use std::collections::BTreeMap;
use std::time::Duration;

use harness_core::Cx;
use harness_core::Error;
use harness_core::Harness;
use harness_core::Text;
use harness_core::Tool;
use harness_core::text_of;
use harness_tools::BashOptions;
use harness_tools::BashTool;
use harness_tools::EditFileTool;
use harness_tools::OutputLimits;
use harness_tools::ReadFileOptions;
use harness_tools::ReadFileTool;
use harness_tools::WriteFileTool;
use serde_json::json;

fn shell(dir: &std::path::Path) -> BashTool {
    BashTool::with_options(
        dir,
        BashOptions {
            environment: Some(BTreeMap::from([("PATH".into(), "/usr/bin:/bin".into())])),
            output: OutputLimits { max_lines: 2, max_bytes: 51200 },
            output_directory: dir.into(),
            ..Default::default()
        },
    )
    .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn public_tools_return_only_model_content_and_preserve_errors() {
    let dir = tempfile::tempdir().unwrap();
    let harness = Harness::builder().build();
    let cx = Cx::for_test(&harness);
    let write: Box<dyn Tool> = Box::new(WriteFileTool::new(dir.path()).unwrap());
    let read: Box<dyn Tool> = Box::new(
        ReadFileTool::with_options(
            dir.path(),
            ReadFileOptions {
                output: OutputLimits { max_lines: 2, max_bytes: 51200 },
                ..Default::default()
            },
        )
        .unwrap(),
    );
    let edit: Box<dyn Tool> = Box::new(EditFileTool::new(dir.path()).unwrap());
    let bash: Box<dyn Tool> = Box::new(shell(dir.path()));
    assert_eq!(
        [read.name(), write.name(), edit.name(), bash.name()],
        ["read", "write", "edit", "bash"]
    );
    assert_eq!(read.schema()["required"], json!(["path"]));
    let written = write
        .call(json!({"path":"nested/file", "content":"one\ntwo\nthree"}), cx.clone())
        .await
        .unwrap();
    assert_eq!(text_of(&written), "Successfully wrote 13 bytes to nested/file");
    let page = read.call(json!({"path":"nested/file"}), cx.clone()).await.unwrap();
    assert_eq!(text_of(&page), "one\ntwo\n\n[Showing lines 1-2 of 3. Use offset=3 to continue.]");
    let edited = edit
        .call(
            json!({"path":"nested/file", "edits":[{"oldText":"two", "newText":"second"}]}),
            cx.clone(),
        )
        .await
        .unwrap();
    assert_eq!(text_of(&edited), "Successfully replaced 1 block(s) in nested/file.");
    for content in [&written, &page, &edited] {
        assert_eq!(content.len(), 1);
        assert!(content[0].as_any().is::<Text>());
    }
    assert_eq!(
        std::fs::read_to_string(dir.path().join("nested/file")).unwrap(),
        "one\nsecond\nthree"
    );
    let error =
        bash.call(json!({"command":"printf failure; exit 7"}), cx.clone()).await.unwrap_err();
    assert!(
        matches!(error, Error::Tool(ref text) if text == "failure\n\nCommand exited with code 7")
    );
    let error = read.call(json!({"path":"nested/file", "offset":4}), cx.clone()).await.unwrap_err();
    assert!(
        matches!(error, Error::Tool(ref text) if text == "Offset 4 is beyond end of file (3 lines total)")
    );
    let output = bash.call(json!({"command":"printf 'a\nb\nc\n'"}), cx).await.unwrap();
    let text = text_of(&output);
    assert_eq!(output.len(), 1);
    assert!(output[0].as_any().is::<Text>());
    assert!(text.starts_with("b\nc\n\n[Showing lines 2-3 of 3. Full output: "));
    let log = text.rsplit_once("Full output: ").unwrap().1.trim_end_matches(']');
    assert!(std::path::Path::new(log).starts_with(dir.path()));
    assert_eq!(std::fs::read_to_string(log).unwrap(), "a\nb\nc\n");
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn public_call_cancellation_reaches_file_and_running_shell() {
    let dir = tempfile::tempdir().unwrap();
    let harness = Harness::builder().build();
    let cancelled = Cx::for_test(&harness);
    cancelled.cancel_token().cancel();
    let write = WriteFileTool::new(dir.path()).unwrap();
    let error = write
        .call(json!({"path":"must-not-exist", "content":"fixture"}), cancelled)
        .await
        .unwrap_err();
    assert!(matches!(error, Error::Tool(ref text) if text == "Operation aborted"));
    assert!(!dir.path().join("must-not-exist").exists());

    let cx = Cx::for_test(&harness);
    let cancel = cx.cancel_token();
    let bash = shell(dir.path());
    let task = tokio::spawn(async move {
        bash.call(json!({"command":"printf started; : > ready; sleep 30"}), cx).await
    });
    tokio::time::timeout(Duration::from_secs(5), async {
        while !dir.path().join("ready").exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("fixture shell should start");
    cancel.cancel();
    let error =
        tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap().unwrap_err();
    assert!(matches!(error, Error::Tool(ref text) if text == "started\n\nCommand aborted"));
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn public_read_finds_all_case_variants_of_screenshot_ampm() {
    let dir = tempfile::tempdir().unwrap();
    let harness = Harness::builder().build();
    let cx = Cx::for_test(&harness);
    let read = ReadFileTool::new(dir.path()).unwrap();
    for suffix in ["AM", "PM", "am", "pm", "Am", "aM", "Pm", "pM"] {
        let name = format!("Screenshot 10.30.00\u{202f}{suffix}.txt");
        std::fs::write(dir.path().join(name), suffix).unwrap();
        let output = read
            .call(json!({"path": format!("Screenshot 10.30.00 {suffix}.txt")}), cx.clone())
            .await
            .unwrap();
        assert_eq!(text_of(&output), suffix);
    }
    harness.shutdown().await;
}

#[tokio::test]
async fn missing_read_reports_the_access_operation() {
    let dir = tempfile::tempdir().unwrap();
    let harness = Harness::builder().build();
    let read = ReadFileTool::new(dir.path()).unwrap();
    let error = read.call(json!({"path":"missing"}), Cx::for_test(&harness)).await.unwrap_err();
    let expected = format!(
        "ENOENT: no such file or directory, access '{}'",
        dir.path().join("missing").display()
    );
    assert!(matches!(error, Error::Tool(text) if text == expected));
    harness.shutdown().await;
}

#[tokio::test]
async fn disabling_resize_preserves_native_image_bytes_without_decoding() {
    use base64::Engine;
    use harness_core::Image;
    use harness_tools::ImageOptions;
    let dir = tempfile::tempdir().unwrap();
    // Magic identifies GIF, but these bytes cannot be decoded as an image.
    let bytes = b"GIF89a";
    std::fs::write(dir.path().join("image"), bytes).unwrap();
    let harness = Harness::builder().build();
    let read = ReadFileTool::with_options(
        dir.path(),
        ReadFileOptions {
            images: ImageOptions { auto_resize: false, ..Default::default() },
            ..Default::default()
        },
    )
    .unwrap();
    let content = read.call(json!({"path":"image"}), Cx::for_test(&harness)).await.unwrap();
    assert_eq!(text_of(&content), "Read image file [image/gif]");
    let image = content[1].as_any().downcast_ref::<Image>().unwrap();
    assert_eq!(base64::engine::general_purpose::STANDARD.decode(&image.data).unwrap(), bytes);
    harness.shutdown().await;
}

#[test]
fn unrepresentable_drain_grace_is_rejected_before_spawning() {
    let dir = tempfile::tempdir().unwrap();
    assert!(
        BashTool::with_options(
            dir.path(),
            BashOptions { exit_drain_grace: Duration::MAX, ..Default::default() }
        )
        .is_err()
    );
}

#[tokio::test]
async fn reading_a_directory_reports_the_read_operation() {
    let dir = tempfile::tempdir().unwrap();
    let harness = Harness::builder().build();
    let error = ReadFileTool::new(dir.path())
        .unwrap()
        .call(json!({"path":"."}), Cx::for_test(&harness))
        .await
        .unwrap_err();
    assert!(
        matches!(error, Error::Tool(text) if text == "EISDIR: illegal operation on a directory, read")
    );
    harness.shutdown().await;
}

#[tokio::test]
async fn unrepresentable_timeout_is_rejected_before_shell_spawn() {
    let dir = tempfile::tempdir().unwrap();
    let harness = Harness::builder().build();
    let bash = BashTool::with_options(
        dir.path(),
        BashOptions {
            max_timeout: Duration::MAX,
            shell: Some(dir.path().join("nonexistent-shell")),
            ..Default::default()
        },
    )
    .unwrap();
    let error = bash
        .call(
            json!({"command":"true", "timeout": Duration::MAX.as_secs_f64()}),
            Cx::for_test(&harness),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(error, Error::Tool(text) if text == "Invalid timeout: duration is not representable")
    );
    harness.shutdown().await;
}
