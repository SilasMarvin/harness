//! In-process façade for driving a [`harness_core::Harness`].
//!
//! The driver exposes a [`BuiltSession`] sum type returned from
//! [`DriverSession::builder`]'s [`try_build`](DriverSessionBuilder::try_build).
//! Callers project onto a typed view ([`BuiltSession::into_harness`]
//! or [`BuiltSession::into_tui`]) before calling mode-specific methods;
//! the shared surface (`stream`, `wait_for_*`, `send`, `send_text`,
//! `request_cancel`, `assert_no_errors_since`, `sink_errors`,
//! `shutdown`) is reachable on both views and on the [`BuiltSession`]
//! enum itself. See [`session`] for the full type-state contract.
//!
//! Construction goes through [`DriverSession::builder`], which accepts
//! a [`harness_core::HarnessBuilder`] and installs the session's
//! internal observer into the harness before calling `try_build`. See
//! [`DriverSessionBuilder`] for the configuration surface.
//!
//! One env var is honoured when
//! [`EnvironmentSource::Enabled`]
//! is in effect: `HARNESS_DRIVER_EVENTS`.
//! The default is `Disabled` (env vars are ignored). When env lookup
//! is enabled, an env value that is set but unrecognised is surfaced
//! as a typed [`session::ConfigError::InvalidValue`] from `build()` —
//! there is no silent fallback.
//!
//! Tracing capture is intentionally not part of the driver surface;
//! callers that want a tracing integration compose a layer themselves
//! outside of `harness-driver`.

pub mod actions;
pub mod events;
pub mod runtime;
pub mod session;
pub mod sink;
pub mod stream;

pub use crate::actions::ActionError;
pub use crate::actions::CancelOutcome;
pub use crate::actions::DeliveryOutcome;
pub use crate::actions::DriverError;
pub use crate::actions::IncompleteHistoryReason;
pub use crate::runtime::StepError;
pub use crate::runtime::StepOutcome;
pub use crate::session::BuiltSession;
pub use crate::session::ConfigError;
pub use crate::session::DriverDiagnosticReport;
pub use crate::session::DriverSession;
pub use crate::session::DriverSessionBuilder;
pub use crate::session::EnvironmentSource;
pub use crate::session::EventMode;
pub use crate::session::HarnessSession;
pub use crate::session::RetentionPolicy;
pub use crate::session::SHUTDOWN_OBSERVERS_DEADLINE;
pub use crate::session::ShutdownReport;
pub use crate::session::TuiSession;
pub use crate::sink::LogDestination;
pub use crate::sink::SinkError;
pub use crate::stream::EventCursor;
pub use crate::stream::EventStream;
pub use crate::stream::EventsAfterOutcome;
pub use crate::stream::WaitOutcome;
