//! TUI-mode runtime storage owned by the driver in `Mode::WithTui`.
//!
//! Holds the `frontend_tui::Runtime`, an offscreen `ratatui::Terminal` over a
//! `TestBackend`, and a `Harness` event receiver so `Driver::step` can pump
//! harness broadcasts into the runtime's `pending_harness` queue. The
//! `TestBackend` is the standard ratatui offscreen renderer; the
//! `Buffer::content` snapshot serializes to the `String` returned by
//! `Driver::render`.

use std::sync::Arc;

use frontend_tui::runtime::Runtime;
use harness_core::Event as HarnessEvent;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use tokio::sync::broadcast::Receiver;

/// Offscreen TUI runtime owned by the driver.
pub struct DriverTui {
    pub runtime: Runtime,
    pub terminal: Terminal<TestBackend>,
    pub harness_rx: Receiver<Arc<dyn HarnessEvent>>,
}

impl DriverTui {
    pub fn new(
        runtime: Runtime,
        terminal: Terminal<TestBackend>,
        harness_rx: Receiver<Arc<dyn HarnessEvent>>,
    ) -> Self {
        Self { runtime, terminal, harness_rx }
    }

    /// Snapshot the `TestBackend` buffer and serialize to text. Each row is
    /// one line, cells are joined with no separator, trailing whitespace rows
    /// are trimmed.
    pub fn render_to_string(&self) -> String {
        let buffer = self.terminal.backend().buffer().clone();
        let area = buffer.area;
        let mut lines: Vec<String> = Vec::with_capacity(area.height as usize);
        for y in area.y..area.y + area.height {
            let mut line = String::with_capacity(area.width as usize);
            for x in area.x..area.x + area.width {
                let cell = &buffer[(x, y)];
                line.push_str(cell.symbol());
            }
            lines.push(line);
        }
        while lines.last().is_some_and(|s| s.trim().is_empty()) {
            lines.pop();
        }
        lines.join("\n")
    }
}
