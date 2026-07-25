//! Smoke tests for the [`Tui`] runtime path that exercise the
//! *public* API end-to-end without the test seam.
//!
//! Tests that need the `test_seam` module (`step_one`, event
//! injection, state accessors) live inside the framework crate as
//! unit tests in [`crate::runtime::tests`]. Those tests reach the
//! seam via `#[cfg(test)]`; downstream integration tests (this
//! file) reach the same module only via the `test-utils` feature
//! in their `frontend-tui` dependency.

#[tokio::test(flavor = "current_thread")]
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
