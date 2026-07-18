//! In-process façade for driving a [`harness_core::Harness`].
//!
//! The driver exposes a [`DriverSession`] that owns the harness, an
//! in-memory event log, an optional tracing capture layer, and an
//! `EventStream` that drains the harness broadcast into a sequenced
//! surface. Construction goes through [`DriverSession::builder`],
//! which accepts a [`harness_core::HarnessBuilder`] and installs the
//! session's internal observer into the harness before calling
//! `try_build`. See [`DriverSessionBuilder`] for the configuration
//! surface.
//!
//! Two env vars are honoured when
//! [`EnvironmentSource::Enabled`](session::EnvironmentSource::Enabled)
//! is in effect: `HARNESS_DRIVER_EVENTS` and `HARNESS_DRIVER_LOG`.
//! The default is `Disabled` (env vars are ignored). When env lookup
//! is enabled, an env value that is set but unrecognised is surfaced
//! as a typed [`session::ConfigError::InvalidValue`] from `build()` —
//! there is no silent fallback.

pub mod events;
pub mod runtime;
pub mod session;
pub mod sink;
pub mod stream;
pub mod tracing_capture;

pub use crate::session::ConfigError;
pub use crate::session::DriverSession;
pub use crate::session::DriverSessionBuilder;
pub use crate::session::EnvironmentSource;
pub use crate::session::EventMode;
pub use crate::session::RetentionPolicy;
pub use crate::runtime::StepError;
pub use crate::runtime::StepOutcome;
pub use crate::runtime::DriverTui;
pub use crate::sink::LogDestination;
pub use crate::sink::SinkError;
pub use crate::stream::EventStream;
pub use crate::stream::EventsSinceOutcome;
pub use crate::stream::WaitOutcome;
pub use crate::tracing_capture::LogRecord;
pub use crate::tracing_capture::TracingCapture;
