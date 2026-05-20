//! Dispatch service orchestration.
//!
//! Phases 1 through 5 introduced the per-piece building blocks:
//! `cancel` (grace primitive), `watch` (filesystem + tick events),
//! `enqueue` (discovery / arrival-ordered enqueue), `dispatch` (per-intent
//! state-machine drive), `worker` (per-dir loop), and `recovery` (startup
//! sweep). Phase 6 wires those pieces together: the [`shutdown`] coordinator
//! installs signal handlers, and [`serve`] is the orchestration entry point
//! the binary in `src/main.rs` invokes.
//!
//! `serve` owns every long-lived component: the state DB, the worker tasks,
//! the filesystem watcher, and the shutdown token. The main loop blocks on
//! the watcher and on the shutdown token; on shutdown it drains every worker
//! before returning. Phase 7 wires the `ConfigChanged` arm to
//! [`hot_reload::handle_config_changed`].
//!
//! ## Structured logging vocabulary
//!
//! The runner emits the following events (matching plan step 13 plus
//! runner-internal extensions). The message string is the event name; the
//! structured fields appear before it. With `log_format = json`, this becomes
//! newline-delimited JSON with `"message"` carrying the dotted name. Operators
//! configuring log filtering or downstream processors should rely on this list.
//!
//! ### Canonical (per spec)
//!
//! - `runner.startup` (info): `schema_version`, `intent_dir_count`, `state_db_path`
//! - `runner.config.loaded` (info): `schema_version`, `intent_dir_count`
//! - `runner.config.reload.success` (info): `added`, `removed`, `modified`
//! - `runner.config.reload.error` (error): `message`, `config_path`
//! - `runner.dir.start` (info): `dir_name`, `backend`
//! - `runner.dir.stop` (info): `dir_name`, `reason`
//! - `runner.dir.failed_to_start` (error): `dir_name`, `backend`, `error`
//! - `runner.intent.enqueue` (debug): `dir_name`, `intent_id`, `filename`
//! - `runner.intent.start` (info): `dir_name`, `intent_id`, `backend`
//! - `runner.intent.complete` (info): `dir_name`, `intent_id`, `status`,
//!   `duration_ms`, plus `error_code` when `status != "succeeded"`
//! - `runner.intent.malformed` (warn): `dir_name`, `intent_id`, `reason`
//! - `runner.intent.collision` (warn): `dir_name`, `intent_id`, `path`
//! - `runner.recovery.materialize` (info): `dir_name`, `intent_id`, `outcome`,
//!   `turn_count`. `outcome` ∈ {`materialized_from_sidecar`,
//!   `finalize_race_resolved`, `no_evidence`}.
//! - `runner.recovery.stale` (warn): `dir_name`, `intent_id`, `filename`,
//!   `stored_hash`, `current_hash`
//! - `runner.shutdown.start` (info): `reason`
//! - `runner.shutdown.complete` (info): `drained_count`
//!
//! ### Extensions (runner-internal observability beyond the spec)
//!
//! Useful events that are not mandated by the plan but ship for forensics.
//!
//! - `runner.intent.override_ignored` (warn): `dir_name`, `intent_id`, `field`
//! - `runner.intent.sidecar_io_error` (error): `dir_name`, `intent_id`,
//!   `phase` (`drain` | `close`), `error`
//! - `runner.intent.sidecar_drain_panic` (error): `dir_name`, `intent_id`,
//!   `phase = "join"`, `error`
//! - `runner.intent.complete_failed` (error): `dir_name`, `intent_id`, `error`
//!   — the canonical `runner.intent.complete` covers `status = "failed"`;
//!   THIS event covers the distinct case where `state.complete` itself
//!   errored, so the row remains `in_progress` and the next startup's
//!   recovery sweep will resolve it.
//! - `runner.recovery.start` (info): no fields
//! - `runner.recovery.complete` (info): no fields
//! - `runner.recovery.orphan_dir_unrecoverable` (error): `intent_id`,
//!   `dir_name`, `filename`. `in_progress` row whose dir has been removed
//!   from the config across restart; needs operator action. (No
//!   `runner.recovery.orphan_dir_missing` exists; the `_unrecoverable` event
//!   is the single signal for that condition.)
//! - `runner.recovery.dir_lookup_failed` (error): `dir_name`, `row_count` —
//!   periodic-tick orphan-pending writer could not resolve the dir in the
//!   live config; all rows for that tick are skipped.
//! - `runner.recovery.race_operator_clear` (info): `intent_id`, `dir_name`,
//!   `filename`
//! - `runner.recovery.race_stale` (info): `intent_id`, `dir_name`,
//!   `filename`, `observed`
//! - `runner.recovery.complete_failed` (warn): `intent_id`, `dir_name`,
//!   `filename`, `error` — `state.complete` failed for an `in_progress` row
//!   during recovery; the row remains `in_progress`.
//! - `runner.recovery.intent_read_failed` (warn): `intent_id`, `dir_name`,
//!   `filename`, `error_kind`, `error`
//! - `runner.recovery.state_show_failed` (warn): `intent_id`, `dir_name`,
//!   `filename`, `error`
//! - `runner.recovery.stale_check_failed` (warn): `intent_id`, `dir_name`,
//!   `filename`, `error` — distinct from `runner.recovery.stale`; this fires
//!   when the check itself errored before drift could be assessed.
//! - `runner.config.reload.rejected` (error): `error`, `config_path`
//! - `runner.config.reload.failed` (error): `error` — orchestrator-level
//!   wrapper for the reload path; fires when the inner handlers escape an
//!   error variant past the loop's `select!` arm.
//! - `runner.config.reload.no_change` (info)
//! - `runner.config.reload.debounced` (debug)
//! - `runner.config.reload.globals` (info): `log_level_changed`,
//!   `log_format_changed`, `cancellation_deadline_changed`
//! - `runner.config.reload.spawn_failed` (warn): `dir_name`, `error`,
//!   `reason`
//! - `runner.dir.scan_only` (warn): `dir_name` — emitted after a successful
//!   hot-reload spawn of a NEW dir. v1 limitation: the filesystem watcher's
//!   `intent_dirs` set is fixed at startup, so dirs added via hot-reload are
//!   discovered by the 30s periodic scan only, not realtime FS events. Not
//!   emitted for modified dirs (they retain their existing watcher entry).
//! - `runner.config.reload.drain.missing` (warn): `dir_name`, `reason`
//! - `runner.shutdown.escalated` (error): `reason = "second signal"` — fires
//!   when a second SIGINT/SIGTERM arrives during drain; process exits 130.
//! - `runner.shutdown.drain_start` (info)
//! - `runner.loop.start` (info)
//! - `runner.loop.exit` (info): `reason`
//! - `runner.watcher.ready` (info): `watched_dirs`, `scan_interval_secs`
//! - `runner.watcher.error` (error): `message`
//! - `runner.watcher.closed` (error)
//! - `runner.workers.ready` (info): `spawned_count`, `configured_count`
//! - `runner.worker.join_failed` (error): `dir_name`, `error`, optionally
//!   `reason` (set on hot-reload-driven drains)
//! - `runner.enqueue_failed` (error): `dir_name`, `filename`, `error`
//! - `runner.periodic_tick_failed` (error): `dir_name`, `error`
//!
//! ### Test-only emission caveat
//!
//! The vocabulary itself is not unit-tested (driving a `tracing-subscriber`
//! capture layer per event would be brittle and tightly couple tests to log
//! lines that should be free to add fields). Conformance is enforced by
//! review against this list, by the structural tests in each runner module,
//! and by Phase 9's end-to-end coverage.

pub mod cancel;
pub mod dispatch;
pub mod enqueue;
pub mod hot_reload;
pub mod recovery;
pub mod shutdown;
pub mod watch;
pub mod worker;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use thiserror::Error;
use tokio_util::sync::CancellationToken;
use tracing::{error, info};

use crate::config::ResolvedConfig;
use crate::state::{StateError, StateManager};

pub use crate::backend::registry::Registry;
pub use cancel::{run_with_grace, RunWithGraceOutcome};
pub use dispatch::{run_one, DispatchCtx};
pub use enqueue::{
    handle_intent_created, handle_periodic_tick, DirQueue, DirQueueHandle, EnqueueCtx, EnqueueError,
};
pub use hot_reload::{
    build_worker_ctx, handle_config_changed, ReloadCtx, ReloadError, ServeRuntimeState,
};
pub use recovery::{
    recover_in_progress, run_startup_recovery, stale_terminal_pass, sweep_orphan_pending,
    RecoveryCtx, RecoveryError,
};
pub use shutdown::install_signal_handlers;
pub use watch::{start as start_watcher, DirEvent, DirWatcher};
pub use worker::{spawn_worker, WorkerCtx, WorkerHandle, WorkerSpawnError};

/// Hard-coded periodic-scan interval for the watcher. Plan 6 calls out the
/// 30-second cadence as the v1 default; surfacing it as a config field is
/// tracked as an open question for a future phase.
const PERIODIC_SCAN_INTERVAL: Duration = Duration::from_secs(30);

/// Errors raised by [`serve`] before or during the main loop.
///
/// Failures BEFORE workers spawn (state DB open, recovery, watcher build)
/// cause `main` to exit non-zero per REQ-RUNNER-24. Failures DURING the
/// main loop are logged but do not abort the loop; the only loop-level
/// error path is the watcher channel closing, and `serve` treats that as
/// "drain and exit cleanly" rather than an `Err`.
///
/// `notify::Error` is wrapped as a string because that crate's error type
/// is not `Clone` and its `Send` properties have varied across versions;
/// the formatted form is sufficient for forensics and does not couple this
/// enum to a specific notify minor.
#[derive(Debug, Error)]
pub enum ServeError {
    /// Installing SIGINT/SIGTERM handlers failed at startup.
    #[error("signal handler install failed: {0}")]
    Signal(#[source] std::io::Error),

    /// Opening or sweeping the state DB failed.
    #[error("state DB error: {0}")]
    State(#[from] StateError),

    /// Startup recovery failed (`in_progress` sweep, orphan-pending, stale
    /// terminal pass). Per-row failures are logged and do not propagate;
    /// only state-DB-level failures reach this variant.
    #[error("startup recovery failed: {0}")]
    Recovery(#[from] RecoveryError),

    /// Building the filesystem watcher failed.
    #[error("watcher start failed: {0}")]
    Watcher(String),
}

/// Drive the watcher → enqueue main loop until shutdown trips OR the watcher
/// channel closes.
///
/// `biased;` in the `select!` ensures shutdown wins on simultaneous wake — if
/// a watcher event and a shutdown signal both arrive in the same poll, we
/// exit instead of dequeuing another intent.
///
/// On `ConfigChanged`, calls into [`hot_reload::handle_config_changed`] which
/// debounces, re-loads the config, and applies the diff in place. On error,
/// logs and continues; the runtime is observably unchanged on the failure
/// path (REQ-RUNNER-3).
async fn run_event_loop(
    shutdown: &CancellationToken,
    watcher: &mut DirWatcher,
    runtime: &mut hot_reload::ServeRuntimeState,
    config_path: &std::path::Path,
    state: &Arc<StateManager>,
    registry: &Arc<Registry>,
) {
    loop {
        tokio::select! {
            biased;
            () = shutdown.cancelled() => {
                info!(reason = "shutdown", "runner.loop.exit");
                break;
            }
            ev = watcher.recv() => match ev {
                Some(DirEvent::IntentCreated { dir_name, filename }) => {
                    if let Err(e) = handle_intent_created(&runtime.enqueue_ctx, &dir_name, &filename).await {
                        error!(
                            error = %e,
                            dir_name = %dir_name,
                            filename = %filename,
                            "runner.enqueue_failed",
                        );
                    }
                }
                Some(DirEvent::PeriodicTick { dir_name }) => {
                    if let Err(e) = handle_periodic_tick(&runtime.enqueue_ctx, &dir_name).await {
                        error!(
                            error = %e,
                            dir_name = %dir_name,
                            "runner.periodic_tick_failed",
                        );
                    }
                }
                Some(DirEvent::ConfigChanged) => {
                    let reload_ctx = hot_reload::ReloadCtx {
                        config_path,
                        state,
                        registry,
                        shutdown,
                    };
                    if let Err(e) = hot_reload::handle_config_changed(&reload_ctx, runtime).await {
                        // Distinct from `runner.config.reload.error` (config
                        // load itself failed) and `runner.config.reload.rejected`
                        // (validation rejected the new config); this fires when
                        // the reload orchestration returned an error variant
                        // that escaped the inner handlers.
                        error!(
                            error = %e,
                            "runner.config.reload.failed",
                        );
                    }
                }
                Some(DirEvent::WatcherError(msg)) => {
                    error!(
                        message = %msg,
                        "runner.watcher.error",
                    );
                }
                None => {
                    // Unexpected channel close while runner is active. The
                    // watcher and its tick task only drop their senders when
                    // the `DirWatcher` itself is dropped, which `serve` does
                    // at shutdown — so reaching this arm during the main
                    // loop means something is structurally wrong upstream.
                    // We still break to drain workers and exit cleanly
                    // rather than wedge, but the log is `error` so the
                    // condition is visible in forensics.
                    error!("runner.watcher.closed");
                    break;
                }
            }
        }
    }
}

/// Run the dispatch service: install signal handlers, open the state DB,
/// run startup recovery, spawn workers, then enter the main event loop.
///
/// This is the orchestration entry point; the binary in `src/main.rs` calls
/// it from the `Serve` arm. On a clean shutdown signal, every worker is
/// drained before the function returns.
///
/// # Errors
///
/// Returns [`ServeError`] for any pre-loop failure (signal install, state
/// DB open, startup recovery, watcher build). The main loop itself never
/// returns `Err`; loop-level enqueue / watcher errors are logged and the
/// loop continues.
pub async fn serve(
    config_path: PathBuf,
    cfg: ResolvedConfig,
    registry: Registry,
) -> Result<(), ServeError> {
    let shutdown = install_signal_handlers()
        .await
        .map_err(ServeError::Signal)?;
    serve_with_shutdown(shutdown, config_path, cfg, registry).await
}

/// Body of [`serve`] without the signal-handler install. Exposed for tests.
///
/// Tests construct a [`CancellationToken`] manually and trip it on the test's
/// own schedule, which avoids sending real OS signals to the test process
/// (racy, hostile to parallel test execution). Production callers should
/// always go through [`serve`] — the seam exists strictly so Phase 9 and
/// the unit test in this module can drive shutdown deterministically.
///
/// # Errors
///
/// See [`ServeError`].
pub async fn serve_with_shutdown(
    shutdown: CancellationToken,
    config_path: PathBuf,
    cfg: ResolvedConfig,
    registry: Registry,
) -> Result<(), ServeError> {
    info!(
        schema_version = cfg.schema_version,
        intent_dir_count = cfg.intent_dirs.len(),
        state_db_path = %cfg.globals.state_db_path.display(),
        config_path = %config_path.display(),
        "runner.startup",
    );
    // Plan step 13 vocabulary mirror: callers that pre-load the config
    // (the binary in `src/main.rs`) have no view into the runner module's
    // state DB path or schema version. Emitting a `runner.config.loaded`
    // line here keeps the canonical event in the runner so log filtering
    // works whether the operator boots through the binary or the library
    // entry point.
    info!(
        schema_version = cfg.schema_version,
        intent_dir_count = cfg.intent_dirs.len(),
        "runner.config.loaded",
    );

    // Step 1: open the state DB. REQ-RUNNER-24 — failures here are fatal.
    let state = Arc::new(StateManager::open(&cfg.globals.state_db_path)?);

    let cfg_arc = Arc::new(cfg);

    // Step 2: startup recovery. Three sequential passes (in_progress,
    // orphan-pending, stale-terminal) per Phase 5. Workers MUST NOT be
    // running yet.
    info!("runner.recovery.start");
    {
        let recovery_ctx = RecoveryCtx {
            state: &state,
            config: &cfg_arc,
        };
        run_startup_recovery(&recovery_ctx).await?;
    }
    info!("runner.recovery.complete");

    // Step 3: spawn one worker per intent dir. REQ-RUNNER-6 — a per-dir
    // failure to start does NOT abort the rest of the service; log and skip.
    let registry_arc = Arc::new(registry);
    let workers = spawn_initial_workers(&state, &cfg_arc, &registry_arc, &shutdown);

    // Step 4: build the watcher. Failure here is fatal — no enqueue source.
    //
    // The watcher's intent_dirs set is fixed at startup. Hot-reload (Phase 7)
    // does NOT rebuild the watcher when dirs are added or removed; see the
    // module-level docs in `hot_reload.rs` for the limitation and the
    // periodic-scan fallback.
    let intent_dirs: Vec<(String, PathBuf)> = cfg_arc
        .intent_dirs
        .iter()
        .map(|d| (d.name.clone(), d.intent_dir.clone()))
        .collect();
    let mut watcher = start_watcher(&intent_dirs, &config_path, PERIODIC_SCAN_INTERVAL)
        .map_err(|e| ServeError::Watcher(format!("{e}")))?;
    info!(
        watched_dirs = intent_dirs.len(),
        scan_interval_secs = PERIODIC_SCAN_INTERVAL.as_secs(),
        "runner.watcher.ready",
    );

    // Step 5: build the enqueue context and bundle everything mutable into
    // `ServeRuntimeState`. The runtime state owns the workers map, the
    // config Arc, the discovery-side enqueue ctx, and the debounce
    // bookkeeping; the main loop and `handle_config_changed` mutate it in
    // place.
    let queues: HashMap<String, DirQueueHandle> = workers
        .iter()
        .map(|(name, h)| (name.clone(), h.queue.handle()))
        .collect();
    let enqueue_ctx = EnqueueCtx {
        state: Arc::clone(&state),
        queues,
        config: Arc::clone(&cfg_arc),
    };
    let mut runtime = ServeRuntimeState {
        config: Arc::clone(&cfg_arc),
        workers,
        enqueue_ctx,
        debounce_until: None,
    };

    info!("runner.loop.start");
    run_event_loop(
        &shutdown,
        &mut watcher,
        &mut runtime,
        &config_path,
        &state,
        &registry_arc,
    )
    .await;

    // Step 7: drain.
    info!("runner.shutdown.drain_start");
    let drained_count = drain_all_workers(&mut runtime.workers).await;
    info!(drained_count, "runner.shutdown.complete");

    // `watcher` drops here — stops the notify handle and the interval task.
    drop(watcher);

    Ok(())
}

/// Spawn one worker per dir in `cfg_arc.intent_dirs`. REQ-RUNNER-6: a
/// per-dir failure to start does NOT abort the rest of the service; the
/// orchestrator logs and skips. Used by `serve_with_shutdown` at startup.
fn spawn_initial_workers(
    state: &Arc<StateManager>,
    cfg_arc: &Arc<ResolvedConfig>,
    registry_arc: &Arc<Registry>,
    shutdown: &CancellationToken,
) -> HashMap<String, WorkerHandle> {
    let mut workers: HashMap<String, WorkerHandle> = HashMap::new();
    for dir in &cfg_arc.intent_dirs {
        let worker_ctx = build_worker_ctx(
            Arc::clone(state),
            Arc::clone(cfg_arc),
            Arc::clone(registry_arc),
            shutdown.clone(),
        );
        // `spawn_worker` already logged a structured
        // `runner.dir.failed_to_start` event with the cause. The earlier
        // orchestrator-level `runner.dir.skipped` breadcrumb duplicated that
        // signal without adding information; dropped in plan step 13's
        // vocabulary sweep. The discarded `Err` is intentional.
        if let Ok(handle) = spawn_worker(&worker_ctx, dir) {
            workers.insert(dir.name.clone(), handle);
        }
    }
    info!(
        spawned_count = workers.len(),
        configured_count = cfg_arc.intent_dirs.len(),
        "runner.workers.ready",
    );
    workers
}

/// Drain every worker in `workers`. Returns the count for the
/// `runner.shutdown.complete` log line.
///
/// Two passes so workers drain in parallel rather than sequentially. If we
/// cancelled-and-awaited one at a time, a slow in-flight dispatch on
/// worker[0] would block worker[1] from even hearing the cancel signal
/// until worker[0] finished — turning a parallel drain into a serialized
/// one.
async fn drain_all_workers(workers: &mut HashMap<String, WorkerHandle>) -> usize {
    let count = workers.len();
    // Pass 1: signal every worker to stop. Tripping a cancel token is
    // idempotent and order-independent.
    for handle in workers.values() {
        handle.cancel.cancel();
    }
    // Pass 2: collect each worker's join result.
    for (_, handle) in workers.drain() {
        let dir_name = handle.dir_name.clone();
        if let Err(e) = handle.task.await {
            error!(
                dir_name = %dir_name,
                error = %e,
                "runner.worker.join_failed",
            );
        }
    }
    count
}

#[cfg(all(test, feature = "test-fixtures"))]
mod tests {
    use std::collections::HashSet;
    use std::num::NonZeroU32;
    use std::path::PathBuf;
    use std::time::Duration;

    use serde_json::json;
    use tempfile::tempdir;
    use tokio_util::sync::CancellationToken;

    use crate::backend::fake::{FakeBackend, FakeBackendScript};
    use crate::backend::registry::{BackendEntry, BoxedFactory, Registry};
    use crate::backend::Backend;
    use crate::config::{LogFormat, LogLevel, ResolvedConfig, ResolvedGlobals, ResolvedIntentDir};

    use super::serve_with_shutdown;

    /// Permissive JSON Schema for the test backend; we are exercising the
    /// orchestration path, not the schema validator.
    fn permissive_schema() -> serde_json::Value {
        json!({ "$schema": "https://json-schema.org/draft/2020-12/schema" })
    }

    /// Registry with a single `fake` selector that produces an empty-script
    /// `FakeBackend`. The test never enqueues anything, so the factory is
    /// invoked once at worker spawn and then idle.
    fn registry_with_fake() -> Registry {
        let factory: BoxedFactory = Box::new(|_cfg: &serde_json::Value| {
            let scripts: Vec<FakeBackendScript> = Vec::new();
            Ok(Box::new(FakeBackend::new(scripts)) as Box<dyn Backend + Send + Sync>)
        });
        let entry = BackendEntry::new(factory, permissive_schema(), Vec::new())
            .expect("permissive schema compiles");
        let mut r = Registry::new();
        r.register("fake", entry).expect("register fake");
        r
    }

    /// `serve_with_shutdown` should: open the state DB, run recovery on an
    /// empty DB (no-op), spawn the worker, start the watcher, enter the loop,
    /// observe the manually-tripped token, drain, and return Ok — all within
    /// a small bounded wall-clock window.
    #[tokio::test]
    async fn serve_with_shutdown_starts_recovers_and_drains_cleanly() {
        let temp = tempdir().expect("tempdir");
        let intent_dir = temp.path().join("intents");
        let response_dir = temp.path().join("responses");
        std::fs::create_dir(&intent_dir).expect("mkdir intents");
        std::fs::create_dir(&response_dir).expect("mkdir responses");
        // The watcher needs the config_path to exist for `notify::watch` to
        // accept it; an empty file is sufficient since Phase 6 does not
        // re-read it.
        let config_path: PathBuf = temp.path().join("config.toml");
        std::fs::write(&config_path, b"").expect("write config stub");

        let cfg = ResolvedConfig {
            schema_version: 1,
            globals: ResolvedGlobals {
                state_db_path: temp.path().join("state.sqlite"),
                log_level: LogLevel::Info,
                log_format: LogFormat::Text,
                cancellation_deadline_secs: NonZeroU32::new(30).unwrap(),
            },
            intent_dirs: vec![ResolvedIntentDir {
                name: "alpha".to_string(),
                intent_dir: intent_dir.clone(),
                response_dir: response_dir.clone(),
                workspace_dir: temp.path().to_path_buf(),
                backend: "fake".to_string(),
                backend_config: json!({}),
            }],
            redacted_fields: HashSet::new(),
            warnings: Vec::new(),
        };

        let shutdown = CancellationToken::new();
        let trip = shutdown.clone();

        // Trip shutdown after a short delay so `serve_with_shutdown` has
        // time to reach the main loop. A zero-delay trip would race the
        // pre-loop phases; the loop-entry log line happens after worker and
        // watcher setup, so 50ms is plenty for the orchestration path on
        // any machine that runs `cargo test`.
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            trip.cancel();
        });

        let result = tokio::time::timeout(
            Duration::from_secs(5),
            serve_with_shutdown(shutdown, config_path, cfg, registry_with_fake()),
        )
        .await
        .expect("serve_with_shutdown completes within 5s");

        result.expect("serve_with_shutdown returns Ok");
    }
}
