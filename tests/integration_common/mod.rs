//! Shared harness for the Phase-9 cross-cutting integration tests.
//!
//! Each scenario file (`golden_path.rs`, `multi_dir.rs`, `crash_recovery.rs`,
//! `hot_reload.rs`) brings this module in as `mod integration_common;`. The
//! contents are deliberately split across submodules so test files can
//! `use integration_common::{...}` without paging through one giant file.
//!
//! Gated behind `feature = "test-fixtures"` because the harness depends on
//! `FakeBackend`, which is itself gated. The runner harness uses
//! `runner::serve_with_shutdown` (not `serve`) so we never install real OS
//! signal handlers in the test process.
//!
//! ## Why we re-export rather than re-implement
//!
//! The harness leans on the public API surface (`commission_runner::*` and
//! `commission_runner::backend::FakeBackend`). No `pub(crate)` items are
//! reached. This is on purpose: anything an end-to-end test needs is part of
//! the supported surface.

#![cfg(feature = "test-fixtures")]
// Each `tests/*.rs` integration file compiles as its own crate and only uses a
// subset of the harness; `dead_code` and `unused_imports` would fire on
// per-scenario unused exports otherwise. Module-wide allows are less noisy
// than `#[allow]` on every helper.
#![allow(dead_code, unused_imports)]

pub mod fixtures;
pub mod runner_harness;
pub mod scripted_backend;

pub use fixtures::{render_config_toml, ConfigBuilder, IntentDirSpec, RenderedDir, TestEnv};
pub use runner_harness::{start_runner, RunnerHandle};
pub use scripted_backend::{
    register_factory, register_scripted, scripted_registry_with, shared_factory, BackendBuild,
    EchoBackend, LoopingDelayedBackend, ScriptedBackend, SharedBackend,
};
