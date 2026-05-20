//! Per-directory worker tasks.
//!
//! Implements plan step 5 of the commission-runner-service plan
//! (REQ-RUNNER-6 dir-failed-to-start tolerance, REQ-RUNNER-19 serial within
//! dir, REQ-RUNNER-20 concurrent across dirs).
//!
//! One worker task per `ResolvedIntentDir`. The worker:
//!
//! 1. Owns the `Box<dyn Backend>` instance for the lifetime of the dir.
//! 2. Pops intent ids off the dir's [`DirQueue`] in arrival order.
//! 3. Calls [`run_one`] for each id with a freshly-built [`DispatchCtx`] that
//!    borrows the long-lived backend handle.
//! 4. Cooperates with the worker's cancellation token. The token is a child of
//!    the global shutdown token (Phase 6) so a top-level `cancel()` reaches
//!    every worker. Cancellation only takes effect between dispatches; an
//!    in-flight `run_one` observes the same token via the dispatch path's
//!    `run_with_grace` wrapping (Phase 3) and shuts down per REQ-BACKEND-11.
//!
//! The plan's [`WorkerHandle`] sketch listed `queue_signal: Arc<Notify>`. The
//! Phase 2 work encapsulated the signal inside [`DirQueue`] / [`DirQueueHandle`];
//! exposing the `Arc<DirQueue>` directly lets external pushers call
//! `handle.queue.handle().push(id).await` without leaking the bare `Notify`.
//! Recorded as a divergence in `.lore/work/notes/commission-runner-service.md`.

use std::collections::HashSet;
use std::sync::Arc;

use thiserror::Error;
use tokio_util::sync::CancellationToken;
use tracing::{error, info};

use crate::backend::registry::RegistryError;
use crate::backend::Backend;
use crate::config::{ResolvedConfig, ResolvedIntentDir};
use crate::response::ResponseWriter;
use crate::runner::dispatch::{run_one, DispatchCtx};
use crate::runner::enqueue::DirQueue;
use crate::state::StateManager;

use super::Registry;

/// Process-wide handles the worker spawner needs to wire one dir into the
/// running service.
///
/// `shutdown` is the global cancellation token; each spawned worker holds a
/// `child_token()` so the orchestrator can also cancel a single dir without
/// affecting the rest (Phase 6).
///
/// No `Debug` derive: [`Registry`] does not implement `Debug` (it holds a
/// `BoxedFactory` closure), so `WorkerCtx` cannot either.
pub struct WorkerCtx {
    /// Shared state DB facade.
    pub state: Arc<StateManager>,
    /// Resolved configuration snapshot used at spawn time. The dispatch path
    /// re-reads this `Arc` per intent so a future hot-reload swap (Phase 7)
    /// is observed atomically.
    pub config: Arc<ResolvedConfig>,
    /// Frozen backend registry assembled at startup (REQ-BACKEND-12).
    pub registry: Arc<Registry>,
    /// Global shutdown token. Each worker derives a child token from this.
    pub shutdown: CancellationToken,
}

/// Handle to a running worker task.
///
/// Cloning the underlying `Arc<DirQueue>` (via [`DirQueue::handle`]) gives the
/// discovery side a push-only view; `queue` here is the worker's own end so
/// the orchestrator can also enqueue (e.g., recovery on startup before the
/// watcher hands events through Phase 5).
#[derive(Debug)]
pub struct WorkerHandle {
    /// Logical name of the directory this worker serves.
    pub dir_name: String,
    /// `JoinHandle` for `worker_loop`. Awaited by the shutdown coordinator
    /// (Phase 6) to verify drain completion.
    pub task: tokio::task::JoinHandle<()>,
    /// Worker-scoped cancellation token. A child of `WorkerCtx::shutdown`.
    /// Tripping this cancels just this worker; tripping the parent cancels
    /// every worker.
    pub cancel: CancellationToken,
    /// The dir's queue. The discovery side mints a [`crate::runner::DirQueueHandle`]
    /// via `queue.handle()`; the orchestrator also pushes here directly during
    /// recovery (Phase 5).
    pub queue: Arc<DirQueue>,
}

/// Errors raised by [`spawn_worker`].
///
/// Phase 4 distinguishes the three failure modes the orchestrator must
/// handle individually: an unknown selector (programmer error: validate-time
/// contract was bypassed), a factory failure (REQ-BACKEND-19; this dir is
/// failed-to-start but the rest of the service continues), and a filesystem
/// failure preparing the response dir.
#[derive(Debug, Error)]
pub enum WorkerSpawnError {
    /// The dir's `backend` selector is not registered. Surfaces as a
    /// programmer-error today: configuration validation in plan 4 already
    /// rejects unknown selectors, so reaching this in production means the
    /// registry was constructed differently than the validator's view.
    #[error("backend selector {0:?} is not registered")]
    BackendNotFound(String),

    /// Building a backend instance via the registry failed. Carries the full
    /// [`RegistryError`] so the orchestrator can attribute the cause
    /// (`ConfigInvalid` vs `FactoryFailed` per REQ-BACKEND-19).
    #[error("backend build failed: {0}")]
    BackendBuild(#[source] RegistryError),

    /// `create_dir_all(response_dir)` failed. The plan-4 validator already
    /// created the dir at config-load time; reaching this means it was
    /// removed between validation and worker spawn (or the orchestrator
    /// pre-mutated the path).
    #[error("response dir create failed: {0}")]
    ResponseDirCreate(#[source] std::io::Error),
}

/// Spawn a worker task for `dir`.
///
/// Steps:
/// 1. Look up the registry entry by `&dir.backend`. Capture `override_allowed`
///    so the dispatch path can gate per-intent frontmatter overrides without
///    re-reading the registry per intent.
/// 2. Build the backend instance via [`Registry::build`]. A failure is logged
///    against `runner.dir.failed_to_start` and surfaced as
///    [`WorkerSpawnError::BackendBuild`] so the orchestrator can mark this
///    dir failed-to-start while continuing with the rest (REQ-RUNNER-6).
/// 3. Ensure `dir.response_dir` exists. The plan-4 validator already created
///    it; the redundant `create_dir_all` here is the cheapest defense
///    against operators removing the directory between validate and spawn.
/// 4. Construct the [`DirQueue`], a child cancel token, and a per-dir
///    [`ResponseWriter`].
/// 5. `tokio::spawn(worker_loop(...))` and stash the `JoinHandle`.
///
/// # Errors
///
/// - [`WorkerSpawnError::BackendNotFound`] when `dir.backend` is not in the registry.
/// - [`WorkerSpawnError::BackendBuild`] when the registry's factory rejects the config.
/// - [`WorkerSpawnError::ResponseDirCreate`] when the response dir cannot be created.
pub fn spawn_worker(
    ctx: &WorkerCtx,
    dir: &ResolvedIntentDir,
) -> Result<WorkerHandle, WorkerSpawnError> {
    // Single error-event spelling so all three step failures emit the same
    // `runner.dir.failed_to_start` shape. The display value is whatever the
    // caller hands in (an &str literal or `%error`).
    let log_failed_to_start = |reason: &dyn std::fmt::Display| {
        error!(
            dir_name = %dir.name,
            backend = %dir.backend,
            error = %reason,
            "runner.dir.failed_to_start",
        );
    };

    // Step 1: registry lookup.
    let entry = match ctx.registry.lookup(&dir.backend) {
        Ok(entry) => entry,
        Err(RegistryError::UnknownSelector { .. }) => {
            log_failed_to_start(&"backend selector not registered");
            return Err(WorkerSpawnError::BackendNotFound(dir.backend.clone()));
        }
        Err(other) => {
            // `lookup` only returns `UnknownSelector` today, but the registry
            // error type is non-exhaustive in practice; surface the variant
            // verbatim for forensics.
            log_failed_to_start(&other);
            return Err(WorkerSpawnError::BackendBuild(other));
        }
    };
    let override_allowed: HashSet<String> = entry.override_allowed().iter().cloned().collect();

    // Step 2: build the backend instance.
    let backend: Box<dyn Backend + Send + Sync> = ctx
        .registry
        .build(&dir.backend, &dir.backend_config)
        .map_err(|e| {
            log_failed_to_start(&e);
            WorkerSpawnError::BackendBuild(e)
        })?;

    // Step 3: ensure response dir exists. Synchronous create_dir_all is fine
    // here because spawn_worker is not on the hot path.
    std::fs::create_dir_all(&dir.response_dir).map_err(|e| {
        error!(
            dir_name = %dir.name,
            backend = %dir.backend,
            response_dir = %dir.response_dir.display(),
            error = %e,
            "runner.dir.failed_to_start",
        );
        WorkerSpawnError::ResponseDirCreate(e)
    })?;

    // Step 4: queue, cancel token, response writer.
    let queue = Arc::new(DirQueue::new(dir.name.clone()));
    let cancel = ctx.shutdown.child_token();
    let response_writer = Arc::new(ResponseWriter::new(&dir.response_dir));

    // Step 5: spawn the loop. Move the materials the loop needs.
    let loop_state = LoopState {
        dir_name: dir.name.clone(),
        intent_dir: dir.intent_dir.clone(),
        response_dir: dir.response_dir.clone(),
        workspace_dir: dir.workspace_dir.clone(),
        backend,
        backend_name: dir.backend.clone(),
        backend_config: dir.backend_config.clone(),
        override_allowed,
        state: Arc::clone(&ctx.state),
        response_writer,
        config: Arc::clone(&ctx.config),
        cancel: cancel.clone(),
        queue: Arc::clone(&queue),
    };
    let task = tokio::spawn(worker_loop(loop_state));

    info!(
        dir_name = %dir.name,
        backend = %dir.backend,
        "runner.dir.start",
    );

    Ok(WorkerHandle {
        dir_name: dir.name.clone(),
        task,
        cancel,
        queue,
    })
}

/// Owned bundle moved into [`worker_loop`]. Mirrors the borrow shape of
/// [`DispatchCtx`] but holds the long-lived backend by value so the loop can
/// re-borrow it per dispatch.
struct LoopState {
    dir_name: String,
    intent_dir: std::path::PathBuf,
    response_dir: std::path::PathBuf,
    workspace_dir: std::path::PathBuf,
    backend: Box<dyn Backend + Send + Sync>,
    backend_name: String,
    backend_config: serde_json::Value,
    override_allowed: HashSet<String>,
    state: Arc<StateManager>,
    response_writer: Arc<ResponseWriter>,
    config: Arc<ResolvedConfig>,
    cancel: CancellationToken,
    queue: Arc<DirQueue>,
}

impl LoopState {
    /// Build a fresh `DispatchCtx` for one iteration of `worker_loop`.
    /// Borrows the long-lived backend and clones the per-dispatch handles.
    fn dispatch_ctx(&self) -> DispatchCtx<'_> {
        DispatchCtx {
            dir_name: self.dir_name.clone(),
            intent_dir: self.intent_dir.clone(),
            response_dir: self.response_dir.clone(),
            workspace_dir: self.workspace_dir.clone(),
            backend: &*self.backend,
            backend_name: self.backend_name.clone(),
            backend_config: self.backend_config.clone(),
            override_allowed: self.override_allowed.clone(),
            state: Arc::clone(&self.state),
            response_writer: Arc::clone(&self.response_writer),
            config: Arc::clone(&self.config),
            cancel: self.cancel.clone(),
        }
    }
}

/// The worker's main loop. Runs until the worker's cancel token trips.
///
/// `biased;` in the `select!` ensures cancel takes precedence on simultaneous
/// wake: if the queue has an id ready and shutdown is requested in the same
/// poll, we exit rather than dequeue another intent. REQ-RUNNER-1 (drain
/// in-flight) is satisfied by the dispatch path: `run_one` receives the same
/// cancel token via [`DispatchCtx::cancel`] and routes it through
/// `run_with_grace` so an active backend run observes the shutdown signal.
async fn worker_loop(s: LoopState) {
    loop {
        tokio::select! {
            biased;
            () = s.cancel.cancelled() => {
                info!(
                    dir_name = %s.dir_name,
                    reason = "shutdown",
                    "runner.dir.stop",
                );
                break;
            }
            intent_id = s.queue.pop() => {
                run_one(&s.dispatch_ctx(), intent_id).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::collections::HashSet;
    use std::num::NonZeroU32;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::Duration;

    use serde_json::{json, Value as JsonValue};
    use tempfile::TempDir;
    use tokio::time::timeout;

    use crate::backend::fake::{FakeBackend, FakeBackendScript, FakeOutcome};
    use crate::backend::registry::{BackendEntry, BoxedFactory, Registry};
    use crate::backend::{Backend, BackendError, BackendErrorCode, MessageRole, Turn};
    use crate::config::{LogFormat, LogLevel, ResolvedConfig, ResolvedGlobals, ResolvedIntentDir};
    use crate::response::{intent_content_hash, ResponseStatus};
    use crate::state::StateManager;

    /// Bundle of tempdirs and shared handles used by the worker tests.
    struct TestEnv {
        intent_tmp: TempDir,
        response_tmp: TempDir,
        _db_tmp: TempDir,
        state: Arc<StateManager>,
    }

    fn make_env() -> TestEnv {
        let intent_tmp = TempDir::new().expect("intent tempdir");
        let response_tmp = TempDir::new().expect("response tempdir");
        let db_tmp = TempDir::new().expect("db tempdir");
        let state =
            Arc::new(StateManager::open(&db_tmp.path().join("state.sqlite")).expect("open state"));
        TestEnv {
            intent_tmp,
            response_tmp,
            _db_tmp: db_tmp,
            state,
        }
    }

    fn make_config() -> Arc<ResolvedConfig> {
        Arc::new(ResolvedConfig {
            schema_version: 1,
            globals: ResolvedGlobals {
                state_db_path: PathBuf::from("/tmp/cr.db"),
                log_level: LogLevel::Info,
                log_format: LogFormat::Text,
                cancellation_deadline_secs: NonZeroU32::new(5).expect("non-zero"),
            },
            intent_dirs: Vec::new(),
            redacted_fields: HashSet::new(),
            warnings: Vec::new(),
        })
    }

    fn make_dir(env: &TestEnv, backend: &str) -> ResolvedIntentDir {
        ResolvedIntentDir {
            name: "alpha".to_string(),
            intent_dir: env.intent_tmp.path().to_path_buf(),
            response_dir: env.response_tmp.path().to_path_buf(),
            workspace_dir: env.intent_tmp.path().to_path_buf(),
            backend: backend.to_string(),
            backend_config: json!({}),
        }
    }

    /// Permissive schema (`{}`) accepts any config. Avoids tying tests to the
    /// `FakeBackend`'s "real" schema, which is irrelevant here.
    fn permissive_schema() -> JsonValue {
        json!({})
    }

    /// Build a registry with one entry whose factory returns a fresh
    /// `FakeBackend` constructed from `scripts`. Each spawned worker gets its
    /// own backend instance (the factory runs once per `Registry::build`).
    fn registry_with_fake(scripts: Vec<FakeBackendScript>) -> Arc<Registry> {
        let scripts = std::sync::Mutex::new(Some(scripts));
        let factory: BoxedFactory = Box::new(move |_cfg: &JsonValue| {
            // First call consumes the queued scripts; subsequent factory
            // calls (none expected in these tests) produce empty backends so
            // the assertion shape stays clear if a regression starts
            // double-spawning.
            let take = scripts
                .lock()
                .expect("scripts mutex")
                .take()
                .unwrap_or_default();
            Ok(Box::new(FakeBackend::new(take)) as Box<dyn Backend + Send + Sync>)
        });
        let entry = BackendEntry::new(factory, permissive_schema(), Vec::new())
            .expect("permissive schema compiles");
        let mut r = Registry::new();
        r.register("fake", entry).expect("register fake");
        Arc::new(r)
    }

    /// Drop a well-formed `.md` intent and observe it. Returns the `intent_id`.
    async fn drop_observed(env: &TestEnv, stem: &str, body: &str) -> u64 {
        let filename = format!("{stem}.md");
        let path = env.intent_tmp.path().join(&filename);
        let bytes = format!("---\nmodel: opus\n---\n{body}");
        tokio::fs::write(&path, &bytes).await.expect("write intent");
        let hash = intent_content_hash(bytes.as_bytes());
        env.state
            .observe("alpha", &filename, &hash)
            .await
            .expect("observe")
    }

    /// Block until `<stem>.response.md` exists or the timeout elapses.
    async fn wait_for_response(env: &TestEnv, stem: &str, max: Duration) -> bool {
        let path = env.response_tmp.path().join(format!("{stem}.response.md"));
        let deadline = tokio::time::Instant::now() + max;
        loop {
            if tokio::fs::metadata(&path).await.is_ok() {
                return true;
            }
            if tokio::time::Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    fn assistant_turn(text: &str) -> Turn {
        Turn::Message {
            role: MessageRole::Assistant,
            text: text.to_string(),
        }
    }

    fn read_status(env: &TestEnv, stem: &str) -> ResponseStatus {
        let path = env.response_tmp.path().join(format!("{stem}.response.md"));
        let fm = crate::response::parse_frontmatter(&path)
            .expect("parse")
            .expect("present");
        fm.status
    }

    // 1. Unknown selector → BackendNotFound; no task spawned.
    #[tokio::test]
    async fn spawn_worker_with_unknown_backend_returns_error() {
        let env = make_env();
        let registry = Arc::new(Registry::new()); // empty
        let ctx = WorkerCtx {
            state: Arc::clone(&env.state),
            config: make_config(),
            registry,
            shutdown: CancellationToken::new(),
        };
        let dir = make_dir(&env, "missing");

        let err = spawn_worker(&ctx, &dir).expect_err("unknown selector");
        match err {
            WorkerSpawnError::BackendNotFound(name) => assert_eq!(name, "missing"),
            other => panic!("expected BackendNotFound, got {other:?}"),
        }
    }

    // 2. Two intents pushed in order are processed in arrival order.
    #[tokio::test]
    async fn worker_processes_two_intents_in_arrival_order() {
        let env = make_env();
        let registry = registry_with_fake(vec![
            FakeBackendScript {
                turns: vec![assistant_turn("first")],
                outcome: FakeOutcome::Success { token_usage: None },
            },
            FakeBackendScript {
                turns: vec![assistant_turn("second")],
                outcome: FakeOutcome::Success { token_usage: None },
            },
        ]);
        let shutdown = CancellationToken::new();
        let ctx = WorkerCtx {
            state: Arc::clone(&env.state),
            config: make_config(),
            registry,
            shutdown: shutdown.clone(),
        };
        let dir = make_dir(&env, "fake");

        let handle = spawn_worker(&ctx, &dir).expect("spawn");

        let id_a = drop_observed(&env, "a", "alpha body").await;
        let id_b = drop_observed(&env, "b", "beta body").await;
        handle.queue.push(id_a).await;
        handle.queue.push(id_b).await;

        assert!(
            wait_for_response(&env, "a", Duration::from_secs(2)).await,
            "a.response.md never appeared",
        );
        assert!(
            wait_for_response(&env, "b", Duration::from_secs(2)).await,
            "b.response.md never appeared",
        );
        assert_eq!(read_status(&env, "a"), ResponseStatus::Succeeded);
        assert_eq!(read_status(&env, "b"), ResponseStatus::Succeeded);

        // Clean shutdown so the spawned task does not leak past the test.
        shutdown.cancel();
        let _ = timeout(Duration::from_secs(1), handle.task)
            .await
            .expect("worker exits within timeout");
    }

    // 3. Idle worker exits cleanly when cancel trips.
    #[tokio::test]
    async fn worker_idle_then_cancel_exits_clean() {
        let env = make_env();
        let registry = registry_with_fake(vec![]);
        let shutdown = CancellationToken::new();
        let ctx = WorkerCtx {
            state: Arc::clone(&env.state),
            config: make_config(),
            registry,
            shutdown: shutdown.clone(),
        };
        let dir = make_dir(&env, "fake");

        let handle = spawn_worker(&ctx, &dir).expect("spawn");
        // Give the loop a tick to enter `select!`.
        tokio::time::sleep(Duration::from_millis(20)).await;
        shutdown.cancel();

        let join = timeout(Duration::from_secs(1), handle.task)
            .await
            .expect("worker exits within 1s");
        join.expect("worker task joined cleanly");
    }

    // 4. After a dispatch failure, the worker continues with the next intent
    //    (REQ-RUNNER-15).
    #[tokio::test]
    async fn worker_continues_after_dispatch_failure() {
        let env = make_env();
        let registry = registry_with_fake(vec![
            FakeBackendScript {
                turns: vec![],
                outcome: FakeOutcome::Failure {
                    code: BackendErrorCode::Transport,
                    message: "first run boom".into(),
                },
            },
            FakeBackendScript {
                turns: vec![assistant_turn("second-ok")],
                outcome: FakeOutcome::Success { token_usage: None },
            },
        ]);
        let shutdown = CancellationToken::new();
        let ctx = WorkerCtx {
            state: Arc::clone(&env.state),
            config: make_config(),
            registry,
            shutdown: shutdown.clone(),
        };
        let dir = make_dir(&env, "fake");

        let handle = spawn_worker(&ctx, &dir).expect("spawn");

        let id_a = drop_observed(&env, "fail", "first").await;
        let id_b = drop_observed(&env, "ok", "second").await;
        handle.queue.push(id_a).await;
        handle.queue.push(id_b).await;

        assert!(
            wait_for_response(&env, "fail", Duration::from_secs(2)).await,
            "fail.response.md never appeared",
        );
        assert!(
            wait_for_response(&env, "ok", Duration::from_secs(2)).await,
            "ok.response.md never appeared (worker did not continue past failure)",
        );
        assert_eq!(read_status(&env, "fail"), ResponseStatus::Failed);
        assert_eq!(read_status(&env, "ok"), ResponseStatus::Succeeded);

        shutdown.cancel();
        let _ = timeout(Duration::from_secs(1), handle.task)
            .await
            .expect("worker exits within timeout");
    }

    // 5. In-flight dispatch drains on cancel: the row reaches a terminal
    //    state and is no longer in_progress (REQ-RUNNER-1).
    //
    // Best-effort: relies on FakeBackend's `Cancellable` outcome resolving
    // promptly on cancel. The worker's cancel token is wired into the
    // dispatch path, and the dispatch's own `run_with_grace` is what brings
    // an in-flight backend down. If this test ever flakes on slow CI, mark
    // with TODO(phase-9) and rely on the integration suite instead.
    #[tokio::test]
    async fn worker_drains_in_flight_dispatch_on_cancel() {
        let env = make_env();
        let registry = registry_with_fake(vec![FakeBackendScript {
            turns: vec![],
            outcome: FakeOutcome::Cancellable,
        }]);
        let shutdown = CancellationToken::new();
        let ctx = WorkerCtx {
            state: Arc::clone(&env.state),
            config: make_config(),
            registry,
            shutdown: shutdown.clone(),
        };
        let dir = make_dir(&env, "fake");

        let handle = spawn_worker(&ctx, &dir).expect("spawn");

        let id = drop_observed(&env, "hold", "in-flight").await;
        handle.queue.push(id).await;

        // Wait until the row is in_progress, with a bounded poll budget so a
        // never-started dispatch fails the assertion rather than hanging.
        let became_in_progress = {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            loop {
                let row = env.state.show(id).await.expect("show").expect("row");
                if row.state.as_deref() == Some("in_progress") {
                    break true;
                }
                if tokio::time::Instant::now() >= deadline {
                    break false;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        assert!(became_in_progress, "dispatch never reached in_progress");

        // Trip the global shutdown. The dispatch path's run_with_grace
        // observes the same token via the worker's child cancel and drives
        // the backend's Cancellable outcome to resolution.
        shutdown.cancel();

        // Worker must exit within the cancellation grace window (config
        // sets cancellation_deadline_secs=5; the FakeBackend resolves
        // immediately on cancel, so the actual time is small).
        let join = timeout(Duration::from_secs(5), handle.task)
            .await
            .expect("worker exits within deadline");
        join.expect("worker task joined cleanly");

        // After drain, the state row must be terminal (one way or another).
        let row = env.state.show(id).await.expect("show").expect("row");
        assert!(
            !matches!(row.state.as_deref(), Some("in_progress" | "pending")),
            "row should not be non-terminal after drain; got {:?}",
            row.state,
        );
    }

    // 6. Compile-time guard: the worker uses `BackendError`'s public
    //    constructor; this anchors it so a future API rename surfaces here
    //    rather than in a hard-to-trace integration failure.
    #[test]
    fn backend_error_construction_compiles() {
        let _ = BackendError::new(BackendErrorCode::Internal, "anchor", 0, false);
    }

    // ---------- Test-only backend that records start/end timestamps ----------
    //
    // Used by `worker_serial_within_dir_no_overlap` to prove the worker does
    // not parallel-dispatch within a single dir. `tokio::spawn`-based
    // regressions would let two `run` calls overlap in time, which the
    // adjacent-pair `end <= next_start` assertion would catch.

    /// Start/end pair for a single `run` invocation. `Instant` is monotonic
    /// (`chrono::Utc::now()` is wall-clock and can go backwards), so adjacent
    /// `end <= start` checks remain valid even under clock skew.
    type RunWindow = (std::time::Instant, std::time::Instant);

    struct TimestampedBackend {
        log: Arc<std::sync::Mutex<Vec<RunWindow>>>,
        sleep: Duration,
    }

    #[async_trait::async_trait]
    impl Backend for TimestampedBackend {
        async fn run(
            &self,
            _intent: &crate::backend::ResolvedIntent,
            _cancel: CancellationToken,
            _sink: crate::backend::TurnSink,
        ) -> Result<crate::backend::RunSummary, BackendError> {
            let start = std::time::Instant::now();
            tokio::time::sleep(self.sleep).await;
            let end = std::time::Instant::now();
            self.log.lock().expect("log mutex").push((start, end));
            Ok(crate::backend::RunSummary::new(None, 50))
        }
    }

    /// Build a registry whose single backend is a `TimestampedBackend`.
    fn registry_with_timestamped(
        log: Arc<std::sync::Mutex<Vec<RunWindow>>>,
        sleep: Duration,
    ) -> Arc<Registry> {
        let factory: BoxedFactory = Box::new(move |_cfg: &JsonValue| {
            Ok(Box::new(TimestampedBackend {
                log: Arc::clone(&log),
                sleep,
            }) as Box<dyn Backend + Send + Sync>)
        });
        let entry = BackendEntry::new(factory, permissive_schema(), Vec::new())
            .expect("permissive schema compiles");
        let mut r = Registry::new();
        r.register("timestamped", entry).expect("register");
        Arc::new(r)
    }

    // 7. (REQ-RUNNER-19) Within a dir, runs do not overlap in time.
    //
    // Three intents queued on a single worker. Each backend run sleeps 50ms
    // and stamps wall-clock start/end. After all three log entries appear,
    // sort by start time and assert `log[i].end <= log[i+1].start` for each
    // adjacent pair. A regression that swapped the loop's
    // `run_one(...).await` for `tokio::spawn(run_one(...))` would let two
    // sleeps overlap and break the assertion.
    #[tokio::test]
    async fn worker_serial_within_dir_no_overlap() {
        let env = make_env();
        let log: Arc<std::sync::Mutex<Vec<RunWindow>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let registry = registry_with_timestamped(Arc::clone(&log), Duration::from_millis(50));
        let shutdown = CancellationToken::new();
        let ctx = WorkerCtx {
            state: Arc::clone(&env.state),
            config: make_config(),
            registry,
            shutdown: shutdown.clone(),
        };
        let dir = ResolvedIntentDir {
            name: "alpha".to_string(),
            intent_dir: env.intent_tmp.path().to_path_buf(),
            response_dir: env.response_tmp.path().to_path_buf(),
            workspace_dir: env.intent_tmp.path().to_path_buf(),
            backend: "timestamped".to_string(),
            backend_config: json!({}),
        };

        let handle = spawn_worker(&ctx, &dir).expect("spawn");

        let id_a = drop_observed(&env, "a", "alpha body").await;
        let id_b = drop_observed(&env, "b", "beta body").await;
        let id_c = drop_observed(&env, "c", "gamma body").await;
        handle.queue.push(id_a).await;
        handle.queue.push(id_b).await;
        handle.queue.push(id_c).await;

        // Wait until three runs have been recorded.
        let collected = timeout(Duration::from_secs(5), async {
            loop {
                if log.lock().expect("log mutex").len() >= 3 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        assert!(
            collected.is_ok(),
            "fewer than 3 runs recorded within timeout",
        );

        // Snapshot, sort by start time, assert no overlap.
        let mut windows = log.lock().expect("log mutex").clone();
        windows.sort_by_key(|(start, _)| *start);
        for pair in windows.windows(2) {
            let (_, prev_end) = pair[0];
            let (next_start, _) = pair[1];
            assert!(
                prev_end <= next_start,
                "runs overlap: prev_end={prev_end:?} > next_start={next_start:?}",
            );
        }

        shutdown.cancel();
        let _ = timeout(Duration::from_secs(1), handle.task)
            .await
            .expect("worker exits within timeout");
    }

    // 8. (REQ-BACKEND-19) `spawn_worker` surfaces `BackendBuild` when the
    //    factory returns a `BackendError`. Exercises the previously-uncovered
    //    error arm at the second match-step in `spawn_worker`.
    #[tokio::test]
    async fn spawn_worker_backend_factory_error_returns_backend_build() {
        let env = make_env();
        let factory: BoxedFactory = Box::new(|_cfg: &JsonValue| {
            Err(BackendError::new(
                BackendErrorCode::Auth,
                "synthetic factory failure",
                0,
                false,
            ))
        });
        let entry = BackendEntry::new(factory, permissive_schema(), Vec::new())
            .expect("permissive schema compiles");
        let mut r = Registry::new();
        r.register("always-fails", entry)
            .expect("register always-fails");
        let registry = Arc::new(r);

        let ctx = WorkerCtx {
            state: Arc::clone(&env.state),
            config: make_config(),
            registry,
            shutdown: CancellationToken::new(),
        };
        let dir = make_dir(&env, "always-fails");

        let err = spawn_worker(&ctx, &dir).expect_err("factory failure should surface");
        match err {
            WorkerSpawnError::BackendBuild(inner) => {
                // Confirm the registry-attributed wrapper is preserved.
                match inner {
                    RegistryError::FactoryFailed { selector, source } => {
                        assert_eq!(selector, "always-fails");
                        assert_eq!(source.code, BackendErrorCode::Auth);
                        assert_eq!(source.message, "synthetic factory failure");
                    }
                    other => panic!("expected FactoryFailed, got {other:?}"),
                }
            }
            other => panic!("expected BackendBuild, got {other:?}"),
        }
    }

    // 9. `spawn_worker` returns `ResponseDirCreate` when the response dir's
    //    parent is a regular file (so `create_dir_all` cannot succeed).
    #[tokio::test]
    async fn spawn_worker_response_dir_create_failure() {
        let env = make_env();
        let registry = registry_with_fake(vec![]);
        let ctx = WorkerCtx {
            state: Arc::clone(&env.state),
            config: make_config(),
            registry,
            shutdown: CancellationToken::new(),
        };

        // Create a regular file, then point response_dir at <file>/subdir.
        // create_dir_all must fail with NotADirectory or similar because a
        // directory cannot be created underneath a regular file.
        let blocker_dir = TempDir::new().expect("blocker tempdir");
        let blocker = blocker_dir.path().join("blocker.txt");
        tokio::fs::write(&blocker, b"i am not a directory")
            .await
            .expect("write blocker");
        let bad_response_dir = blocker.join("subdir");

        let dir = ResolvedIntentDir {
            name: "alpha".to_string(),
            intent_dir: env.intent_tmp.path().to_path_buf(),
            response_dir: bad_response_dir,
            workspace_dir: env.intent_tmp.path().to_path_buf(),
            backend: "fake".to_string(),
            backend_config: json!({}),
        };

        let err = spawn_worker(&ctx, &dir).expect_err("create_dir_all should fail");
        match err {
            WorkerSpawnError::ResponseDirCreate(_) => {}
            other => panic!("expected ResponseDirCreate, got {other:?}"),
        }
    }

    // 10. Per-handle cancel does not affect siblings sharing the same
    //     `WorkerCtx::shutdown`. Cancels worker A directly; confirms worker B
    //     still processes a freshly-pushed intent within a bounded timeout.
    #[tokio::test]
    async fn worker_per_handle_cancel_does_not_affect_siblings() {
        // Distinct names per worker; clippy flags `intent_a_tmp` /
        // `intent_b_tmp` as too-similar, so use full words.
        let alpha_intent_tmp = TempDir::new().expect("alpha intent tempdir");
        let alpha_response_tmp = TempDir::new().expect("alpha response tempdir");
        let beta_intent_tmp = TempDir::new().expect("beta intent tempdir");
        let beta_response_tmp = TempDir::new().expect("beta response tempdir");
        let db_tmp = TempDir::new().expect("db tempdir");
        let state =
            Arc::new(StateManager::open(&db_tmp.path().join("state.sqlite")).expect("open state"));

        // Two distinct registries so each worker has its own backend instance.
        // (Registry::build runs the factory once per call; reusing one factory
        // for two workers is fine, but two registries makes the assertion
        // shape clear.)
        let registry_a = registry_with_fake(vec![]);
        let registry_b = registry_with_fake(vec![FakeBackendScript {
            turns: vec![assistant_turn("b-ok")],
            outcome: FakeOutcome::Success { token_usage: None },
        }]);
        let shutdown = CancellationToken::new();
        let ctx_a = WorkerCtx {
            state: Arc::clone(&state),
            config: make_config(),
            registry: registry_a,
            shutdown: shutdown.clone(),
        };
        let ctx_b = WorkerCtx {
            state: Arc::clone(&state),
            config: make_config(),
            registry: registry_b,
            shutdown: shutdown.clone(),
        };
        let dir_a = ResolvedIntentDir {
            name: "alpha".to_string(),
            intent_dir: alpha_intent_tmp.path().to_path_buf(),
            response_dir: alpha_response_tmp.path().to_path_buf(),
            workspace_dir: alpha_intent_tmp.path().to_path_buf(),
            backend: "fake".to_string(),
            backend_config: json!({}),
        };
        let dir_b = ResolvedIntentDir {
            name: "beta".to_string(),
            intent_dir: beta_intent_tmp.path().to_path_buf(),
            response_dir: beta_response_tmp.path().to_path_buf(),
            workspace_dir: beta_intent_tmp.path().to_path_buf(),
            backend: "fake".to_string(),
            backend_config: json!({}),
        };

        let handle_a = spawn_worker(&ctx_a, &dir_a).expect("spawn a");
        let handle_b = spawn_worker(&ctx_b, &dir_b).expect("spawn b");

        // Trip A's per-handle cancel. Should NOT affect B.
        handle_a.cancel.cancel();
        let _ = timeout(Duration::from_secs(1), handle_a.task)
            .await
            .expect("worker a exits within timeout");

        assert!(
            !handle_b.task.is_finished(),
            "worker b must remain running after per-handle cancel of a",
        );

        // Push an intent through worker B and confirm it is processed.
        // Use a custom env-like setup for B to leverage the helpers.
        let env_b = TestEnv {
            intent_tmp: beta_intent_tmp,
            response_tmp: beta_response_tmp,
            _db_tmp: db_tmp,
            state: Arc::clone(&state),
        };
        // Keep alpha's tempdirs alive past worker A's exit so its files remain
        // valid for any cleanup in the spawned task.
        let _alpha_keepalive = (alpha_intent_tmp, alpha_response_tmp);
        let filename = "live.md";
        let body = "still alive";
        let bytes = format!("---\nmodel: opus\n---\n{body}");
        tokio::fs::write(env_b.intent_tmp.path().join(filename), &bytes)
            .await
            .expect("write intent b");
        let hash = intent_content_hash(bytes.as_bytes());
        let id = state
            .observe("beta", filename, &hash)
            .await
            .expect("observe");
        handle_b.queue.push(id).await;

        let path = env_b.response_tmp.path().join("live.response.md");
        let landed = timeout(Duration::from_secs(2), async {
            loop {
                if tokio::fs::metadata(&path).await.is_ok() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        assert!(
            landed.is_ok(),
            "worker b never processed the live intent after sibling cancel",
        );

        // Clean up worker B.
        shutdown.cancel();
        let _ = timeout(Duration::from_secs(1), handle_b.task)
            .await
            .expect("worker b exits within timeout");
    }

    // 11. `spawn_worker` creates a missing response_dir (not just tolerates an
    //     existing one). The plan-4 validator already creates the dir; this
    //     pins the redundant `create_dir_all` defense in `spawn_worker` so a
    //     refactor that drops it surfaces here.
    #[tokio::test]
    async fn spawn_worker_creates_missing_response_dir() {
        let env = make_env();
        let registry = registry_with_fake(vec![]);
        let shutdown = CancellationToken::new();
        let ctx = WorkerCtx {
            state: Arc::clone(&env.state),
            config: make_config(),
            registry,
            shutdown: shutdown.clone(),
        };

        // Point response_dir at a not-yet-existing nested subpath.
        let response_root = TempDir::new().expect("response root tempdir");
        let nested = response_root.path().join("nonexistent").join("nested");
        assert!(
            tokio::fs::metadata(&nested).await.is_err(),
            "precondition: nested path must not exist yet",
        );

        let dir = ResolvedIntentDir {
            name: "alpha".to_string(),
            intent_dir: env.intent_tmp.path().to_path_buf(),
            response_dir: nested.clone(),
            workspace_dir: env.intent_tmp.path().to_path_buf(),
            backend: "fake".to_string(),
            backend_config: json!({}),
        };

        let handle = spawn_worker(&ctx, &dir).expect("spawn");

        // After spawn, the path must exist and be a directory.
        let meta = tokio::fs::metadata(&nested)
            .await
            .expect("nested response dir created");
        assert!(meta.is_dir(), "response_dir is not a directory");

        shutdown.cancel();
        let _ = timeout(Duration::from_secs(1), handle.task)
            .await
            .expect("worker exits within timeout");
    }
}
