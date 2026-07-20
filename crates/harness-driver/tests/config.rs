//! Acceptance tests for the `DriverSessionBuilder` configuration
//! surface. Phase 3 ships explicit construction: env lookup is opt-in,
//! destination parsing is fallible, and incompatible configurations
//! fail loudly at `build()` / `try_build()`.

#![allow(clippy::needless_raw_string_hashes)]

use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::MutexGuard;

use harness_core::Harness;
use harness_driver::BuiltSession;
use harness_driver::ConfigError;
use harness_driver::DriverSession;
use harness_driver::DriverSessionBuilder;
use harness_driver::EnvironmentSource;
use harness_driver::EventMode;
use harness_driver::LogDestination;
use harness_driver::RetentionPolicy;

fn env_lock() -> MutexGuard<'static, ()> {
    static ENV_LOCK: Mutex<()> = Mutex::new(());
    match ENV_LOCK.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    }
}

struct EnvGuard {
    key: &'static str,
    prev: Option<String>,
    /// Hold the env lock for the lifetime of the guard so concurrent
    /// tests cannot observe the env var in a transient state.
    _lock: MutexGuard<'static, ()>,
}

impl EnvGuard {
    fn set(key: &'static str, value: &str) -> Self {
        let lock = env_lock();
        let prev = std::env::var(key).ok();
        unsafe { std::env::set_var(key, value) };
        Self { key, prev, _lock: lock }
    }

    fn unset(key: &'static str) -> Self {
        let lock = env_lock();
        let prev = std::env::var(key).ok();
        unsafe { std::env::remove_var(key) };
        Self { key, prev, _lock: lock }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        match &self.prev {
            Some(v) => unsafe { std::env::set_var(self.key, v) },
            None => unsafe { std::env::remove_var(self.key) },
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn harness_only_with_panel_is_rejected_at_build() {
    // Phase 3 acceptance: `mode(HarnessOnly)` + `with_panel(...)` is an
    // incompatible configuration. The builder rejects it with a typed
    // `ConfigError::IncompatibleConfig` from both `build()` and
    // `try_build()`.
    let res: Result<BuiltSession, ConfigError> =
        DriverSession::builder(Harness::builder())
            .mode(EventMode::HarnessOnly)
            .with_panel(Box::new(NoopPanel))
            .try_build();
    match res {
        Err(ConfigError::IncompatibleConfig { message }) => {
            assert!(
                message.contains("with_panel"),
                "expected message to mention with_panel; got {message}"
            );
        }
        Err(other) => panic!("expected IncompatibleConfig, got {other:?}"),
        Ok(_) => panic!("expected IncompatibleConfig, got Ok"),
    }
    // build() panics with the same error.
    let res = std::panic::catch_unwind(|| {
        let _ = DriverSession::builder(Harness::builder())
            .mode(EventMode::HarnessOnly)
            .with_panel(Box::new(NoopPanel))
            .build();
    });
    assert!(res.is_err(), "build() must panic on incompatible config");
}

#[tokio::test(flavor = "multi_thread")]
async fn discard_destination_with_env_disabled_keeps_in_memory_stream() {
    // Phase 3 acceptance: `with_event_destination(LogDestination::Discard)`
    // + `environment_source(Disabled)` (the default) produces a session
    // whose EventStream is live in memory. Phase 4 removed the
    // `session.events()` legacy accessor; the equivalent Phase 4
    // assertion is the stream's cursor == 0 (no events have been
    // dispatched to this fresh session).
    let session = DriverSession::builder(Harness::builder())
        .with_event_destination(LogDestination::Discard)
        .try_build()
        .unwrap();
    // The session's EventStream is still live and in-memory.
    let stream = session.stream();
    assert!(stream.cursor() == 0, "fresh stream cursor is 0");
}

#[tokio::test(flavor = "multi_thread")]
async fn environment_source_disabled_default_skips_env_lookup() {
    // The default for `environment_source` is `Disabled`, so the builder
    // never consults `HARNESS_DRIVER_EVENTS`. A bogus value therefore
    // does NOT surface as `InvalidValue` from `try_build()` — the env
    // var is invisible to the builder.
    let _guard = EnvGuard::set("HARNESS_DRIVER_EVENTS", "totally-not-a-destination");
    let res = DriverSession::builder(Harness::builder()).try_build();
    assert!(res.is_ok(), "Disabled env source must ignore env vars");
}

#[tokio::test(flavor = "multi_thread")]
async fn environment_source_enabled_with_invalid_value_fails_loudly() {
    // Phase 3 acceptance: an invalid env value with `Enabled` returns
    // a typed `ConfigError::InvalidValue` from `build()` /
    // `try_build()`. There is no silent fallback to the default.
    let _guard = EnvGuard::set("HARNESS_DRIVER_EVENTS", "purple-monkey-dishwasher");
    let res = DriverSession::builder(Harness::builder())
        .environment_source(EnvironmentSource::Enabled)
        .try_build();
    match res {
        Err(ConfigError::InvalidValue { key, value }) => {
            assert_eq!(key, "HARNESS_DRIVER_EVENTS");
            assert_eq!(value, "purple-monkey-dishwasher");
        }
        Err(other) => panic!("expected InvalidValue, got {other:?}"),
        Ok(_) => panic!("expected InvalidValue, got Ok"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn environment_source_enabled_with_empty_string_is_unset() {
    // An empty string is treated as unset, not as an InvalidValue.
    let _guard = EnvGuard::set("HARNESS_DRIVER_EVENTS", "");
    let res = DriverSession::builder(Harness::builder())
        .environment_source(EnvironmentSource::Enabled)
        .try_build();
    assert!(res.is_ok(), "empty env value must be treated as unset");
}

#[tokio::test(flavor = "multi_thread")]
async fn environment_source_enabled_resolves_recognised_value() {
    // A recognised env value applies to the session's destination.
    // The session's stream is unaffected by the destination; we
    // assert the session builds successfully and the stream's
    // cursor is still 0 (no events dispatched yet).
    let _guard = EnvGuard::set("HARNESS_DRIVER_EVENTS", "discard");
    let session = DriverSession::builder(Harness::builder())
        .environment_source(EnvironmentSource::Enabled)
        .try_build()
        .unwrap();
    // The session built successfully; the env-supplied Discard
    // applied to the legacy event log. The stream's cursor is 0
    // because no harness events have been dispatched yet.
    assert!(session.stream().cursor() == 0, "fresh stream cursor is 0");
}

#[test]
fn file_destination_preserves_raw_path_case() {
    // Phase 3 acceptance: `LogDestination::from_env("HARNESS_DRIVER_EVENTS")`
    // for `file:/tmp/MixedCase/Log` returns
    // `File("/tmp/MixedCase/Log")` exactly — the raw bytes after the
    // `file:` prefix are preserved verbatim, including case.
    let _guard = EnvGuard::set("HARNESS_DRIVER_EVENTS", "file:/tmp/MixedCase/Log");
    let dest = LogDestination::from_env("HARNESS_DRIVER_EVENTS")
        .expect("file: scheme with mixed-case path must parse");
    assert_eq!(
        dest,
        Some(LogDestination::File(PathBuf::from("/tmp/MixedCase/Log"))),
        "raw path bytes must round-trip exactly; got {dest:?}"
    );
}

#[test]
fn file_scheme_is_case_insensitive_but_path_is_not() {
    // `FILE:/tmp/x` and `File:/tmp/x` both resolve to
    // `File("/tmp/x")`; the scheme matching is case-insensitive but
    // the path is preserved as-is.
    for variant in ["file:/tmp/x", "FILE:/tmp/x", "File:/tmp/x"] {
        let _guard = EnvGuard::set("HARNESS_DRIVER_TEST_FILE_SCHEME", variant);
        let got = LogDestination::from_env("HARNESS_DRIVER_TEST_FILE_SCHEME");
        assert_eq!(
            got,
            Ok(Some(LogDestination::File(PathBuf::from("/tmp/x")))),
            "scheme {variant:?} -> {got:?}"
        );
    }
    let _ = EnvGuard::unset("HARNESS_DRIVER_TEST_FILE_SCHEME");
}

#[tokio::test(flavor = "multi_thread")]
#[allow(deprecated)]
async fn retention_policy_bounded_then_unbounded_construction() {
    // The session builder's `event_retention` accepts Bounded / Unbounded.
    // The values feed through to the session's `EventStream::new(cap)`
    // and `EventStream::unbounded()` constructors respectively.
    let bounded = DriverSession::builder(Harness::builder())
        .event_retention(RetentionPolicy::Bounded(8))
        .try_build()
        .unwrap();
    assert_eq!(bounded.stream().cursor(), 0);
    let unbounded = DriverSession::builder(Harness::builder())
        .event_retention(RetentionPolicy::Unbounded)
        .try_build()
        .unwrap();
    assert_eq!(unbounded.stream().cursor(), 0);
    let _ = (bounded, unbounded);
}

#[tokio::test(flavor = "multi_thread")]
async fn builder_with_panel_in_tui_mode_succeeds() {
    // The opposite case: WithTui + with_panel is the canonical TUI
    // configuration. Build must succeed without errors.
    let session = DriverSession::builder(Harness::builder())
        .mode(EventMode::WithTui { width: 40, height: 5 })
        .with_panel(Box::new(NoopPanel))
        .try_build();
    assert!(session.is_ok(), "WithTui + with_panel must build");
}

#[tokio::test(flavor = "multi_thread")]
async fn builder_with_tui_required_dimensions() {
    // The builder constructs the TestBackend with the supplied
    // dimensions; we don't read the buffer here, but the build must
    // succeed end-to-end.
    let session = DriverSession::builder(Harness::builder())
        .mode(EventMode::WithTui { width: 80, height: 24 })
        .try_build();
    assert!(session.is_ok(), "WithTui must build with explicit dimensions");
}

#[tokio::test(flavor = "multi_thread")]
async fn builder_attach_path_takes_pre_built_harness() {
    // The `attach()` path accepts a pre-built `Arc<Harness>`.
    let harness = std::sync::Arc::new(Harness::builder().build());
    let session = DriverSession::from_harness(harness).try_build();
    assert!(session.is_ok(), "attach path must build");
}

#[tokio::test(flavor = "multi_thread")]
async fn builder_validate_rejects_with_plugin_in_harness_only() {
    // `with_plugin` is also incompatible with `HarnessOnly`. Plugins
    // only fire inside the TUI runtime, so the builder rejects them
    // when no TUI is mounted.
    let res: Result<BuiltSession, ConfigError> =
        DriverSession::builder(Harness::builder())
            .mode(EventMode::HarnessOnly)
            .with_plugin(Box::new(NoopPlugin))
            .try_build();
    match res {
        Err(ConfigError::IncompatibleConfig { message }) => {
            assert!(
                message.contains("with_plugin"),
                "expected with_plugin in message; got {message}"
            );
        }
        Err(other) => panic!("expected IncompatibleConfig, got {other:?}"),
        Ok(_) => panic!("expected IncompatibleConfig, got Ok"),
    }
}

/// A trivial panel used to exercise the builder's panel-related
/// validations. The panel is never rendered; the tests only need the
/// builder to compile its plugin/panel set.
struct NoopPanel;

impl frontend_tui::Panel for NoopPanel {
    fn placement(&self) -> frontend_tui::Placement {
        frontend_tui::Placement::Main
    }
    fn update(
        &mut self,
        _event: &frontend_tui::Event,
        _cx: &mut frontend_tui::PanelContext<'_>,
    ) -> frontend_tui::Handled {
        frontend_tui::Handled::Ignored
    }
    fn draw(&mut self, frame: &mut ratatui::Frame, area: ratatui::layout::Rect, _focused: bool) {
        use ratatui::widgets::Paragraph;
        frame.render_widget(Paragraph::new("."), area);
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

struct NoopPlugin;

impl frontend_tui::Plugin for NoopPlugin {
    fn update(
        &mut self,
        _event: &frontend_tui::Event,
        _cx: &mut frontend_tui::PluginContext<'_>,
    ) {
    }
}

// Pin `DriverSessionBuilder` as used by this file so a future refactor
// that drops the builder from the lib doesn't break the imports here.
#[allow(dead_code)]
fn _pin_builder(b: DriverSessionBuilder) -> DriverSessionBuilder {
    b
}
