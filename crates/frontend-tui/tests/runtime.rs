//! Smoke tests for the [`Tui`] runtime path.
//!
//! Runtime dispatch / panel-state tests that need the `test_seam`
//! module (`step_one`, event injection, state accessors) live inside
//! the framework crate as unit tests in [`crate::runtime::tests`].
//! They are gated behind the same `test-utils` feature so the
//! in-crate unit-test path and this integration file share the
//! surface.

#[tokio::test(flavor = "multi_thread")]
async fn pre_signalled_quit_handle_exits_tui_run() {
    let harness = harness_core::Harness::builder().build();
    let tui = frontend_tui::Tui::builder().build(&harness);
    let handle = tui.quit_handle();
    handle.quit();
    tokio::time::timeout(std::time::Duration::from_secs(1), tui.run())
        .await
        .expect("pre-signalled quit must not block")
        .expect("quit should exit without a terminal error");
}
