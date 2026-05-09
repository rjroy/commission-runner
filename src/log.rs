//! Logging seam. Phase 1 ships a default INFO-level subscriber; the global config plan
//! replaces this with config-driven setup.

use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::EnvFilter;

/// Install a default `tracing_subscriber::fmt` layer reading `RUST_LOG`, defaulting to INFO.
///
/// Safe to call once at process startup. Calling more than once will return an error
/// from `tracing_subscriber`'s `set_global_default`; we ignore that here so duplicate calls
/// in tests are non-fatal.
pub fn init_default() {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::default().add_directive(LevelFilter::INFO.into()));
    let _ = tracing_subscriber::fmt().with_env_filter(filter).try_init();
}
