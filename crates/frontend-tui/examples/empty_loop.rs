//! Manual smoke: empty TUI loop. Opens the terminal, renders a black
//! screen, exits on a Ctrl+C double-press (or via the quit handle),
//! and restores the terminal on exit.
//!
//! Run with `cargo run -p frontend-tui --example empty_loop`.

use anyhow::Result;
use frontend_tui::Tui;
use harness_core::Harness;

#[tokio::main(flavor = "multi_thread")]
async fn main() -> Result<()> {
    let harness = Harness::builder().build();
    Tui::builder().build(&harness).run().await
}
