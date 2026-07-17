//! In-process façade for driving a [`harness_core::Harness`].
//!
//! The driver holds a harness, an in-memory event log, an optional tracing
//! capture layer, and a tokio drain task that forwards `send`/`cancel` calls
//! into live agent mailboxes. In Phase 1 the driver only supports the
//! harness-only mode — there is no TUI rendering. `render()` returns `""`.
//!
//! See [`DriverBuilder`] for the construction API. Each destination
//! (`HARNESS_DRIVER_EVENTS`, `HARNESS_DRIVER_LOG`) is resolved at `build()`
//! time with the precedence: explicit builder method > env var > default
//! (`LogDestination::Capture`).

pub mod driver;
pub mod events;
pub mod runtime;
pub mod sink;
pub mod stream;
pub mod tracing_capture;

pub use driver::Driver;
pub use driver::DriverBuilder;
pub use driver::Mode;
pub use driver::StepOutcome;
pub use events::EventLog;
pub use events::EventLogObserver;
pub use runtime::DriverTui;
pub use sink::LogDestination;
pub use stream::EventStream;
pub use stream::EventsSinceOutcome;
pub use stream::WaitOutcome;
pub use tracing_capture::LogRecord;
pub use tracing_capture::TracingCapture;
