//! Crate-wide error type. Module-specific variants are added by their owning plans.

use thiserror::Error;

/// Top-level error returned across the crate's public surface.
#[derive(Debug, Error)]
pub enum Error {
    /// I/O failure surfaced from the standard library.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// JSON (de)serialization failure surfaced from `serde_json`.
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    /// Backend run failure surfaced from a `Backend` implementation.
    #[error("Backend error: {0}")]
    Backend(#[from] crate::backend::BackendError),

    /// Global config load/validate/reload failure.
    #[error("Config error: {0}")]
    Config(#[from] crate::config::ConfigError),

    /// Response file generation/recovery failure.
    #[error("Response error: {0}")]
    Response(#[from] crate::response::ResponseError),

    /// State-database failure (migrations, transactions, CLI subcommands).
    #[error("State error: {0}")]
    State(#[from] crate::state::StateError),
}

/// Crate-wide `Result` alias bound to [`Error`].
pub type Result<T> = std::result::Result<T, Error>;
