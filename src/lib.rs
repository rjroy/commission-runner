#![warn(clippy::pedantic, clippy::nursery)]
#![warn(missing_docs)]

//! commission-runner: a service that dispatches per-directory intents to pluggable backends.
//!
//! This crate exposes the public surface used by integration tests; the binary at `src/main.rs`
//! is a thin entry point that delegates into modules declared here.

pub mod backend;
pub mod config;
pub mod error;
pub mod log;
pub mod response;
pub mod runner;
pub mod state;

pub use error::{Error, Result};
