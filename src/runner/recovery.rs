//! Startup recovery orchestration (plan step 7) and the shared no-sidecar
//! failure-response helper (plan step 8 call site).
//!
//! Three sequential passes run before any worker spawns:
//!
//! 1. [`recover_in_progress`] — every `in_progress` row left over from a prior
//!    crash transitions to `failed` and a recovery-shaped response is
//!    materialised (via sidecar replay or [`ResponseWriter::finalize_no_sidecar`]).
//! 2. [`sweep_orphan_pending`] — every `pending` row whose intent file has
//!    disappeared transitions to `failed` and gets a no-sidecar failure
//!    response.
//! 3. [`stale_terminal_pass`] — every terminal row's stored content hash is
//!    compared against the current file. Drift is logged (warn-only per
//!    REQ-RESPONSE-22a); the state row and response file are not modified.
//!
//! # Sequential, not parallel
//!
//! The plan permits parallelising the passes across dirs; v1 keeps them
//! sequential because the state DB serializes through a single
//! `tokio::sync::Mutex` regardless. Spawning N tasks just to wait on the
//! same mutex adds scheduling overhead with no throughput win at the dir
//! counts this service is sized for. If a future deployment needs the
//! parallel speedup, fan-out belongs at the dir loop in each pass; the
//! per-row work inside each pass already touches disjoint files.
//!
//! # Per-row failures do not abort the sweep
//!
//! If writing the response file for one orphaned row fails (disk full,
//! permission glitch, dir disappeared), we log and move on. The state row is
//! already `failed`, so the next startup's stale-terminal pass is the
//! continuing safety net. Only state-DB-level failures (lock acquisition,
//! corruption) bubble up as `Err`.

use std::path::Path;
use std::sync::Arc;

use chrono::Utc;
use thiserror::Error;
use tracing::{error, info, warn};

use crate::backend::{BackendError, BackendErrorCode};
use crate::config::{ResolvedConfig, ResolvedConfigView, ResolvedIntentDir};
use crate::response::{
    enforce_no_interpolated_values, recover_orphan, FrontmatterCommon, RecoveryOutcome,
    ResponseError, ResponseFrontmatter, ResponseWriter, RECOVERY_ERROR_MESSAGE,
};
use crate::state::{IntentRow, StateError, StateManager, TerminalState, TransitionOutcome};

/// Error message used for the orphan-pending sweep response (REQ-RUNNER-12b).
///
/// Distinct from [`RECOVERY_ERROR_MESSAGE`] because the runtime-side
/// `handle_periodic_tick` call site uses the same wording; centralising it
/// here keeps the spelling consistent across the two entry points.
pub const ORPHAN_PENDING_ERROR_MESSAGE: &str = "intent file no longer present";

/// Borrowed handles the startup recovery flow needs.
///
/// `'a` is the borrow of the [`StateManager`] / [`ResolvedConfig`] held by the
/// orchestrator before workers spawn. The struct intentionally takes shared
/// references rather than `Arc`s — the recovery flow runs to completion
/// before workers exist, so there is no shared-ownership requirement.
pub struct RecoveryCtx<'a> {
    /// State DB facade.
    pub state: &'a StateManager,
    /// Resolved config snapshot. Used to look up `ResolvedIntentDir` by
    /// `dir_name` so each pass can resolve `response_dir`, `intent_dir`, and
    /// `backend`. Carrying the borrow (rather than the inner field set) lets
    /// the redaction predicate consult the same `ResolvedConfig`.
    pub config: &'a ResolvedConfig,
}

/// Errors raised by [`run_startup_recovery`] and its sub-passes.
///
/// Per-row failures are logged inside each pass and do NOT escape; only
/// state-DB-level failures or unrecoverable I/O bubble up here. The variants
/// match the call sites that can fail at the *sweep* boundary.
#[derive(Debug, Error)]
pub enum RecoveryError {
    /// State-DB sweep or query failed. The recovery flow cannot proceed
    /// safely without a consistent view of the state table.
    #[error("state error during recovery: {0}")]
    State(#[from] StateError),
}

/// Run the startup recovery flow in order: `in_progress` sweep, orphan-pending
/// sweep, stale-terminal pass.
///
/// Workers must NOT be running when this is called. The plan calls for steps
/// 3, 4, 5 to complete before any worker starts (REQ-RESPONSE-21a).
///
/// # Errors
///
/// - [`RecoveryError::State`] for any state-DB failure. Per-row response-file
///   write failures are logged inside each pass and do NOT propagate.
pub async fn run_startup_recovery(ctx: &RecoveryCtx<'_>) -> Result<(), RecoveryError> {
    recover_in_progress(ctx).await?;
    sweep_orphan_pending(ctx).await?;
    stale_terminal_pass(ctx).await?;
    Ok(())
}

/// Pass 1: transition every `in_progress` row to `failed` and materialise a
/// recovery response per row. Sidecar evidence wins; absent that, write a
/// no-sidecar failure response.
///
/// # Per-row processing (not bulk sweep)
///
/// We list rows first, then transition each one individually. Rows whose
/// `dir_name` is no longer in the current config are LEFT in `in_progress` and
/// logged at `error!` so the operator can see exactly which ids need manual
/// intervention. The earlier shape (bulk
/// [`StateManager::sweep_in_progress_to_failed`] then per-row response write)
/// silently dropped responses for orphan-dir rows, leaving the state row
/// `failed` with no on-disk evidence — silent data loss.
///
/// If the row state changes between list and `complete` (operator races us
/// via `commission-runner state mark-failed` or `state clear`), we log info
/// and skip — the row is already terminal or cleared, so no response is
/// needed.
///
/// # Errors
///
/// - [`RecoveryError::State`] for the initial list query. Per-row state
///   transitions log and continue.
pub async fn recover_in_progress(ctx: &RecoveryCtx<'_>) -> Result<(), RecoveryError> {
    let in_progress = ctx.state.in_progress_records().await?;
    for row in &in_progress {
        recover_one_in_progress(ctx, row).await;
    }
    Ok(())
}

/// Per-row work for [`recover_in_progress`]. Extracted so the orchestrator
/// stays well under the function-length heuristic; logging targets and field
/// shapes match the earlier inline code.
async fn recover_one_in_progress(ctx: &RecoveryCtx<'_>, row: &IntentRow) {
    let Some(dir) = lookup_dir(ctx.config, &row.dir_name) else {
        // REQ-RUNNER-11a: refuse to silently drop in_progress rows whose dir
        // is no longer configured. The state row stays in_progress so the
        // operator has an explicit knob (mark-failed) and an explicit
        // recovery path (restore the dir to the config).
        error!(
            intent_id = row.intent_id,
            dir_name = %row.dir_name,
            filename = %row.filename,
            // intent_id remains in_progress; restore the dir to the config or
            // use `commission-runner state mark-failed --id <intent_id>` to
            // resolve manually.
            "runner.recovery.orphan_dir_unrecoverable",
        );
        return;
    };

    if !transition_in_progress_to_failed(ctx.state, row).await {
        return;
    }

    let intent_path = dir.intent_dir.join(&row.filename);
    let intent_stem = stem_for(&row.filename);
    let content_hash = current_or_recorded_hash(ctx.state, row, &intent_path).await;
    let common = recovery_common(row, &intent_path, &dir.backend, content_hash);
    let mut fm = ResponseFrontmatter::for_recovery(
        common,
        BackendErrorCode::Internal,
        RECOVERY_ERROR_MESSAGE.to_string(),
    );
    // Redact ONCE before recover_orphan so all three outcomes
    // (MaterializedFromSidecar, FinalizeRaceResolved, NoEvidence) write the
    // same redacted shape on disk. The earlier shape only redacted for
    // NoEvidence, so the sidecar / race-resolved arms could leak
    // interpolated values.
    redact(&mut fm, ctx.config);

    match recover_orphan(&dir.response_dir, &intent_stem, fm.clone()) {
        Ok(RecoveryOutcome::MaterializedFromSidecar { turn_count }) => {
            info!(
                intent_id = row.intent_id,
                dir_name = %row.dir_name,
                outcome = "materialized_from_sidecar",
                turn_count,
                "runner.recovery.materialize",
            );
        }
        Ok(RecoveryOutcome::FinalizeRaceResolved) => {
            info!(
                intent_id = row.intent_id,
                dir_name = %row.dir_name,
                outcome = "finalize_race_resolved",
                turn_count = 0_u64,
                "runner.recovery.materialize",
            );
        }
        Ok(RecoveryOutcome::NoEvidence) => {
            let writer = ResponseWriter::new(&dir.response_dir);
            if let Err(e) = writer.finalize_no_sidecar(&intent_stem, fm) {
                log_per_row_response_failure(row, &e, "in_progress recovery (no sidecar)");
                return;
            }
            info!(
                intent_id = row.intent_id,
                dir_name = %row.dir_name,
                outcome = "no_evidence",
                turn_count = 0_u64,
                "runner.recovery.materialize",
            );
        }
        Err(e) => {
            log_per_row_response_failure(row, &e, "recover_orphan");
        }
    }
}

/// Drive a single `in_progress` row to `failed`. Returns `true` if the caller
/// should proceed to write a response; `false` if a race / error means the
/// caller should skip this row. Logging is owned by this helper.
async fn transition_in_progress_to_failed(state: &StateManager, row: &IntentRow) -> bool {
    // BackendError::duration_ms is 0 because the runner cannot attest to the
    // original run's duration — the previous process is gone.
    let err = BackendError {
        code: BackendErrorCode::Internal,
        message: RECOVERY_ERROR_MESSAGE.to_string(),
        duration_ms: 0,
        retryable: false,
    };
    match state
        .complete(row.intent_id, TerminalState::Failed, Some(&err))
        .await
    {
        Ok(TransitionOutcome::Applied) => true,
        Ok(TransitionOutcome::OperatorClear) => {
            info!(
                intent_id = row.intent_id,
                dir_name = %row.dir_name,
                filename = %row.filename,
                "runner.recovery.race_operator_clear",
            );
            false
        }
        Ok(TransitionOutcome::Stale { observed }) => {
            info!(
                intent_id = row.intent_id,
                dir_name = %row.dir_name,
                filename = %row.filename,
                observed = %observed,
                "runner.recovery.race_stale",
            );
            false
        }
        Err(e) => {
            warn!(
                intent_id = row.intent_id,
                dir_name = %row.dir_name,
                filename = %row.filename,
                error = %e,
                "runner.recovery.complete_failed",
            );
            false
        }
    }
}

/// Pass 2: transition every `pending` row whose intent file is missing to
/// `failed` and write a no-sidecar failure response.
///
/// Iterates dirs serially; the closure passed to the sweep returns `true`
/// (file present, leave alone) for any row outside the current dir, mirroring
/// the runtime tick's per-dir scoping pattern in [`super::handle_periodic_tick`].
///
/// # Errors
///
/// - [`RecoveryError::State`] for any sweep transaction.
pub async fn sweep_orphan_pending(ctx: &RecoveryCtx<'_>) -> Result<(), RecoveryError> {
    for dir in &ctx.config.intent_dirs {
        let dir_name_owned = dir.name.clone();
        let intent_dir_for_check = dir.intent_dir.clone();
        let swept = ctx
            .state
            .sweep_pending_with_missing_files(
                BackendErrorCode::Internal.into(),
                ORPHAN_PENDING_ERROR_MESSAGE,
                move |row: &IntentRow| -> bool {
                    if row.dir_name != dir_name_owned {
                        return true;
                    }
                    intent_dir_for_check.join(&row.filename).exists()
                },
            )
            .await?;

        for row in &swept {
            let intent_path = dir.intent_dir.join(&row.filename);
            if let Err(e) = write_orphan_pending_failure_response(
                &dir.response_dir,
                ctx.config,
                row,
                &intent_path,
                &dir.backend,
            )
            .await
            {
                log_per_row_response_failure(row, &e, "orphan-pending recovery");
            }
        }
    }
    Ok(())
}

/// Pass 3: read-only stale-terminal sweep (REQ-RESPONSE-22a).
///
/// For each terminal row, hash the on-disk intent file and compare against
/// the stored hash. `InSync` and `Absent` outcomes are silent; a `StaleEdit`
/// fires a `runner.recovery.stale` warn event. The state row and response
/// file are not modified — this pass is observation only.
///
/// # Errors
///
/// - [`RecoveryError::State`] when a `terminal_in_dir` query fails.
pub async fn stale_terminal_pass(ctx: &RecoveryCtx<'_>) -> Result<(), RecoveryError> {
    for dir in &ctx.config.intent_dirs {
        let rows = ctx.state.terminal_in_dir(&dir.name).await?;
        for row in &rows {
            let intent_path = dir.intent_dir.join(&row.filename);
            match crate::response::check_stale_terminal(&intent_path, &row.content_hash) {
                // InSync: stored hash still matches the on-disk bytes.
                // Absent: file gone/unreadable per REQ-RESPONSE-22a (silent
                // skip). The two arms are deliberately collapsed because
                // the spec treats them identically; they remain documented
                // as distinct outcomes in `StaleCheckOutcome`.
                Ok(
                    crate::response::StaleCheckOutcome::InSync
                    | crate::response::StaleCheckOutcome::Absent,
                ) => {}
                Ok(crate::response::StaleCheckOutcome::StaleEdit { current_hash }) => {
                    warn!(
                        intent_id = row.intent_id,
                        dir_name = %row.dir_name,
                        filename = %row.filename,
                        stored_hash = %row.content_hash,
                        current_hash = %current_hash,
                        "runner.recovery.stale",
                    );
                }
                Err(e) => {
                    // I/O error other than NotFound/PermissionDenied (e.g.,
                    // EIO, EACCES on the parent dir, EBADF). Surfacing this as
                    // RecoveryError::State would misroute the cause; an
                    // unexpected fs error on one row should not abort the
                    // entire pass. We log at `warn` (not `debug`) because
                    // permission/IO errors on terminal-row hashes can mask
                    // operator-visible drift; default-level logs need to
                    // surface them. Same field shape as the StaleEdit branch.
                    warn!(
                        intent_id = row.intent_id,
                        dir_name = %row.dir_name,
                        filename = %row.filename,
                        error = %e,
                        "runner.recovery.stale_check_failed",
                    );
                }
            }
        }
    }
    Ok(())
}

/// Compose, redact, and write the no-sidecar failure response for an
/// orphan-pending row.
///
/// Used by both startup ([`sweep_orphan_pending`]) and the runtime periodic
/// tick ([`super::handle_periodic_tick`]) so the on-disk shape is identical
/// regardless of which entry point detected the orphan.
///
/// # Errors
///
/// - [`ResponseError`] from frontmatter render or atomic write.
pub(crate) async fn write_orphan_pending_failure_response(
    response_dir: &Path,
    config: &ResolvedConfig,
    row: &IntentRow,
    intent_path: &Path,
    backend_name: &str,
) -> Result<(), ResponseError> {
    let intent_stem = stem_for(&row.filename);
    // The state row's recorded hash is not threaded down here; the file is
    // gone, so any hash we'd record would not represent the bytes at recovery
    // time. The empty string mirrors `dispatch::handle_no_sidecar_failure`'s
    // fallback when no prior hash is available.
    let common = recovery_common(row, intent_path, backend_name, String::new());
    let mut fm = ResponseFrontmatter::for_recovery(
        common,
        BackendErrorCode::Internal,
        ORPHAN_PENDING_ERROR_MESSAGE.to_string(),
    );
    redact(&mut fm, config);
    let writer = ResponseWriter::new(response_dir);
    writer.finalize_no_sidecar(&intent_stem, fm)
}

// ---- helpers ----------------------------------------------------------

/// Look up a [`ResolvedIntentDir`] by its logical name.
///
/// Shared with `runner::enqueue` so both call sites resolve `dir_name` →
/// (`intent_dir`, `response_dir`, `backend`) through one path; eliminates the
/// per-field `HashMap` set that earlier shapes of `EnqueueCtx` carried as
/// duplicated state.
pub(crate) fn lookup_dir<'a>(
    config: &'a ResolvedConfig,
    dir_name: &str,
) -> Option<&'a ResolvedIntentDir> {
    config.intent_dirs.iter().find(|d| d.name == dir_name)
}

/// Build the `FrontmatterCommon` shared by both recovery passes.
///
/// `started_at` uses `row.created_at` because no `started_at` is recorded on
/// `IntentRow`; that's the closest faithful timestamp the runner can attest
/// to without inventing data.
fn recovery_common(
    row: &IntentRow,
    intent_path: &Path,
    backend_name: &str,
    intent_content_hash: String,
) -> FrontmatterCommon {
    FrontmatterCommon {
        intent_id: row.intent_id,
        dir_name: row.dir_name.clone(),
        filename: row.filename.clone(),
        intent_path: intent_path.display().to_string(),
        intent_content_hash,
        backend: backend_name.to_string(),
        started_at: row.created_at,
        ended_at: Utc::now(),
        turn_count: 0,
    }
}

/// Compute the intent-file stem (filename without extension), falling back to
/// the full filename if there is no dot.
fn stem_for(filename: &str) -> String {
    Path::new(filename)
        .file_stem()
        .and_then(|s| s.to_str())
        .map_or_else(|| filename.to_string(), str::to_owned)
}

/// Read the current intent bytes and return their hash, or the recorded hash
/// from the state row if the file is unreadable. Falls back to the empty
/// string if neither is available — the frontmatter requires a hash field
/// and an empty value is the closest faithful "unknown" marker.
///
/// # Logging contract
///
/// - `tokio::fs::read` returning `Err(NotFound)`: silent (file gone is the
///   expected case for orphan-pending recovery).
/// - `tokio::fs::read` returning any other `Err` (permission denied, EIO,
///   EBADF): log `warn` so operators see the masked failure.
/// - `state.show` returning `Err`: log `warn` event
///   `runner.recovery.state_show_failed`.
/// - `state.show` returning `Ok(None)`: silent (legitimate fallthrough — the
///   row was just listed but is missing now, e.g. operator clear race).
async fn current_or_recorded_hash(
    state: &StateManager,
    row: &IntentRow,
    intent_path: &Path,
) -> String {
    match tokio::fs::read(intent_path).await {
        Ok(bytes) => return crate::response::intent_content_hash(&bytes),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // Expected case: file disappeared before recovery ran.
        }
        Err(e) => {
            warn!(
                intent_id = row.intent_id,
                dir_name = %row.dir_name,
                filename = %row.filename,
                error_kind = ?e.kind(),
                error = %e,
                "runner.recovery.intent_read_failed",
            );
        }
    }

    // Fall back to the state row's recorded hash.
    match state.show(row.intent_id).await {
        Ok(Some(show)) => {
            if let Some(h) = show.content_hash {
                return h;
            }
            // Row exists but has no recorded hash — fall through to empty.
        }
        Ok(None) => {
            // Row missing — silent, this is a legitimate fallthrough.
        }
        Err(e) => {
            warn!(
                intent_id = row.intent_id,
                dir_name = %row.dir_name,
                filename = %row.filename,
                error = %e,
                "runner.recovery.state_show_failed",
            );
        }
    }
    String::new()
}

fn redact(fm: &mut ResponseFrontmatter, config: &ResolvedConfig) {
    let view = ResolvedConfigView::new(config);
    enforce_no_interpolated_values(fm, |path| view.is_field_redacted(path));
}

fn log_per_row_response_failure(row: &IntentRow, err: &impl std::fmt::Display, context: &str) {
    warn!(
        intent_id = row.intent_id,
        dir_name = %row.dir_name,
        filename = %row.filename,
        error = %err,
        context = %context,
        "recovery response write failed; state row already failed, continuing",
    );
}

// Borrow guard: `Arc<ResolvedConfig>` shows up in `EnqueueCtx`, but the
// recovery code accepts a plain `&ResolvedConfig`. The bridge below lets a
// caller hand us an `Arc` without dereferencing manually.
impl<'a> RecoveryCtx<'a> {
    /// Construct a [`RecoveryCtx`] from borrowed inputs.
    #[must_use]
    pub const fn new(state: &'a StateManager, config: &'a ResolvedConfig) -> Self {
        Self { state, config }
    }

    /// Construct a [`RecoveryCtx`] from a borrowed [`StateManager`] and an
    /// `Arc<ResolvedConfig>`. Convenience for callers that hold the config in
    /// a shared `Arc` (the orchestrator does, per Phase 6).
    #[must_use]
    pub fn from_arc(state: &'a StateManager, config: &'a Arc<ResolvedConfig>) -> Self {
        Self {
            state,
            config: config.as_ref(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::collections::HashSet;
    use std::path::PathBuf;
    use std::sync::Arc;

    use chrono::Utc;
    use serde_json::json;
    use tempfile::{tempdir, TempDir};

    use crate::config::{LogFormat, LogLevel, ResolvedConfig, ResolvedGlobals, ResolvedIntentDir};
    use crate::response::{intent_content_hash, ResponseFrontmatter, ResponseStatus};
    use crate::state::{StateManager, TerminalState};

    struct Harness {
        _temp: TempDir,
        state: Arc<StateManager>,
        config: ResolvedConfig,
        intent_dir: PathBuf,
        response_dir: PathBuf,
    }

    fn build_harness(dir_name: &str) -> Harness {
        let temp = tempdir().expect("tempdir");
        let intent_dir = temp.path().join("intents");
        let response_dir = temp.path().join("responses");
        std::fs::create_dir(&intent_dir).expect("mkdir intents");
        std::fs::create_dir(&response_dir).expect("mkdir responses");
        let state =
            Arc::new(StateManager::open(&temp.path().join("state.sqlite")).expect("open state"));

        let config = ResolvedConfig {
            schema_version: 1,
            globals: ResolvedGlobals {
                state_db_path: temp.path().join("state.sqlite"),
                log_level: LogLevel::Info,
                log_format: LogFormat::Text,
                cancellation_deadline_secs: std::num::NonZeroU32::new(30).unwrap(),
            },
            intent_dirs: vec![ResolvedIntentDir {
                name: dir_name.to_string(),
                intent_dir: intent_dir.clone(),
                response_dir: response_dir.clone(),
                workspace_dir: temp.path().to_path_buf(),
                backend: "fake".to_string(),
                backend_config: json!({}),
            }],
            redacted_fields: HashSet::new(),
            warnings: Vec::new(),
        };

        Harness {
            _temp: temp,
            state,
            config,
            intent_dir,
            response_dir,
        }
    }

    fn read_response(path: &Path) -> ResponseFrontmatter {
        let text = std::fs::read_to_string(path).expect("read response");
        let after_open = text.strip_prefix("---\n").expect("opening fence");
        let close_idx = after_open.find("\n---\n").expect("closing fence");
        let yaml = &after_open[..=close_idx];
        serde_yaml_ng::from_str(yaml).expect("parse yaml")
    }

    /// Walk a freshly-observed intent through `pending → in_progress` so the
    /// recovery sweep finds it. The intent file itself is left absent unless
    /// the test writes it.
    async fn observe_in_progress(state: &StateManager, dir: &str, filename: &str) -> u64 {
        let id = state
            .observe(dir, filename, "deadbeef")
            .await
            .expect("observe");
        let _ = state.begin_dispatch(id).await.expect("begin");
        id
    }

    #[tokio::test]
    async fn recover_in_progress_transitions_to_failed_and_writes_response() {
        let h = build_harness("alpha");
        let id = observe_in_progress(&h.state, "alpha", "intent-001.md").await;

        let ctx = RecoveryCtx::new(&h.state, &h.config);
        recover_in_progress(&ctx).await.expect("recover");

        let row = h.state.show(id).await.expect("show").expect("row");
        assert_eq!(row.state.as_deref(), Some("failed"));
        assert_eq!(row.error_code.as_deref(), Some("internal"));
        assert_eq!(row.error_message.as_deref(), Some(RECOVERY_ERROR_MESSAGE));

        let response_path = h.response_dir.join("intent-001.response.md");
        assert!(response_path.exists(), "response file must be written");
        let fm = read_response(&response_path);
        assert_eq!(fm.status, ResponseStatus::Failed);
        assert_eq!(fm.turn_count, 0);
        assert_eq!(fm.intent_id, id);
    }

    #[tokio::test]
    async fn recover_in_progress_with_sidecar_materializes_from_it() {
        let h = build_harness("alpha");
        // Write an intent file so the hash is computable; recovery uses the
        // current bytes when present.
        let intent_bytes = b"hello recovery";
        std::fs::write(h.intent_dir.join("intent-002.md"), intent_bytes).expect("write intent");
        let id = h
            .state
            .observe("alpha", "intent-002.md", &intent_content_hash(intent_bytes))
            .await
            .expect("observe");
        let _ = h.state.begin_dispatch(id).await.expect("begin");

        // Hand-craft a sidecar with two turns. The exact JSON shape is owned
        // by `TurnRecord`; the recovery test in `response::recovery` proves
        // the shape, so here we just feed it back through `serde_json`.
        let sidecar_path = h.response_dir.join("intent-002.response.partial.jsonl");
        let mut body = String::new();
        for seq in 1..=2u64 {
            let rec = crate::response::TurnRecord::Message {
                seq,
                ts: Utc::now(),
                role: crate::backend::MessageRole::Assistant,
                text: format!("turn {seq}"),
            };
            body.push_str(&serde_json::to_string(&rec).expect("encode"));
            body.push('\n');
        }
        std::fs::write(&sidecar_path, body).expect("write sidecar");

        let ctx = RecoveryCtx::new(&h.state, &h.config);
        recover_in_progress(&ctx).await.expect("recover");

        let row = h.state.show(id).await.expect("show").expect("row");
        assert_eq!(row.state.as_deref(), Some("failed"));

        let response_path = h.response_dir.join("intent-002.response.md");
        assert!(response_path.exists());
        let fm = read_response(&response_path);
        assert_eq!(fm.status, ResponseStatus::Failed);
        assert_eq!(fm.turn_count, 2);
        assert!(
            !sidecar_path.exists(),
            "sidecar must be deleted after materialisation",
        );
    }

    #[tokio::test]
    async fn sweep_orphan_pending_transitions_and_writes_response() {
        let h = build_harness("alpha");
        // Observe but never write the file (orphan from creation).
        let id = h
            .state
            .observe("alpha", "ghost.md", "deadbeef")
            .await
            .expect("observe");
        // Stay in pending — do NOT call begin_dispatch.

        let ctx = RecoveryCtx::new(&h.state, &h.config);
        sweep_orphan_pending(&ctx).await.expect("sweep");

        let row = h.state.show(id).await.expect("show").expect("row");
        assert_eq!(row.state.as_deref(), Some("failed"));
        assert_eq!(
            row.error_message.as_deref(),
            Some(ORPHAN_PENDING_ERROR_MESSAGE)
        );

        let response_path = h.response_dir.join("ghost.response.md");
        assert!(response_path.exists());
        let fm = read_response(&response_path);
        assert_eq!(fm.status, ResponseStatus::Failed);
        assert_eq!(
            fm.error_message.as_deref(),
            Some(ORPHAN_PENDING_ERROR_MESSAGE)
        );
        assert_eq!(fm.turn_count, 0);
    }

    /// REQ-RESPONSE-22a stale-edit case. The `tracing` warn cannot be
    /// asserted without a subscriber harness; the unit-tested predicate
    /// (`check_stale_terminal`) already proves the `StaleEdit` branch fires for
    /// hash divergence. This test pins the orchestration: the pass runs to
    /// completion without error and does NOT modify the state row or the
    /// response file.
    #[tokio::test]
    async fn stale_terminal_pass_logs_warn_for_modified_intent() {
        let h = build_harness("alpha");
        // Write an intent file with content that does NOT match the recorded
        // hash; walk the row to a terminal state with the OLD hash.
        let original_bytes = b"original content";
        let original_hash = intent_content_hash(original_bytes);
        std::fs::write(h.intent_dir.join("edited.md"), b"new content").expect("write");

        let id = h
            .state
            .observe("alpha", "edited.md", &original_hash)
            .await
            .expect("observe");
        let _ = h.state.begin_dispatch(id).await.expect("begin");
        let _ = h
            .state
            .complete(id, TerminalState::Succeeded, None)
            .await
            .expect("complete");

        let ctx = RecoveryCtx::new(&h.state, &h.config);
        stale_terminal_pass(&ctx).await.expect("pass");

        // State row untouched: still succeeded.
        let row = h.state.show(id).await.expect("show").expect("row");
        assert_eq!(row.state.as_deref(), Some("succeeded"));
    }

    #[tokio::test]
    async fn stale_terminal_pass_silent_for_absent_or_in_sync() {
        let h = build_harness("alpha");
        let bytes = b"in sync";
        let hash = intent_content_hash(bytes);
        std::fs::write(h.intent_dir.join("present.md"), bytes).expect("write");

        // Row 1: matching hash + file present (InSync).
        let id_in_sync = h
            .state
            .observe("alpha", "present.md", &hash)
            .await
            .expect("observe");
        let _ = h.state.begin_dispatch(id_in_sync).await.expect("begin");
        let _ = h
            .state
            .complete(id_in_sync, TerminalState::Succeeded, None)
            .await
            .expect("complete");

        // Row 2: file never written (Absent).
        let id_absent = h
            .state
            .observe("alpha", "missing.md", "deadbeef")
            .await
            .expect("observe");
        let _ = h.state.begin_dispatch(id_absent).await.expect("begin");
        let _ = h
            .state
            .complete(id_absent, TerminalState::Succeeded, None)
            .await
            .expect("complete");

        let ctx = RecoveryCtx::new(&h.state, &h.config);
        stale_terminal_pass(&ctx).await.expect("pass");

        // Both rows untouched.
        let r1 = h.state.show(id_in_sync).await.expect("show").expect("row");
        assert_eq!(r1.state.as_deref(), Some("succeeded"));
        let r2 = h.state.show(id_absent).await.expect("show").expect("row");
        assert_eq!(r2.state.as_deref(), Some("succeeded"));
    }

    #[tokio::test]
    async fn recovery_leaves_dir_no_longer_in_config_in_progress() {
        // REGRESSION: earlier shape used the bulk
        // `sweep_in_progress_to_failed` and silently left rows whose dir is
        // no longer in the config as `failed` with no response file (silent
        // data loss). The fix is to leave such rows `in_progress` and log at
        // `error!` so the operator sees an explicit pointer to manual
        // recovery (`commission-runner state mark-failed --id <intent_id>`).
        let h = build_harness("alpha");
        // Observe in a dir name the config does NOT carry.
        let id = observe_in_progress(&h.state, "removed", "intent-x.md").await;

        let ctx = RecoveryCtx::new(&h.state, &h.config);
        recover_in_progress(&ctx).await.expect("recover");

        // State row remains `in_progress` — this is the operator-visible
        // signal that manual intervention is needed.
        let row = h.state.show(id).await.expect("show").expect("row");
        assert_eq!(
            row.state.as_deref(),
            Some("in_progress"),
            "row whose dir is missing from config must NOT be silently transitioned to failed"
        );

        // No response file is written: there is no response_dir to write into.
        let stray_response = h.response_dir.join("intent-x.response.md");
        assert!(
            !stray_response.exists(),
            "no response file should be written for an unknown dir"
        );
    }

    #[tokio::test]
    async fn run_startup_recovery_runs_all_three_passes() {
        let h = build_harness("alpha");
        // Pre-stage one in_progress orphan, one orphan-pending, and one
        // succeeded terminal row with a matching file. Recovery should
        // transition the first two and leave the third alone.
        let in_progress_id = observe_in_progress(&h.state, "alpha", "running.md").await;

        let pending_id = h
            .state
            .observe("alpha", "ghost.md", "deadbeef")
            .await
            .expect("observe pending");

        let terminal_bytes = b"terminal";
        let terminal_hash = intent_content_hash(terminal_bytes);
        std::fs::write(h.intent_dir.join("done.md"), terminal_bytes).expect("write done");
        let terminal_id = h
            .state
            .observe("alpha", "done.md", &terminal_hash)
            .await
            .expect("observe terminal");
        let _ = h.state.begin_dispatch(terminal_id).await.expect("begin");
        let _ = h
            .state
            .complete(terminal_id, TerminalState::Succeeded, None)
            .await
            .expect("complete");

        let ctx = RecoveryCtx::new(&h.state, &h.config);
        run_startup_recovery(&ctx).await.expect("recovery");

        let in_progress_row = h
            .state
            .show(in_progress_id)
            .await
            .expect("show ip")
            .expect("row ip");
        assert_eq!(in_progress_row.state.as_deref(), Some("failed"));
        let pending_row = h
            .state
            .show(pending_id)
            .await
            .expect("show p")
            .expect("row p");
        assert_eq!(pending_row.state.as_deref(), Some("failed"));
        let terminal_row = h
            .state
            .show(terminal_id)
            .await
            .expect("show t")
            .expect("row t");
        assert_eq!(terminal_row.state.as_deref(), Some("succeeded"));
    }
}
