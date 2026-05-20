//! Discovery and arrival-ordered enqueue for per-dir workers.
//!
//! Implements plan step 4 of the commission-runner-service plan
//! (REQ-RUNNER-7 arrival order, REQ-RUNNER-11 skip terminal,
//! REQ-RUNNER-12b file-presence check, REQ-RUNNER-19 per-dir queue).
//!
//! The watcher (step 3) feeds [`DirEvent`](super::watch::DirEvent)s into the
//! runner; this module turns those events into [`StateManager`](crate::state::StateManager)
//! observations and per-dir queue pushes. The worker (step 5, Phase 4) pops
//! intent ids off the queue and calls into the backend.
//!
//! Implementation note on "is the row terminal?":
//!
//! The state crate exposes `StateManager::show(intent_id)` which returns a
//! [`crate::state::cli::ShowRow`] whose `state` field carries the wire
//! spelling of the `state.state` column. The CLI surface is the cheapest
//! existing accessor for a single row's current state without scanning. A
//! dedicated typed accessor (`current_state`) would be marginally cleaner,
//! but introducing it for this one call site would duplicate the CLI's
//! decoder. Revisit if the CLI grows additional rendering responsibilities
//! that the runner shouldn't pay for.
//!
//! Periodic-tick sweep scope: `StateManager::sweep_pending_with_missing_files`
//! sweeps ALL `pending` rows, not just rows in the calling dir. The closure
//! we pass returns `true` for "file is present" only when the row's
//! `dir_name` matches the tick's dir AND the corresponding file exists. For
//! rows in OTHER dirs, the closure returns `true` (treats them as present)
//! so this tick does not transition them; their own dir's tick will sweep
//! them. The result is that orphan-pending detection happens once per
//! `scan_interval` per dir, not once per scan-interval globally — which
//! costs a SELECT per dir per tick but is still well under any meaningful
//! load. Documented here so the next reader understands the trade-off.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use thiserror::Error;
use tokio::sync::{Mutex, Notify};

use crate::backend::BackendErrorCode;
use crate::config::ResolvedConfig;
use crate::response;
use crate::runner::recovery::{lookup_dir, write_orphan_pending_failure_response};
use crate::state::{IntentRow, StateError, StateManager};

/// Per-dir FIFO queue of intent ids waiting for dispatch.
///
/// Owned by the worker (Phase 4) which pops ids in arrival order. Pushers
/// hold a [`DirQueueHandle`] cloned via [`DirQueue::handle`].
#[derive(Debug)]
pub struct DirQueue {
    /// Logical name of the directory this queue serves.
    pub dir_name: String,
    /// Underlying FIFO of intent ids. Wrapped in a `tokio::sync::Mutex` so
    /// `pop` can hold the lock across the [`Notify`] await without blocking
    /// the executor.
    inner: Arc<Mutex<VecDeque<u64>>>,
    /// Notification used to wake `pop` when a new id arrives.
    signal: Arc<Notify>,
}

/// Cheap-clone push side of a [`DirQueue`].
///
/// The enqueue task holds one of these per dir; the [`DirQueue`] itself stays
/// with the worker. Push-only on purpose so the discovery side cannot
/// accidentally consume from the queue.
#[derive(Debug, Clone)]
pub struct DirQueueHandle {
    inner: Arc<Mutex<VecDeque<u64>>>,
    signal: Arc<Notify>,
}

impl DirQueue {
    /// Create a new empty queue for `dir_name`.
    #[must_use]
    pub fn new(dir_name: String) -> Self {
        Self {
            dir_name,
            inner: Arc::new(Mutex::new(VecDeque::new())),
            signal: Arc::new(Notify::new()),
        }
    }

    /// Append `intent_id` to the queue and wake one waiter.
    ///
    /// Pushing the same id twice is allowed; the worker handles the
    /// duplicate by failing `begin_dispatch` on the second pop (the row is
    /// already `in_progress` or terminal). Documented here so callers don't
    /// add a dedup pass that would mask races.
    pub async fn push(&self, intent_id: u64) {
        self.inner.lock().await.push_back(intent_id);
        self.signal.notify_one();
    }

    /// Block until at least one id is available, then return it.
    ///
    /// The order is load-bearing: we pre-register the [`Notify`] future and
    /// call `.enable()` BEFORE inspecting the queue. A push between the queue
    /// check and the await would otherwise notify a not-yet-registered
    /// waiter, the permit would be discarded, and this loop would block
    /// forever despite the queue being non-empty. REQ-RUNNER-19 worker
    /// correctness depends on no dropped wakeups; see the Tokio `Notify`
    /// docs ("Avoiding the lost wake-up problem").
    pub async fn pop(&self) -> u64 {
        loop {
            let notified = self.signal.notified();
            tokio::pin!(notified);
            // Register interest in the next notify *before* checking the
            // queue, so a push that fires after the check still leaves a
            // permit on this future.
            notified.as_mut().enable();
            // Bind the popped value to a name so the `MutexGuard` returned by
            // `lock().await` is dropped before the `if let` scrutinee is
            // examined. Avoids `clippy::significant_drop_in_scrutinee` while
            // keeping the lock window as short as possible.
            let popped = self.inner.lock().await.pop_front();
            if let Some(id) = popped {
                return id;
            }
            notified.await;
        }
    }

    /// Mint a [`DirQueueHandle`] for the discovery side.
    #[must_use]
    pub fn handle(&self) -> DirQueueHandle {
        DirQueueHandle {
            inner: Arc::clone(&self.inner),
            signal: Arc::clone(&self.signal),
        }
    }
}

impl DirQueueHandle {
    /// Append `intent_id` to the queue and wake one waiter.
    pub async fn push(&self, intent_id: u64) {
        self.inner.lock().await.push_back(intent_id);
        self.signal.notify_one();
    }
}

/// Shared context the discovery handlers need to do their work.
///
/// `config` is carried so the periodic tick's orphan-pending sweep can build
/// a recovery-shaped failure response and so per-dir lookups
/// (`intent_dir`, `response_dir`, `backend`) resolve through one source of
/// truth. Phase 6's main loop owns the Arc and hands it down here; the
/// dispatch layer also reads through this snapshot (REQ-CONFIG-22). Carrying
/// it as `Arc` lets a hot-reload swap propagate through both call sites by
/// replacing the Arc target.
///
/// `queues` is the only per-dir map kept on this struct: queue handles are
/// owned by the per-dir workers and not derivable from the config.
#[derive(Debug, Clone)]
pub struct EnqueueCtx {
    /// State DB facade. Shared across all dirs.
    pub state: Arc<StateManager>,
    /// Map from logical `dir_name` to that dir's push handle. Constructed
    /// when each worker is spawned (Phase 6); not derivable from the config.
    pub queues: HashMap<String, DirQueueHandle>,
    /// Resolved config snapshot. Used for per-dir lookups (`intent_dir`,
    /// `response_dir`, `backend`) AND for redaction of frontmatter fields
    /// derived from interpolated values.
    pub config: Arc<ResolvedConfig>,
}

/// Errors surfaced by [`handle_intent_created`] and [`handle_periodic_tick`].
#[derive(Debug, Error)]
pub enum EnqueueError {
    /// Filesystem error reading the intent file or directory.
    #[error("I/O error reading intent: {0}")]
    Io(#[from] std::io::Error),
    /// Underlying state-DB failure during observe / show / sweep.
    #[error("state error: {0}")]
    State(#[from] StateError),
    /// The event referenced a `dir_name` not present in
    /// [`EnqueueCtx::queues`] or [`EnqueueCtx::config`]. Indicates a runner
    /// setup bug rather than an external condition.
    #[error("unknown dir_name '{0}' (not configured)")]
    UnknownDir(String),
}

/// Handle a single `IntentCreated` event.
///
/// Steps:
/// 1. Resolve the dir's intent path; build the file path.
/// 2. Read bytes (`tokio::fs::read`). `NotFound` is logged at debug and
///    treated as success — the file disappeared between event and read.
/// 3. Compute the SHA-256 content hash.
/// 4. `state.observe(...)` for an idempotent natural-key insert.
/// 5. `state.show(intent_id)` to read the current `state` value. Skip if
///    terminal (REQ-RUNNER-11).
/// 6. Push `intent_id` onto the dir's queue.
///
/// # Errors
///
/// - [`EnqueueError::Io`] on a non-`NotFound` filesystem failure.
/// - [`EnqueueError::State`] from `observe` or `show`.
/// - [`EnqueueError::UnknownDir`] if `dir_name` is not registered.
pub async fn handle_intent_created(
    ctx: &EnqueueCtx,
    dir_name: &str,
    filename: &str,
) -> Result<(), EnqueueError> {
    let dir = lookup_dir(&ctx.config, dir_name)
        .ok_or_else(|| EnqueueError::UnknownDir(dir_name.to_string()))?;
    let queue = ctx
        .queues
        .get(dir_name)
        .ok_or_else(|| EnqueueError::UnknownDir(dir_name.to_string()))?;

    let path = dir.intent_dir.join(filename);
    let bytes = match tokio::fs::read(&path).await {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            tracing::debug!(
                dir_name = %dir_name,
                filename,
                "intent file gone between event and read; skipping"
            );
            return Ok(());
        }
        Err(e) => return Err(EnqueueError::Io(e)),
    };

    let hash = response::intent_content_hash(&bytes);
    let intent_id = ctx.state.observe(dir_name, filename, &hash).await?;

    let row = ctx.state.show(intent_id).await?;
    let Some(row) = row else {
        // `observe` just inserted or confirmed this id; show returning None
        // means the intents row was deleted between the two calls. That
        // shouldn't happen under normal operation; log and bail without
        // enqueueing.
        tracing::warn!(
            intent_id,
            dir_name = %dir_name,
            filename,
            "show returned None immediately after observe; skipping enqueue"
        );
        return Ok(());
    };

    if is_terminal(row.state.as_deref()) {
        tracing::debug!(
            intent_id,
            dir_name = %dir_name,
            filename,
            state = ?row.state,
            "row is terminal; skipping enqueue (REQ-RUNNER-11)"
        );
        return Ok(());
    }

    queue.push(intent_id).await;
    tracing::debug!(
        dir_name = %dir_name,
        intent_id,
        filename,
        "runner.intent.enqueue",
    );
    Ok(())
}

/// Handle a periodic-tick event for a single dir.
///
/// Steps:
/// 1. List the dir, filter to `.md` non-dotfiles.
/// 2. Call [`handle_intent_created`] per entry. Idempotent.
/// 3. Run a missing-file sweep on `pending` rows in this dir.
///
/// The sweep transitions matching rows to `failed`. Phase 5 is responsible
/// for materialising the corresponding response file; this function logs the
/// transition with a `TODO(phase-5)` marker so the operator sees the row
/// drift while the writer is still being assembled.
///
/// # Errors
///
/// Same as [`handle_intent_created`], plus state errors from the sweep.
pub async fn handle_periodic_tick(ctx: &EnqueueCtx, dir_name: &str) -> Result<(), EnqueueError> {
    let intent_dir = lookup_dir(&ctx.config, dir_name)
        .ok_or_else(|| EnqueueError::UnknownDir(dir_name.to_string()))?
        .intent_dir
        .clone();

    // Read the directory entries up front. tokio::fs::read_dir avoids
    // blocking the runtime for large dirs.
    let mut read_dir = match tokio::fs::read_dir(&intent_dir).await {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            tracing::warn!(
                dir_name = %dir_name,
                path = %intent_dir.display(),
                "intent dir is gone at periodic tick; skipping scan"
            );
            return Ok(());
        }
        Err(e) => return Err(EnqueueError::Io(e)),
    };

    let mut filenames = Vec::new();
    while let Some(entry) = read_dir.next_entry().await? {
        let path = entry.path();
        let Some(filename) = path.file_name().and_then(|n| n.to_str()).map(str::to_owned) else {
            continue;
        };
        if filename.starts_with('.') {
            continue;
        }
        if path.extension().and_then(|e| e.to_str()) != Some("md") {
            continue;
        }
        // Only count regular files; directories ending in `.md` are silly
        // but possible.
        let metadata = match entry.metadata().await {
            Ok(md) => md,
            Err(e) => {
                tracing::warn!(
                    dir_name = %dir_name,
                    filename,
                    error = %e,
                    "metadata() failed during scan; skipping entry"
                );
                continue;
            }
        };
        if !metadata.is_file() {
            continue;
        }
        filenames.push(filename);
    }

    for filename in &filenames {
        handle_intent_created(ctx, dir_name, filename).await?;
    }

    // Sweep pending rows whose files are missing. Closure returns `true` =
    // "file present, leave alone"; `false` = "missing, transition to failed".
    // Rows in dirs OTHER than `dir_name` are left alone (return true) — see
    // module-level note on per-dir scoping.
    let dir_name_owned = dir_name.to_string();
    let intent_dir_for_check = intent_dir.clone();
    let swept = ctx
        .state
        .sweep_pending_with_missing_files(
            BackendErrorCode::Internal.into(),
            "intent file no longer present",
            move |row: &IntentRow| -> bool {
                if row.dir_name != dir_name_owned {
                    // Out-of-scope row; treat as present so this tick does
                    // not touch it.
                    return true;
                }
                let path = intent_dir_for_check.join(&row.filename);
                path.exists()
            },
        )
        .await?;

    write_orphan_pending_responses(ctx, dir_name, &intent_dir, &swept).await;

    Ok(())
}

/// Write a failure response for each orphan-pending row swept by
/// `handle_periodic_tick`. Both this path and the startup recovery sweep
/// route through [`write_orphan_pending_failure_response`] so the on-disk
/// shape is identical regardless of which entry point detected the orphan.
///
/// The dir lookup is hoisted out of the per-row loop. If the config no longer
/// carries `dir_name`, that is an internal invariant violation — the
/// periodic-tick was started for this dir, so its config entry must exist
/// at the time the tick runs. We log a single `error!` event
/// (`runner.recovery.dir_lookup_failed`) and skip ALL rows for this tick
/// rather than emitting one warn per row.
///
/// Per-row failures are logged and do not propagate; the state row is
/// already `failed`, so a missed response file is not data loss but a gap
/// the next startup's stale-terminal pass will surface.
async fn write_orphan_pending_responses(
    ctx: &EnqueueCtx,
    dir_name: &str,
    intent_dir: &std::path::Path,
    swept: &[IntentRow],
) {
    let Some(dir) = lookup_dir(&ctx.config, dir_name) else {
        // Internal invariant violation: handle_periodic_tick already resolved
        // `dir_name` against the config to compute `intent_dir`, so the
        // lookup MUST succeed here. If we lose the entry between those two
        // points, hot-reload races may have removed the dir; that needs
        // operator attention, not a per-row warn flood.
        tracing::error!(
            dir_name = %dir_name,
            row_count = swept.len(),
            // no config entry for dir_name during orphan-pending response
            // write; skipping all rows for this tick.
            "runner.recovery.dir_lookup_failed",
        );
        return;
    };

    for row in swept {
        let intent_path = intent_dir.join(&row.filename);
        if let Err(e) = write_orphan_pending_failure_response(
            &dir.response_dir,
            ctx.config.as_ref(),
            row,
            &intent_path,
            &dir.backend,
        )
        .await
        {
            tracing::warn!(
                intent_id = row.intent_id,
                dir_name = %row.dir_name,
                filename = %row.filename,
                error = %e,
                "failed to write orphan-pending response; state row already failed",
            );
        }
    }
}

/// True iff `state` (the wire spelling stored in `state.state`) is a terminal
/// value the runner must skip per REQ-RUNNER-11.
///
/// `None` is non-terminal: a `None` value means the operator cleared the row
/// (post `state clear`), in which case `observe` will have just re-inserted
/// `pending`. `Some("pending"|"in_progress")` is non-terminal.
fn is_terminal(state: Option<&str>) -> bool {
    matches!(state, Some("succeeded" | "failed" | "malformed"))
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::Arc;
    use tempfile::tempdir;

    use crate::state::state_table::TerminalState;

    struct Fixture {
        ctx: EnqueueCtx,
        queue: DirQueue,
        intent_dir: std::path::PathBuf,
        _temp: tempfile::TempDir,
    }

    fn build_fixture(dir_name: &str) -> Fixture {
        use std::collections::HashSet;

        use crate::config::{
            LogFormat, LogLevel, ResolvedConfig, ResolvedGlobals, ResolvedIntentDir,
        };

        let temp = tempdir().expect("tempdir");
        let intent_dir = temp.path().join("intents");
        let response_dir = temp.path().join("responses");
        std::fs::create_dir(&intent_dir).expect("mkdir intents");
        std::fs::create_dir(&response_dir).expect("mkdir responses");
        let db_path = temp.path().join("state.sqlite");

        let state = Arc::new(StateManager::open(&db_path).expect("open state"));
        let queue = DirQueue::new(dir_name.to_string());
        let mut queues = HashMap::new();
        queues.insert(dir_name.to_string(), queue.handle());

        let config = Arc::new(ResolvedConfig {
            schema_version: 1,
            globals: ResolvedGlobals {
                state_db_path: db_path,
                log_level: LogLevel::Info,
                log_format: LogFormat::Text,
                cancellation_deadline_secs: std::num::NonZeroU32::new(30).unwrap(),
            },
            intent_dirs: vec![ResolvedIntentDir {
                name: dir_name.to_string(),
                intent_dir: intent_dir.clone(),
                response_dir,
                workspace_dir: temp.path().to_path_buf(),
                backend: "fake".to_string(),
                backend_config: serde_json::json!({}),
            }],
            redacted_fields: HashSet::new(),
            warnings: Vec::new(),
        });

        let ctx = EnqueueCtx {
            state,
            queues,
            config,
        };

        Fixture {
            ctx,
            queue,
            intent_dir,
            _temp: temp,
        }
    }

    /// Non-blocking pop; returns None when empty (used to assert "did NOT
    /// enqueue" without hanging the test).
    async fn try_pop(queue: &DirQueue) -> Option<u64> {
        // The queue's pop() awaits indefinitely; reach into the inner deque
        // directly for a non-blocking probe. Tests-only.
        queue.inner.lock().await.pop_front()
    }

    #[tokio::test]
    async fn fresh_md_file_enqueues() {
        let fx = build_fixture("alpha");
        std::fs::write(fx.intent_dir.join("hello.md"), b"hi").expect("write");

        handle_intent_created(&fx.ctx, "alpha", "hello.md")
            .await
            .expect("handle");

        let id = try_pop(&fx.queue).await.expect("should have enqueued");
        assert!(id > 0);
        // Confirm the row exists in pending.
        let row = fx
            .ctx
            .state
            .show(id)
            .await
            .expect("show")
            .expect("row exists");
        assert_eq!(row.state.as_deref(), Some("pending"));
    }

    #[tokio::test]
    async fn second_observe_with_same_content_still_enqueues() {
        // `observe` returns the same id; queue currently does not dedup, so
        // the id appears twice. The worker fails the second `begin_dispatch`
        // gracefully. This test just pins the documented behaviour.
        let fx = build_fixture("alpha");
        std::fs::write(fx.intent_dir.join("hello.md"), b"hi").expect("write");

        handle_intent_created(&fx.ctx, "alpha", "hello.md")
            .await
            .expect("first");
        handle_intent_created(&fx.ctx, "alpha", "hello.md")
            .await
            .expect("second");

        let first = try_pop(&fx.queue).await.expect("first push");
        let second = try_pop(&fx.queue).await.expect("second push");
        assert_eq!(first, second, "same intent_id observed twice");
    }

    #[tokio::test]
    async fn terminal_row_is_not_enqueued() {
        let fx = build_fixture("alpha");
        std::fs::write(fx.intent_dir.join("done.md"), b"x").expect("write");

        // Walk the row through pending → in_progress → succeeded so it's
        // terminal before we call handle_intent_created.
        let hash = response::intent_content_hash(b"x");
        let id = fx
            .ctx
            .state
            .observe("alpha", "done.md", &hash)
            .await
            .expect("observe");
        let _ = fx
            .ctx
            .state
            .begin_dispatch(id)
            .await
            .expect("begin_dispatch");
        let _ = fx
            .ctx
            .state
            .complete(id, TerminalState::Succeeded, None)
            .await
            .expect("complete");

        handle_intent_created(&fx.ctx, "alpha", "done.md")
            .await
            .expect("handle");

        assert!(
            try_pop(&fx.queue).await.is_none(),
            "terminal row must not be enqueued"
        );
    }

    #[tokio::test]
    async fn missing_file_is_logged_and_skipped() {
        let fx = build_fixture("alpha");
        // Do NOT create the file.
        handle_intent_created(&fx.ctx, "alpha", "ghost.md")
            .await
            .expect("handle");
        assert!(try_pop(&fx.queue).await.is_none());
    }

    #[tokio::test]
    async fn periodic_tick_enqueues_present_files() {
        let fx = build_fixture("alpha");
        std::fs::write(fx.intent_dir.join("a.md"), b"a").expect("a");
        std::fs::write(fx.intent_dir.join("b.md"), b"b").expect("b");
        std::fs::write(fx.intent_dir.join("ignored.txt"), b"x").expect("txt");
        std::fs::write(fx.intent_dir.join(".dotfile.md"), b"x").expect("dot");

        handle_periodic_tick(&fx.ctx, "alpha").await.expect("tick");

        let mut popped = Vec::new();
        while let Some(id) = try_pop(&fx.queue).await {
            popped.push(id);
        }
        assert_eq!(
            popped.len(),
            2,
            "exactly the two .md non-dotfiles should enqueue"
        );
    }

    #[tokio::test]
    async fn periodic_tick_sweeps_orphan_pending() {
        let fx = build_fixture("alpha");
        // Create a file, observe it (pending), then delete the file before
        // the tick fires.
        std::fs::write(fx.intent_dir.join("orphan.md"), b"x").expect("write");
        let hash = response::intent_content_hash(b"x");
        let id = fx
            .ctx
            .state
            .observe("alpha", "orphan.md", &hash)
            .await
            .expect("observe");
        std::fs::remove_file(fx.intent_dir.join("orphan.md")).expect("rm");

        handle_periodic_tick(&fx.ctx, "alpha").await.expect("tick");

        let row = fx.ctx.state.show(id).await.expect("show").expect("row");
        assert_eq!(
            row.state.as_deref(),
            Some("failed"),
            "orphan pending must be swept to failed"
        );
        // Sanity on the failure metadata the sweep wrote.
        assert_eq!(row.error_code.as_deref(), Some("internal"));
        // The error message is operator-facing; just confirm it's populated.
        assert!(row.error_message.is_some());
    }

    #[tokio::test]
    async fn unknown_dir_is_a_typed_error() {
        let fx = build_fixture("alpha");
        let err = handle_intent_created(&fx.ctx, "beta", "x.md")
            .await
            .expect_err("unknown dir");
        match err {
            EnqueueError::UnknownDir(name) => assert_eq!(name, "beta"),
            other => panic!("expected UnknownDir, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn dir_queue_pop_blocks_until_push() {
        let queue = Arc::new(DirQueue::new("alpha".to_string()));
        let q2 = Arc::clone(&queue);

        let popper = tokio::spawn(async move { q2.pop().await });
        // Give the popper time to register on the Notify.
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        queue.handle().push(42).await;
        let id = popper.await.expect("join");
        assert_eq!(id, 42);
    }

    /// Concurrency stress test for `pop` against the documented Tokio
    /// `Notify` lost-wakeup pattern (see Tokio docs, "Avoiding the lost
    /// wake-up problem").
    ///
    /// Empirically, the OLD pop ordering (lock-then-pop, then
    /// `notified().await`) does NOT fail this test today, because Tokio's
    /// `Notify::notify_one` stores a permit when no waiter is registered.
    /// With one consumer and N producers, even if (N-1) permits collapse to
    /// one, the consumer always re-locks and pops a non-empty queue on the
    /// next iteration before it would await again, so all ids drain.
    ///
    /// The race the fix actually closes is the one the Tokio docs warn
    /// about: a push fires AFTER the queue check returns None and BEFORE
    /// `notified()` is created (not just before `.await`). Triggering it
    /// reliably in a unit test would require either two consumers (so the
    /// stored permit is consumed before this consumer's check) or
    /// instrumentation to wedge the runtime between the two statements.
    /// We don't have either tool here, so this test pins the bug
    /// structurally rather than empirically: it exercises pop under
    /// concurrent push (50 producers, multi-thread runtime, 5s budget) so
    /// any future regression that DOES drop wakeups (e.g., switching
    /// `notify_one` for a non-permit-storing primitive) shows up as a
    /// hang. REQ-RUNNER-19.
    ///
    /// The fix itself (pre-register-then-check, with `.enable()`) is the
    /// documented safe ordering and the right pattern to ship even when the
    /// current Tokio semantics happen to mask the older one.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn dir_queue_no_lost_wakeup_when_push_races_pop() {
        use std::time::Duration;
        const N: u64 = 50;
        // Pre-computed once so the test body uses untyped literals where it
        // wants `usize` capacity hints.
        let n_capacity = usize::try_from(N).expect("test N fits usize");

        let queue = Arc::new(DirQueue::new("alpha".to_string()));
        let handle = queue.handle();

        // Spawn 50 producers; each pushes a distinct id. They run on the
        // shared multi-thread runtime so pushes can land between the
        // consumer's queue check and its Notify registration.
        let mut producers = Vec::with_capacity(n_capacity);
        for i in 1..=N {
            let h = handle.clone();
            producers.push(tokio::spawn(async move {
                h.push(i).await;
            }));
        }

        let q2 = Arc::clone(&queue);
        let consumer = tokio::spawn(async move {
            let mut popped = Vec::with_capacity(n_capacity);
            for _ in 0..N {
                popped.push(q2.pop().await);
            }
            popped
        });

        // 5-second budget: orders of magnitude more than 50 push/pop pairs
        // need on any sane host. If this trips, the lost-wakeup bug is back.
        let popped = tokio::time::timeout(Duration::from_secs(5), consumer)
            .await
            .expect("pop never woke; lost-wakeup race regressed")
            .expect("consumer task joined");

        for p in producers {
            p.await.expect("producer joined");
        }

        let mut sorted = popped.clone();
        sorted.sort_unstable();
        let expected: Vec<u64> = (1..=N).collect();
        assert_eq!(
            sorted, expected,
            "every pushed id must be popped exactly once"
        );
    }

    /// Two distinct files arriving in order produce queue entries in the
    /// same order. Pins REQ-RUNNER-7 (arrival order).
    #[tokio::test]
    async fn enqueue_pushes_in_arrival_order() {
        let fx = build_fixture("alpha");
        std::fs::write(fx.intent_dir.join("first.md"), b"1").expect("write first");
        std::fs::write(fx.intent_dir.join("second.md"), b"2").expect("write second");

        handle_intent_created(&fx.ctx, "alpha", "first.md")
            .await
            .expect("first");
        handle_intent_created(&fx.ctx, "alpha", "second.md")
            .await
            .expect("second");

        let first = fx.queue.pop().await;
        let second = fx.queue.pop().await;

        // The intent ids must reflect the order observe was called; observe
        // assigns monotonically. The queue must also pop in that order.
        assert!(first < second, "first id must precede second");
        let first_row = fx
            .ctx
            .state
            .show(first)
            .await
            .expect("show first")
            .expect("row first");
        assert_eq!(first_row.filename, "first.md");
        let second_row = fx
            .ctx
            .state
            .show(second)
            .await
            .expect("show second")
            .expect("row second");
        assert_eq!(second_row.filename, "second.md");
    }

    /// On a periodic tick, a `succeeded` row whose intent file is still on
    /// disk must NOT be re-enqueued. The terminal-state guard
    /// (REQ-RUNNER-11) is the contract; the file's continued presence
    /// (REQ-RUNNER-12b) doesn't override it.
    #[tokio::test]
    async fn periodic_tick_skips_terminal_rows_during_rescan() {
        let fx = build_fixture("alpha");
        std::fs::write(fx.intent_dir.join("done.md"), b"x").expect("write");

        // Walk the row to succeeded, leaving the file on disk.
        let hash = response::intent_content_hash(b"x");
        let id = fx
            .ctx
            .state
            .observe("alpha", "done.md", &hash)
            .await
            .expect("observe");
        let _ = fx
            .ctx
            .state
            .begin_dispatch(id)
            .await
            .expect("begin_dispatch");
        let _ = fx
            .ctx
            .state
            .complete(id, TerminalState::Succeeded, None)
            .await
            .expect("complete");

        handle_periodic_tick(&fx.ctx, "alpha").await.expect("tick");

        assert!(
            try_pop(&fx.queue).await.is_none(),
            "terminal row must not be enqueued during rescan even when file is present"
        );
    }
}
