//! Hot-reload application.
//!
//! Implements plan steps 10 (apply a [`ConfigDiff`] to the running runtime)
//! and 11 (debounce rapid `ConfigChanged` events) of the
//! commission-runner-service plan. Phase 7.
//!
//! ## Behaviour
//!
//! 1. **Debounce** (plan step 11). Editor save patterns (`vim`'s `.swp` dance,
//!    write-then-rename) emit multiple `ConfigChanged` events for one
//!    operator save. [`handle_config_changed`] swallows any event that
//!    arrives within 250 ms of the previous accepted reload. Debouncing here
//!    is a non-blocking gate — we never `sleep` on the main loop's behalf.
//!    The first event wins, sets a deadline, and follow-up events fall into
//!    the early-return arm.
//!
//! 2. **Reload** (plan step 10). On an accepted event we call
//!    [`crate::config::reload`] against the prior config and apply the
//!    resulting [`ConfigDiff`] in the order REQ-CONFIG-22a specifies:
//!    globals → removed dirs (drained) → modified dirs (drained + respawned)
//!    → added dirs (spawned) → atomic Arc swap of the runtime config + a
//!    fresh [`EnqueueCtx`] reflecting the new queues map.
//!
//! ## Watcher-not-updated limitation
//!
//! The filesystem watcher's `intent_dirs` set is fixed at startup. Hot-reload
//! does NOT rebuild the watcher. The implications:
//!
//! - A newly-added dir is NOT seen by the watcher; new intents in that dir
//!   are picked up via the periodic scan (30 s by default) instead of via
//!   `IntentCreated` events. Operators see a delay between dropping an
//!   intent file and the runner enqueuing it.
//! - A removed dir's notify handle keeps firing until the watcher is dropped
//!   at shutdown. Stale `IntentCreated` events for removed dirs are dropped
//!   harmlessly at the enqueue layer because their `dir_name` is no longer
//!   in `EnqueueCtx::queues` — `handle_intent_created` returns
//!   `EnqueueError::UnknownDir`, which the main loop logs at error level
//!   and continues past.
//!
//! A v2 enhancement would rebuild the watcher on `diff.added`/`diff.removed`.
//! See the divergence note in `.lore/work/notes/commission-runner-service.md`.
//!
//! ## Failure handling
//!
//! REQ-RUNNER-3: a failed reload (parse error, validation error,
//! `state_db_path` change) MUST retain the prior config and continue. The
//! runner main loop calls [`handle_config_changed`] and logs the
//! [`ReloadError`] at error level on its way back; the runtime is observably
//! unchanged on this path.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use thiserror::Error;
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

use crate::backend::registry::Registry;
use crate::config::{self, ConfigError, ReloadOutcome, ResolvedConfig};
use crate::log;
use crate::runner::enqueue::EnqueueCtx;
use crate::runner::worker::{spawn_worker, WorkerCtx, WorkerHandle, WorkerSpawnError};
use crate::state::StateManager;

/// Debounce window. The first `ConfigChanged` event in any 250 ms window is
/// the only one we process; follow-up events from the same operator save
/// (vim `.swp` dance, write-then-rename) fall into the early-return branch
/// of [`handle_config_changed`].
///
/// Tuned by REQ-RUNNER-25 (plan step 11): "small enough that an operator
/// does not notice the delay; large enough to swallow a single editor save's
/// event burst."
const DEBOUNCE_WINDOW: Duration = Duration::from_millis(250);

/// Read-only references the reload path needs to spawn replacement workers
/// and ask the config crate for a fresh load.
///
/// Borrowed (rather than cloned) so the caller's `serve_with_shutdown` keeps
/// ownership of the long-lived handles. Lifetime parameter is the call's
/// lifetime; nothing in this struct outlives the call.
pub struct ReloadCtx<'a> {
    /// Path the operator's config was loaded from. Re-read on every
    /// accepted event.
    pub config_path: &'a Path,
    /// Shared state DB facade. Used to build replacement [`WorkerCtx`]s.
    pub state: &'a Arc<StateManager>,
    /// Frozen backend registry assembled at startup. Used to ask
    /// [`crate::config::reload`] for per-backend schema validation.
    pub registry: &'a Arc<Registry>,
    /// Global shutdown token. Replacement workers derive a child token from
    /// this so a top-level cancel reaches every worker.
    pub shutdown: &'a CancellationToken,
}

/// Mutable runtime state owned by `serve_with_shutdown` and threaded through
/// the main loop. [`handle_config_changed`] mutates this in place when an
/// accepted reload changes anything.
///
/// Constructed once at startup. Replaces the loose locals (`workers`,
/// `enqueue_ctx`, `cfg_arc`) the v1 main loop carried.
pub struct ServeRuntimeState {
    /// Currently-active resolved config. Replaced by an [`Arc::clone`] of a
    /// freshly-loaded `ResolvedConfig` when a reload is accepted.
    pub config: Arc<ResolvedConfig>,
    /// Live worker handles, keyed by dir name. Removed/modified workers are
    /// drained and dropped from this map; added workers are inserted.
    pub workers: HashMap<String, WorkerHandle>,
    /// Discovery-side context. Rebuilt from the current `workers` and
    /// `config` after every accepted reload so a watcher event sees the new
    /// queue map and the new config snapshot atomically.
    pub enqueue_ctx: EnqueueCtx,
    /// Earliest instant at which the next `ConfigChanged` event is allowed
    /// to trigger a reload. `None` before the first event in the runner's
    /// lifetime.
    pub debounce_until: Option<Instant>,
}

/// Errors surfaced by [`handle_config_changed`].
///
/// Returned to the caller for forensics; the caller (the main loop) logs at
/// error level and continues. None of these abort the service.
///
/// In v1, [`crate::config::reload`] folds every parse, validation, and
/// `state_db_path` failure into [`ReloadOutcome::Rejected`] rather than
/// returning `Err` — those paths never reach [`ReloadError::Config`].
/// The variant is kept for forward compatibility with a future config
/// surface that surfaces non-Rejected errors (e.g. a registry signature
/// mismatch). [`ReloadError::WorkerSpawn`] is similarly reserved: today
/// per-dir spawn failures during diff application are logged and skipped,
/// so the rest of the diff still applies.
#[derive(Debug, Error)]
pub enum ReloadError {
    /// I/O / parse / validation failure that bypassed the
    /// [`ReloadOutcome::Rejected`] folding. Reserved; not produced in v1.
    #[error("config reload failed: {0}")]
    Config(#[from] ConfigError),

    /// A worker spawn failed during diff application. Reserved; today
    /// per-dir spawn failures are logged and skipped rather than aborting
    /// the reload.
    #[error("worker spawn failed for dir {dir_name:?}: {source}")]
    WorkerSpawn {
        /// The dir whose spawn failed.
        dir_name: String,
        /// The underlying spawn error.
        #[source]
        source: WorkerSpawnError,
    },
}

/// Build a [`WorkerCtx`] for a hot-reload spawn (or for initial startup).
///
/// Used by both `serve_with_shutdown`'s startup loop and
/// [`handle_config_changed`]'s diff application. Centralised so the two
/// call sites cannot drift in the set of long-lived handles they pass.
#[must_use]
pub const fn build_worker_ctx(
    state: Arc<StateManager>,
    config: Arc<ResolvedConfig>,
    registry: Arc<Registry>,
    shutdown: CancellationToken,
) -> WorkerCtx {
    WorkerCtx {
        state,
        config,
        registry,
        shutdown,
    }
}

/// Apply one `ConfigChanged` event.
///
/// 1. Debounce. If `now` is before `runtime.debounce_until`, return Ok
///    without touching anything.
/// 2. Re-read the config from disk via [`crate::config::reload`].
/// 3. On a parse / I/O error, log `runner.config.reload.error` and return
///    Err.
/// 4. On a validation reject (or `state_db_path` change), log
///    `runner.config.reload.rejected` and return Ok. The runtime is
///    unchanged. (REQ-RUNNER-3.)
/// 5. On accept, apply the diff: globals → removed → modified → added →
///    Arc swap → rebuild `EnqueueCtx`.
///
/// # Errors
///
/// - [`ReloadError::Config`] when the file cannot be read or parsed. The
///   runtime is unchanged. In v1, [`crate::config::reload`] folds parse and
///   validation failures into [`ReloadOutcome::Rejected`], so this variant
///   is currently unreachable; it's kept for forward compatibility.
/// - [`ReloadError::WorkerSpawn`] is *never* returned; per-dir spawn
///   failures during diff application are logged and skipped so the rest of
///   the diff still applies. The variant is reserved for future use.
pub async fn handle_config_changed(
    ctx: &ReloadCtx<'_>,
    runtime: &mut ServeRuntimeState,
) -> Result<(), ReloadError> {
    if is_debounced(runtime) {
        return Ok(());
    }
    runtime.debounce_until = Some(Instant::now() + DEBOUNCE_WINDOW);

    let outcome = config::reload(ctx.config_path, &runtime.config, ctx.registry).map_err(|e| {
        error!(
            message = %e,
            config_path = %ctx.config_path.display(),
            "runner.config.reload.error",
        );
        ReloadError::Config(e)
    })?;

    let (new_cfg, diff) = match outcome {
        ReloadOutcome::Rejected(e) => {
            error!(
                error = %e,
                config_path = %ctx.config_path.display(),
                "runner.config.reload.rejected",
            );
            return Ok(());
        }
        ReloadOutcome::Accepted(cfg, diff) => (cfg, diff),
    };

    // Empty diff: nothing to do beyond a marker log so operators see the
    // event reached the runner and was a no-op.
    if is_empty_diff(&diff) {
        info!("runner.config.reload.no_change");
        return Ok(());
    }

    apply_diff(ctx, runtime, new_cfg, &diff).await;
    Ok(())
}

/// True iff a [`crate::config::ConfigDiff`] would change nothing: no globals
/// touched and no dir adds, removes, or modifications.
const fn is_empty_diff(diff: &crate::config::ConfigDiff) -> bool {
    diff.globals_changed.is_empty()
        && diff.dirs_added.is_empty()
        && diff.dirs_removed.is_empty()
        && diff.dirs_modified.is_empty()
}

/// True iff the previous accepted reload's debounce window has not yet
/// elapsed. Logs at debug so operators don't see a line per spurious editor
/// event.
fn is_debounced(runtime: &ServeRuntimeState) -> bool {
    let Some(deadline) = runtime.debounce_until else {
        return false;
    };
    if Instant::now() < deadline {
        tracing::debug!("runner.config.reload.debounced");
        true
    } else {
        false
    }
}

/// Apply an accepted diff to `runtime` in REQ-CONFIG-22a order: globals →
/// removed → modified → added → Arc swap → rebuild `EnqueueCtx`. Per-dir
/// spawn failures are logged and skipped (the rest of the diff still applies);
/// they do not fail the call.
async fn apply_diff(
    ctx: &ReloadCtx<'_>,
    runtime: &mut ServeRuntimeState,
    new_cfg: ResolvedConfig,
    diff: &crate::config::ConfigDiff,
) {
    // Globals first. log::reload pushes the new level into the
    // tracing-subscriber reload handle. The cancellation deadline is read
    // via the per-dispatch `DispatchCtx::config` path; the Arc swap below
    // makes it observable.
    if !diff.globals_changed.is_empty() {
        log::reload(&new_cfg.globals);
        info!(
            log_level_changed = diff.globals_changed.log_level.is_some(),
            log_format_changed = diff.globals_changed.log_format.is_some(),
            cancellation_deadline_changed =
                diff.globals_changed.cancellation_deadline_secs.is_some(),
            "runner.config.reload.globals",
        );
    }

    // Removed first so freed resources are available before any rebuild
    // requests the same response_dir.
    for name in &diff.dirs_removed {
        drain_worker(runtime, name, "removed").await;
    }

    let new_cfg_arc = Arc::new(new_cfg);

    // Modified dirs: drain old, spawn new against the new config.
    for modification in &diff.dirs_modified {
        drain_worker(runtime, &modification.name, "modified").await;
        respawn_worker(ctx, runtime, &new_cfg_arc, &modification.new, "modified");
    }

    // Added dirs.
    for added in &diff.dirs_added {
        respawn_worker(ctx, runtime, &new_cfg_arc, added, "added");
    }

    // Atomic config swap.
    runtime.config = Arc::clone(&new_cfg_arc);

    // Rebuild the discovery-side ctx so watcher events route to the new
    // queue map. The dispatch path's per-dispatch Arc clone is unaffected;
    // this is purely the discovery side.
    runtime.enqueue_ctx = EnqueueCtx {
        state: Arc::clone(ctx.state),
        queues: runtime
            .workers
            .iter()
            .map(|(name, h)| (name.clone(), h.queue.handle()))
            .collect(),
        config: Arc::clone(&runtime.config),
    };

    info!(
        added = diff.dirs_added.len(),
        removed = diff.dirs_removed.len(),
        modified = diff.dirs_modified.len(),
        "runner.config.reload.success",
    );
}

/// Spawn a worker for `dir` against `new_cfg_arc`, inserting it into
/// `runtime.workers` on success. Spawn failures log at `warn!` and leave
/// the dir offline; the rest of the diff still applies.
fn respawn_worker(
    ctx: &ReloadCtx<'_>,
    runtime: &mut ServeRuntimeState,
    new_cfg_arc: &Arc<ResolvedConfig>,
    dir: &crate::config::ResolvedIntentDir,
    reason: &'static str,
) {
    let worker_ctx = build_worker_ctx(
        Arc::clone(ctx.state),
        Arc::clone(new_cfg_arc),
        Arc::clone(ctx.registry),
        ctx.shutdown.clone(),
    );
    match spawn_worker(&worker_ctx, dir) {
        Ok(handle) => {
            runtime.workers.insert(dir.name.clone(), handle);
            // The filesystem watcher's `intent_dirs` set is fixed at service
            // startup (see `watch::start`). A dir spawned during hot-reload is
            // NOT registered with the watcher in v1, so realtime FS events
            // never reach this dir; new intent files are only discovered by
            // the 30s periodic scan. This is operator-facing observability,
            // not behaviour change — emitted at warn so it surfaces in default
            // log filtering. Modified dirs keep their existing watcher
            // registration; only added dirs hit this case.
            if reason == "added" {
                warn!(
                    dir_name = %dir.name,
                    "runner.dir.scan_only",
                );
            }
        }
        Err(e) => {
            warn!(
                dir_name = %dir.name,
                error = %e,
                reason = reason,
                "runner.config.reload.spawn_failed",
            );
        }
    }
}

/// Drain one worker by name. Logs at info on completion; on a join error
/// logs at error and continues. No-op if the dir is not in `workers`.
async fn drain_worker(runtime: &mut ServeRuntimeState, name: &str, reason: &'static str) {
    let Some(handle) = runtime.workers.remove(name) else {
        // Should not happen: the diff named a dir that wasn't in the map.
        warn!(
            dir_name = %name,
            reason = reason,
            "runner.config.reload.drain.missing",
        );
        return;
    };
    handle.cancel.cancel();
    let dir_name = handle.dir_name.clone();
    if let Err(e) = handle.task.await {
        error!(
            dir_name = %dir_name,
            error = %e,
            reason = reason,
            "runner.worker.join_failed",
        );
    } else {
        info!(
            dir_name = %dir_name,
            reason = reason,
            "runner.dir.stop",
        );
    }
}

#[cfg(all(test, feature = "test-fixtures"))]
mod tests {
    use super::*;

    use std::collections::HashSet;
    use std::num::NonZeroU32;
    use std::path::PathBuf;

    use serde_json::json;
    use tempfile::TempDir;

    use crate::backend::fake::{FakeBackend, FakeBackendScript};
    use crate::backend::registry::{BackendEntry, BoxedFactory, Registry};
    use crate::backend::Backend;

    /// Permissive schema (`{}`) accepts any `backend_config`.
    fn permissive_schema() -> serde_json::Value {
        json!({})
    }

    /// Registry with a single `fake` selector that produces empty-script
    /// `FakeBackend`s. Each `Registry::build` call mints a fresh backend.
    fn registry_with_fake() -> Arc<Registry> {
        let factory: BoxedFactory = Box::new(|_cfg: &serde_json::Value| {
            let scripts: Vec<FakeBackendScript> = Vec::new();
            Ok(Box::new(FakeBackend::new(scripts)) as Box<dyn Backend + Send + Sync>)
        });
        let entry = BackendEntry::new(factory, permissive_schema(), Vec::new())
            .expect("permissive schema compiles");
        let mut r = Registry::new();
        r.register("fake", entry).expect("register fake");
        Arc::new(r)
    }

    /// Bundle of tempdirs and shared handles used by the reload tests.
    struct Fixture {
        temp: TempDir,
        config_path: PathBuf,
        state_db_path: PathBuf,
        state: Arc<StateManager>,
        registry: Arc<Registry>,
        shutdown: CancellationToken,
    }

    impl Fixture {
        fn new() -> Self {
            let temp = TempDir::new().expect("tempdir");
            let config_path = temp.path().join("config.toml");
            let state_db_path = temp.path().join("state.sqlite");
            let state = Arc::new(StateManager::open(&state_db_path).expect("open state"));
            let registry = registry_with_fake();
            let shutdown = CancellationToken::new();
            Self {
                temp,
                config_path,
                state_db_path,
                state,
                registry,
                shutdown,
            }
        }

        fn ctx(&self) -> ReloadCtx<'_> {
            ReloadCtx {
                config_path: &self.config_path,
                state: &self.state,
                registry: &self.registry,
                shutdown: &self.shutdown,
            }
        }
    }

    /// Write a TOML config with the given dirs. The `state_db_path` is fixed
    /// at `state.sqlite` under the fixture tempdir so tests don't trip the
    /// `state_db_path` immutability rule.
    fn write_config(f: &Fixture, dirs: &[(&str, &str, &str, &str)]) {
        use std::fmt::Write as _;
        let mut s = String::new();
        s.push_str("schema_version = 1\n\n");
        s.push_str("[globals]\n");
        let db = f.state_db_path.display().to_string();
        writeln!(s, "state_db_path = {db:?}").expect("fmt");
        s.push_str("log_level = \"info\"\n");
        s.push_str("cancellation_deadline_secs = 5\n\n");
        for (name, intent, response, backend) in dirs {
            s.push_str("[[intent_dirs]]\n");
            writeln!(s, "name = {name:?}").expect("fmt");
            writeln!(s, "intent_dir = {intent:?}").expect("fmt");
            writeln!(s, "response_dir = {response:?}").expect("fmt");
            writeln!(s, "workspace_dir = {intent:?}").expect("fmt");
            writeln!(s, "backend = {backend:?}").expect("fmt");
            s.push_str("[intent_dirs.backend_config]\n");
            s.push_str("model = \"opus\"\n\n");
        }
        std::fs::write(&f.config_path, s).expect("write config");
    }

    fn make_dir(name: &str, intent: &Path, response: &Path) -> ResolvedIntentDir {
        ResolvedIntentDir {
            name: name.to_string(),
            intent_dir: intent.to_path_buf(),
            response_dir: response.to_path_buf(),
            workspace_dir: intent.to_path_buf(),
            backend: "fake".to_string(),
            backend_config: json!({"model": "opus"}),
        }
    }

    fn make_globals(state_db: &Path) -> ResolvedGlobals {
        ResolvedGlobals {
            state_db_path: state_db.to_path_buf(),
            log_level: LogLevel::Info,
            log_format: LogFormat::Text,
            cancellation_deadline_secs: NonZeroU32::new(5).expect("non-zero"),
        }
    }

    fn make_config(globals: ResolvedGlobals, dirs: Vec<ResolvedIntentDir>) -> ResolvedConfig {
        ResolvedConfig {
            schema_version: 1,
            globals,
            intent_dirs: dirs,
            redacted_fields: HashSet::new(),
            warnings: Vec::new(),
        }
    }

    /// Build a `ServeRuntimeState` from a starting config: spawn workers for
    /// each dir, build the enqueue ctx, leave `debounce_until` None.
    fn make_runtime(f: &Fixture, cfg: ResolvedConfig) -> ServeRuntimeState {
        let cfg_arc = Arc::new(cfg);
        let mut workers: HashMap<String, WorkerHandle> = HashMap::new();
        for dir in &cfg_arc.intent_dirs {
            let worker_ctx = build_worker_ctx(
                Arc::clone(&f.state),
                Arc::clone(&cfg_arc),
                Arc::clone(&f.registry),
                f.shutdown.clone(),
            );
            let handle = spawn_worker(&worker_ctx, dir).expect("spawn worker");
            workers.insert(dir.name.clone(), handle);
        }
        let enqueue_ctx = EnqueueCtx {
            state: Arc::clone(&f.state),
            queues: workers
                .iter()
                .map(|(n, h)| (n.clone(), h.queue.handle()))
                .collect(),
            config: Arc::clone(&cfg_arc),
        };
        ServeRuntimeState {
            config: cfg_arc,
            workers,
            enqueue_ctx,
            debounce_until: None,
        }
    }

    use crate::config::{LogFormat, LogLevel, ResolvedGlobals, ResolvedIntentDir};

    /// Test 1: rapid follow-up `ConfigChanged` events fall into the
    /// debounce arm.
    ///
    /// Strategy: start with one dir, write an edited config that adds a
    /// second dir, fire the first event (debounce deadline gets set, dir b
    /// is added). Then write yet another config that adds a third dir, fire
    /// a second event WITHIN the debounce window — assert the third dir was
    /// NOT added. The second event must have hit the early-return arm.
    #[tokio::test]
    async fn debounce_swallows_rapid_changes() {
        let f = Fixture::new();
        let intent_a = f.temp.path().join("intents-a");
        let response_a = f.temp.path().join("responses-a");
        let intent_b = f.temp.path().join("intents-b");
        let response_b = f.temp.path().join("responses-b");
        let intent_c = f.temp.path().join("intents-c");
        let response_c = f.temp.path().join("responses-c");
        for d in [
            &intent_a,
            &response_a,
            &intent_b,
            &response_b,
            &intent_c,
            &response_c,
        ] {
            std::fs::create_dir(d).expect("mkdir");
        }

        let cfg = make_config(
            make_globals(&f.state_db_path),
            vec![make_dir("a", &intent_a, &response_a)],
        );
        let mut runtime = make_runtime(&f, cfg);
        assert_eq!(runtime.workers.len(), 1);

        // First edit: add dir b. First call applies it.
        write_config(
            &f,
            &[
                (
                    "a",
                    intent_a.to_str().unwrap(),
                    response_a.to_str().unwrap(),
                    "fake",
                ),
                (
                    "b",
                    intent_b.to_str().unwrap(),
                    response_b.to_str().unwrap(),
                    "fake",
                ),
            ],
        );
        handle_config_changed(&f.ctx(), &mut runtime)
            .await
            .expect("first reload");
        assert_eq!(runtime.workers.len(), 2);
        assert!(runtime.workers.contains_key("b"));
        assert!(runtime.debounce_until.is_some());

        // Second edit (would add dir c) — but the second call must be
        // debounced and the runtime must NOT pick up c.
        write_config(
            &f,
            &[
                (
                    "a",
                    intent_a.to_str().unwrap(),
                    response_a.to_str().unwrap(),
                    "fake",
                ),
                (
                    "b",
                    intent_b.to_str().unwrap(),
                    response_b.to_str().unwrap(),
                    "fake",
                ),
                (
                    "c",
                    intent_c.to_str().unwrap(),
                    response_c.to_str().unwrap(),
                    "fake",
                ),
            ],
        );
        handle_config_changed(&f.ctx(), &mut runtime)
            .await
            .expect("debounced reload returns Ok");
        assert_eq!(
            runtime.workers.len(),
            2,
            "third dir must NOT have been added: debounced",
        );
        assert!(!runtime.workers.contains_key("c"));

        f.shutdown.cancel();
        for (_, h) in runtime.workers.drain() {
            let _ = h.task.await;
        }
    }

    /// Test 2: a parse error is folded into [`ReloadOutcome::Rejected`] by
    /// `config::reload`. `handle_config_changed` returns Ok, logs the
    /// rejection, and leaves the runtime untouched (REQ-RUNNER-3).
    #[tokio::test]
    async fn reload_error_retains_prior_config() {
        let f = Fixture::new();
        let intent_dir = f.temp.path().join("intents-a");
        let response_dir = f.temp.path().join("responses-a");
        std::fs::create_dir(&intent_dir).expect("mkdir");
        std::fs::create_dir(&response_dir).expect("mkdir");
        write_config(
            &f,
            &[(
                "alpha",
                intent_dir.to_str().unwrap(),
                response_dir.to_str().unwrap(),
                "fake",
            )],
        );

        let cfg = make_config(
            make_globals(&f.state_db_path),
            vec![make_dir("alpha", &intent_dir, &response_dir)],
        );
        let mut runtime = make_runtime(&f, cfg);
        let prior_config_arc = Arc::clone(&runtime.config);

        // Overwrite the config file with garbage.
        std::fs::write(&f.config_path, b"=== not toml ===").expect("write bad config");
        let result = handle_config_changed(&f.ctx(), &mut runtime).await;
        assert!(
            result.is_ok(),
            "rejected reload returns Ok per REQ-RUNNER-3: {result:?}",
        );

        assert!(
            Arc::ptr_eq(&prior_config_arc, &runtime.config),
            "runtime.config must not change on rejected reload",
        );
        assert_eq!(runtime.workers.len(), 1);
        assert!(runtime.workers.contains_key("alpha"));

        f.shutdown.cancel();
        for (_, h) in runtime.workers.drain() {
            let _ = h.task.await;
        }
    }

    /// Test 3: adding a new dir spawns a worker for it.
    #[tokio::test]
    async fn reload_adds_new_dir_spawns_worker() {
        let f = Fixture::new();
        let intent_a = f.temp.path().join("intents-a");
        let response_a = f.temp.path().join("responses-a");
        let intent_b = f.temp.path().join("intents-b");
        let response_b = f.temp.path().join("responses-b");
        std::fs::create_dir(&intent_a).expect("mkdir");
        std::fs::create_dir(&response_a).expect("mkdir");
        std::fs::create_dir(&intent_b).expect("mkdir");
        std::fs::create_dir(&response_b).expect("mkdir");

        // Initial config: dir a only.
        let cfg_a = make_config(
            make_globals(&f.state_db_path),
            vec![make_dir("a", &intent_a, &response_a)],
        );
        let mut runtime = make_runtime(&f, cfg_a);
        assert_eq!(runtime.workers.len(), 1);

        // Edit config to include both a and b.
        write_config(
            &f,
            &[
                (
                    "a",
                    intent_a.to_str().unwrap(),
                    response_a.to_str().unwrap(),
                    "fake",
                ),
                (
                    "b",
                    intent_b.to_str().unwrap(),
                    response_b.to_str().unwrap(),
                    "fake",
                ),
            ],
        );

        let result = handle_config_changed(&f.ctx(), &mut runtime).await;
        assert!(result.is_ok(), "reload should succeed: {result:?}");
        assert_eq!(runtime.workers.len(), 2);
        assert!(runtime.workers.contains_key("a"));
        assert!(runtime.workers.contains_key("b"));
        // Enqueue ctx must reflect the new map.
        assert!(runtime.enqueue_ctx.queues.contains_key("a"));
        assert!(runtime.enqueue_ctx.queues.contains_key("b"));

        f.shutdown.cancel();
        for (_, h) in runtime.workers.drain() {
            let _ = h.task.await;
        }
    }

    /// Test 4: removing a dir drains its worker.
    #[tokio::test]
    async fn reload_removes_dir_drains_worker() {
        let f = Fixture::new();
        let intent_a = f.temp.path().join("intents-a");
        let response_a = f.temp.path().join("responses-a");
        let intent_b = f.temp.path().join("intents-b");
        let response_b = f.temp.path().join("responses-b");
        for d in [&intent_a, &response_a, &intent_b, &response_b] {
            std::fs::create_dir(d).expect("mkdir");
        }

        let cfg_ab = make_config(
            make_globals(&f.state_db_path),
            vec![
                make_dir("a", &intent_a, &response_a),
                make_dir("b", &intent_b, &response_b),
            ],
        );
        let mut runtime = make_runtime(&f, cfg_ab);
        assert_eq!(runtime.workers.len(), 2);

        // Edit config to drop b.
        write_config(
            &f,
            &[(
                "a",
                intent_a.to_str().unwrap(),
                response_a.to_str().unwrap(),
                "fake",
            )],
        );

        let result = handle_config_changed(&f.ctx(), &mut runtime).await;
        assert!(result.is_ok(), "reload should succeed: {result:?}");
        assert_eq!(runtime.workers.len(), 1);
        assert!(runtime.workers.contains_key("a"));
        assert!(!runtime.workers.contains_key("b"));
        assert!(!runtime.enqueue_ctx.queues.contains_key("b"));

        f.shutdown.cancel();
        for (_, h) in runtime.workers.drain() {
            let _ = h.task.await;
        }
    }

    /// Write a TOML config that points at a CUSTOM `state_db_path` (not the
    /// fixture default). Used to exercise the immutability rule.
    fn write_config_with_state_db(f: &Fixture, state_db: &Path, model: &str) {
        use std::fmt::Write as _;
        let intent = f.temp.path().join("intents-a");
        let response = f.temp.path().join("responses-a");
        let _ = std::fs::create_dir(&intent);
        let _ = std::fs::create_dir(&response);
        let intent_s = intent.to_str().unwrap();
        let response_s = response.to_str().unwrap();
        let db_s = state_db.display().to_string();
        let mut s = String::new();
        s.push_str("schema_version = 1\n\n");
        s.push_str("[globals]\n");
        writeln!(s, "state_db_path = {db_s:?}").expect("fmt");
        s.push_str("log_level = \"info\"\n");
        s.push_str("cancellation_deadline_secs = 5\n\n");
        s.push_str("[[intent_dirs]]\n");
        s.push_str("name = \"a\"\n");
        writeln!(s, "intent_dir = {intent_s:?}").expect("fmt");
        writeln!(s, "response_dir = {response_s:?}").expect("fmt");
        writeln!(s, "workspace_dir = {intent_s:?}").expect("fmt");
        s.push_str("backend = \"fake\"\n");
        s.push_str("[intent_dirs.backend_config]\n");
        writeln!(s, "model = {model:?}").expect("fmt");
        std::fs::write(&f.config_path, s).expect("write config");
    }

    /// Test 5: modifying a dir's `backend_config` drains the old worker and
    /// spawns a new one.
    #[tokio::test]
    async fn reload_modifies_dir_drains_and_respawns() {
        let f = Fixture::new();
        let intent_a = f.temp.path().join("intents-a");
        let response_a = f.temp.path().join("responses-a");
        for d in [&intent_a, &response_a] {
            std::fs::create_dir(d).expect("mkdir");
        }

        let mut dir = make_dir("a", &intent_a, &response_a);
        dir.backend_config = json!({"model": "opus"});
        let cfg = make_config(make_globals(&f.state_db_path), vec![dir]);
        let mut runtime = make_runtime(&f, cfg);
        let original_queue = Arc::clone(&runtime.workers.get("a").expect("dir a").queue);

        // Edit to a different backend_config so the diff sees Modified.
        write_config_with_state_db(&f, &f.state_db_path, "haiku");

        let result = handle_config_changed(&f.ctx(), &mut runtime).await;
        assert!(result.is_ok(), "reload should succeed: {result:?}");
        assert_eq!(runtime.workers.len(), 1);

        // The new worker handle must be a different DirQueue Arc than the old.
        let new_queue = Arc::clone(&runtime.workers.get("a").expect("dir a").queue);
        assert!(
            !Arc::ptr_eq(&original_queue, &new_queue),
            "modified dir must have a fresh DirQueue (worker was respawned)",
        );
        // Config Arc must reflect the new backend_config.
        let dir_now = runtime
            .config
            .intent_dirs
            .iter()
            .find(|d| d.name == "a")
            .expect("dir a present");
        assert_eq!(dir_now.backend_config, json!({"model": "haiku"}));

        f.shutdown.cancel();
        for (_, h) in runtime.workers.drain() {
            let _ = h.task.await;
        }
    }

    /// Test 6: identical config → diff is empty → no work.
    #[tokio::test]
    async fn reload_swallowed_when_diff_is_empty() {
        let f = Fixture::new();
        let intent_a = f.temp.path().join("intents-a");
        let response_a = f.temp.path().join("responses-a");
        for d in [&intent_a, &response_a] {
            std::fs::create_dir(d).expect("mkdir");
        }
        write_config(
            &f,
            &[(
                "a",
                intent_a.to_str().unwrap(),
                response_a.to_str().unwrap(),
                "fake",
            )],
        );

        let cfg = make_config(
            make_globals(&f.state_db_path),
            vec![make_dir("a", &intent_a, &response_a)],
        );
        let mut runtime = make_runtime(&f, cfg);
        let prior_config = Arc::clone(&runtime.config);
        let prior_queue = Arc::clone(&runtime.workers.get("a").expect("dir a").queue);

        // No edit: just trigger the reload. Diff is empty; runtime unchanged.
        let result = handle_config_changed(&f.ctx(), &mut runtime).await;
        assert!(result.is_ok(), "reload should succeed: {result:?}");

        // Config Arc must NOT have been swapped.
        assert!(Arc::ptr_eq(&prior_config, &runtime.config));
        // Worker handles unchanged.
        let now_queue = Arc::clone(&runtime.workers.get("a").expect("dir a").queue);
        assert!(Arc::ptr_eq(&prior_queue, &now_queue));

        f.shutdown.cancel();
        for (_, h) in runtime.workers.drain() {
            let _ = h.task.await;
        }
    }

    /// Test 7: a `state_db_path` change is rejected; runtime is unchanged.
    #[tokio::test]
    async fn reload_with_state_db_path_change_rejected() {
        let f = Fixture::new();
        let intent_a = f.temp.path().join("intents-a");
        let response_a = f.temp.path().join("responses-a");
        for d in [&intent_a, &response_a] {
            std::fs::create_dir(d).expect("mkdir");
        }

        let cfg = make_config(
            make_globals(&f.state_db_path),
            vec![make_dir("a", &intent_a, &response_a)],
        );
        let mut runtime = make_runtime(&f, cfg);
        let prior_config = Arc::clone(&runtime.config);

        // Write a config that points at a different state DB path.
        let other_db = f.temp.path().join("other.sqlite");
        write_config_with_state_db(&f, &other_db, "opus");

        let result = handle_config_changed(&f.ctx(), &mut runtime).await;
        assert!(
            result.is_ok(),
            "rejected reload returns Ok per REQ-RUNNER-3",
        );
        assert!(
            Arc::ptr_eq(&prior_config, &runtime.config),
            "runtime.config must not change on reject",
        );

        f.shutdown.cancel();
        for (_, h) in runtime.workers.drain() {
            let _ = h.task.await;
        }
    }
}
