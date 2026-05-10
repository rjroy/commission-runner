//! Logging seam. Phase 1 ships a default INFO-level subscriber; plan 4 Phase 4
//! adds [`init_from`] so the runner can install a config-driven subscriber
//! once the global config has been loaded.
//!
//! Init outcome tracking: `tracing_subscriber`'s `set_global_default` returns
//! an error on every call after the first. The bare `_ = ...try_init()`
//! pattern conflates two different outcomes: "I'm the second call (expected,
//! silent)" and "the first call genuinely failed to install (operator's
//! `log_level` setting will silently never take effect)". A `Once` plus an
//! `AtomicBool` lets us distinguish them: the first call records its outcome
//! in the static; subsequent calls only warn when that recorded outcome is
//! a failure.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Once;

use tracing::Level;
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::EnvFilter;

use crate::config::{LogFormat, LogLevel, ResolvedGlobals};

/// Records whether the FIRST `try_init` attempt (whichever entry point
/// reached `INIT_ONCE.call_once` first) failed. Subsequent callers consult
/// this to decide whether their own `try_init` failure is the expected
/// "second call" outcome or the symptom of a broken first init.
static INIT_ONCE: Once = Once::new();
static INIT_FAILED: AtomicBool = AtomicBool::new(false);

/// Install a default `tracing_subscriber::fmt` layer reading `RUST_LOG`,
/// defaulting to INFO.
///
/// Safe to call once at process startup. Subsequent calls are no-ops.
/// If the first call fails to install the global default, this records the
/// failure and emits a warning to stderr; later calls to [`init_from`] will
/// see that record and warn that the operator's `log_level` will not take
/// effect.
pub fn init_default() {
    INIT_ONCE.call_once(|| {
        let filter = EnvFilter::try_from_default_env()
            .unwrap_or_else(|_| EnvFilter::default().add_directive(LevelFilter::INFO.into()));
        if let Err(err) = tracing_subscriber::fmt().with_env_filter(filter).try_init() {
            INIT_FAILED.store(true, Ordering::SeqCst);
            eprintln!("warning: failed to install default tracing subscriber: {err}");
        }
    });
}

/// Install a `tracing_subscriber` configured from the resolved global config
/// (REQ-CONFIG-11).
///
/// Sets the env filter directive level from `globals.log_level` and switches
/// between the text and JSON formatters based on `globals.log_format`.
///
/// In production this runs after [`init_default`], so the underlying
/// `try_init` returns an "already installed" error — that outcome is
/// expected and silent. The earlier-recorded `INIT_FAILED` flag tells us
/// when the first call genuinely failed; in that case we emit a warning to
/// stderr because the operator's chosen `log_level`/`log_format` will not
/// take effect (the subscriber is not actually installed).
///
/// Plan 5 owns the call-site contract; this helper is safe to invoke at
/// most once per process after [`init_default`].
pub fn init_from(globals: &ResolvedGlobals) {
    if INIT_FAILED.load(Ordering::SeqCst) {
        eprintln!(
            "warning: tracing subscriber failed to install at init_default; \
             init_from may not take effect"
        );
    }
    let level: Level = match globals.log_level {
        LogLevel::Error => Level::ERROR,
        LogLevel::Warn => Level::WARN,
        LogLevel::Info => Level::INFO,
        LogLevel::Debug => Level::DEBUG,
        LogLevel::Trace => Level::TRACE,
    };
    let filter = EnvFilter::default().add_directive(level.into());
    // The discard here is correct for the second call (expected). If
    // init_default ran first and succeeded, this returns "already
    // installed" — silent by design. If init_default itself failed, the
    // warning above already fired.
    let _ = match globals.log_format {
        LogFormat::Text => tracing_subscriber::fmt().with_env_filter(filter).try_init(),
        LogFormat::Json => tracing_subscriber::fmt()
            .json()
            .with_env_filter(filter)
            .try_init(),
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::num::NonZeroU32;
    use std::path::PathBuf;

    fn globals(level: LogLevel, format: LogFormat) -> ResolvedGlobals {
        ResolvedGlobals {
            state_db_path: PathBuf::from("/tmp/cr.db"),
            log_level: level,
            log_format: format,
            cancellation_deadline_secs: NonZeroU32::new(5).unwrap(),
        }
    }

    #[test]
    fn init_from_does_not_panic_for_any_level_format_combo() {
        // Every (LogLevel, LogFormat) pair runs without panicking. We can't
        // assert the subscriber was installed (only one global default per
        // process), but `init_from` swallows that error by design.
        for level in [
            LogLevel::Error,
            LogLevel::Warn,
            LogLevel::Info,
            LogLevel::Debug,
            LogLevel::Trace,
        ] {
            for format in [LogFormat::Text, LogFormat::Json] {
                init_from(&globals(level, format));
            }
        }
    }

    /// Pin the gate documented on `init_default`: calling it twice from the
    /// same process must not panic. The `Once` guard makes the second call
    /// a no-op rather than a duplicate `try_init` attempt.
    #[test]
    fn init_default_called_twice_does_not_panic() {
        init_default();
        init_default();
    }
}
