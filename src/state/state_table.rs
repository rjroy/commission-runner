//! Query helpers for the `state` table: row insertion, lifecycle transitions,
//! recovery / stale-terminal sweeps.
//!
//! Phase 5 of the state-db-choice plan, combining plan steps 5 and 7. This
//! layer is the silent-failure boundary the audit warned about: REQ-STATE-10b
//! specifies that a zero-rows-affected UPDATE during dispatch is NOT a generic
//! error — it must be discriminated against the row's actual presence so the
//! caller can distinguish "operator deleted the row mid-dispatch" (a typed
//! cancel signal) from "another writer transitioned it" (an invariant
//! violation worth a warn-level log). Both surface as named [`TransitionOutcome`]
//! variants rather than a bool or `Result<(), StateError>` so the caller cannot
//! collapse them into a single happy/sad path.
//!
//! Functions in this module take a borrowed [`rusqlite::Connection`]: the
//! `StateManager` facade in Phase 6 owns the cross-task locking and exposes
//! async wrappers on top of these helpers.

use chrono::{DateTime, SecondsFormat, Utc};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::Serialize;

use super::intents::IntentRow;
use super::StateError;
use crate::backend::{BackendError, BackendErrorCode};

/// One of the three terminal states a state row can land in.
///
/// `pending` and `in_progress` are deliberately absent: the helpers in this
/// module that take a `TerminalState` are exclusively for the
/// `in_progress → terminal` transition.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalState {
    /// The intent ran to completion successfully.
    Succeeded,
    /// The backend returned a structured failure ([`BackendError`]).
    Failed,
    /// The intent could not be parsed or validated; no backend was invoked.
    Malformed,
}

impl TerminalState {
    /// Wire spelling stored in the `state.state` column.
    ///
    /// Kept as a private helper so the storage spelling is co-located with the
    /// enum. `serde::Serialize` happens to produce the same strings, but using
    /// it here would couple storage to the JSON output format and break if
    /// someone ever added per-field renames.
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Malformed => "malformed",
        }
    }
}

impl std::fmt::Display for TerminalState {
    /// Renders the wire spelling. Used by `StateError`'s `MarkFailedRefusedTerminal`
    /// variant so error messages render `succeeded` / `failed` / `malformed`
    /// consistently with the DB column.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Outcome of a state-row transition write.
///
/// REQ-STATE-10b: `OperatorClear` and `Stale` are deliberately separate
/// variants. The caller MUST NOT collapse them into a generic "non-applied"
/// branch — `OperatorClear` is a typed cancel signal (the operator deleted
/// the row via `state clear`), while `Stale` indicates a different worker
/// raced us, which violates the per-dir serial-worker invariant
/// (REQ-RUNNER-19) and warrants a warn-level log.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransitionOutcome {
    /// UPDATE affected exactly one row; the transition committed.
    Applied,
    /// UPDATE affected zero rows AND a follow-up SELECT in the same
    /// transaction confirmed the row is absent. Per REQ-STATE-10b the
    /// operator deleted the state row via `state clear`; the caller must
    /// treat this as an explicit cancel signal (cancel the backend, drop
    /// the partial sidecar, write no final response file).
    OperatorClear,
    /// UPDATE affected zero rows AND the row exists in a non-expected state.
    /// Either another worker for the same dir transitioned it (an invariant
    /// violation per REQ-RUNNER-19) or the caller invoked the helper from
    /// the wrong lifecycle position. Soft error: the caller should log at
    /// warn level and not retry.
    ///
    /// `observed` carries the actual `state.state` column value the
    /// discriminating SELECT read inside the same transaction as the failed
    /// UPDATE. Callers log it at warn level so the operator can tell "another
    /// worker raced us into `succeeded`" from "this caller invoked the helper
    /// from the wrong lifecycle position."
    Stale {
        /// The state the row actually held when the discriminating SELECT
        /// ran. Always one of the documented enum spellings (`pending`,
        /// `in_progress`, `succeeded`, `failed`, `malformed`); a value
        /// outside the enum surfaces as `StateError::InvalidStateValue`
        /// rather than reaching this variant.
        observed: String,
    },
}

/// A row from the joined `intents`+`state` query, surfaced by the
/// stale-terminal sweep ([`list_terminal_by_dir`]).
///
/// `Serialize`-only by design: round-tripping authoritative state through
/// serde would let a stale on-disk value overwrite a value the runner just
/// computed. The struct is `Serialize` because Phase 7's CLI `--json` output
/// emits these rows directly.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TerminalRow {
    /// Intent identifier (REQ-STATE-5a).
    pub intent_id: u64,
    /// Directory name (first half of the natural key).
    pub dir_name: String,
    /// Filename (second half of the natural key).
    pub filename: String,
    /// Terminal state the row landed in.
    pub state: TerminalState,
    /// SHA-256 lowercase hex of the intent file at last processing attempt
    /// (REQ-STATE-7, REQ-RESPONSE-12).
    pub content_hash: String,
    /// Wall-clock time of the `pending → in_progress` transition. None if the
    /// row never reached `in_progress`.
    pub started_at: Option<DateTime<Utc>>,
    /// Wall-clock time of the `in_progress → terminal` transition.
    pub ended_at: Option<DateTime<Utc>>,
    /// Backend-error code for `Failed` rows; None for `Succeeded`/`Malformed`.
    pub error_code: Option<String>,
    /// Human-readable message for `Failed`/`Malformed` rows; None for `Succeeded`.
    pub error_message: Option<String>,
    /// Wall-clock time the state row was first inserted.
    pub created_at: DateTime<Utc>,
    /// Wall-clock time of the last state-changing UPDATE.
    pub updated_at: DateTime<Utc>,
}

// ---- INSERT and transitions ----

/// Insert a fresh `state` row at `state='pending'`.
///
/// `created_at` and `updated_at` are both stamped with `now`. `started_at`,
/// `ended_at`, `error_code`, `error_message` are NULL.
///
/// PK conflicts (i.e., a state row already exists for this `intent_id`)
/// surface as [`StateError::Sqlite`]; the [`super`]-level `StateManager`
/// (Phase 6) is responsible for the lookup-first guard that avoids them per
/// REQ-STATE-10a.
///
/// # Errors
///
/// - [`StateError::Sqlite`] for any rusqlite failure, including the PK
///   conflict described above.
#[allow(dead_code)] // wired up by Phase 6 StateManager; tests exercise it now
pub(crate) fn insert_pending(
    conn: &Connection,
    intent_id: u64,
    content_hash: &str,
    now: DateTime<Utc>,
) -> Result<(), StateError> {
    let id_signed = intent_id_to_signed(intent_id)?;
    let now_str = now.to_rfc3339_opts(SecondsFormat::Secs, true);
    conn.execute(
        "INSERT INTO state \
         (intent_id, state, content_hash, started_at, ended_at, \
          error_code, error_message, created_at, updated_at) \
         VALUES (?1, 'pending', ?2, NULL, NULL, NULL, NULL, ?3, ?3)",
        params![id_signed, content_hash, now_str],
    )?;
    Ok(())
}

/// Transition a state row from `pending` to `in_progress`.
///
/// REQ-STATE-10 (per-transition transactions) + REQ-STATE-10b
/// (zero-rows-affected discrimination). The function opens an `IMMEDIATE`
/// transaction so the UPDATE and the discriminating SELECT see a consistent
/// snapshot, then:
///
/// 1. UPDATE the row WHERE `state='pending'`.
/// 2. If exactly one row was updated: commit and return [`TransitionOutcome::Applied`].
/// 3. If zero rows were updated, follow up with a SELECT on the same
///    transaction:
///    - Row absent → commit, return [`TransitionOutcome::OperatorClear`]. The
///      operator deleted the row via `state clear` mid-dispatch
///      (REQ-STATE-10b); the caller must surface this as a cancel signal.
///    - Row present in a non-`pending` state → commit, return
///      [`TransitionOutcome::Stale`]. Per REQ-RUNNER-19 per-dir workers are
///      serial, so this indicates an invariant violation worth a warn-level
///      log.
///    - Row present in `pending` → see note below; commit and return
///      [`TransitionOutcome::Stale`].
/// 4. If more than one row was updated: impossible (the PK is unique). Surface
///    as [`StateError::Sqlite`] with a `StatementChangedRows` payload.
///
/// The "row present in `pending` after a zero-rows UPDATE" branch is
/// theoretically unreachable: the UPDATE's WHERE clause matches `pending`, so
/// finding `pending` afterward in the same transaction would require an
/// intervening writer with higher isolation than `IMMEDIATE` permits. If it
/// does fire, it means the `SQLite` isolation guarantees this code relies on
/// have been violated; surfacing as `Stale { observed: "pending" }` is the
/// cleanest path that does not panic.
///
/// # Errors
///
/// - [`StateError::Sqlite`] for any rusqlite failure including unexpected
///   `rows_affected` values.
/// - [`StateError::InvalidStateValue`] if the discriminating SELECT reads a
///   `state` column that does not match the documented enum.
#[allow(dead_code)] // wired up by Phase 6 StateManager; tests exercise it now
pub(crate) fn transition_to_in_progress(
    conn: &mut Connection,
    intent_id: u64,
    now: DateTime<Utc>,
) -> Result<TransitionOutcome, StateError> {
    let id_signed = intent_id_to_signed(intent_id)?;
    let now_str = now.to_rfc3339_opts(SecondsFormat::Secs, true);

    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let rows_affected = tx.execute(
        "UPDATE state \
         SET state = 'in_progress', started_at = ?1, updated_at = ?1 \
         WHERE intent_id = ?2 AND state = 'pending'",
        params![now_str, id_signed],
    )?;

    let outcome = match rows_affected {
        1 => TransitionOutcome::Applied,
        0 => discriminate_zero_rows(&tx, intent_id)?,
        n => {
            // The PK is unique; this branch is unreachable in a non-corrupt
            // DB. Surface as Sqlite so the runner exits with a clear error.
            return Err(StateError::Sqlite(rusqlite::Error::StatementChangedRows(n)));
        }
    };

    tx.commit()?;
    Ok(outcome)
}

/// Transition a state row from `in_progress` to a terminal state.
///
/// Same shape as [`transition_to_in_progress`]: BEGIN IMMEDIATE, UPDATE WHERE
/// `state='in_progress'`, on zero-rows-affected discriminate via a follow-up
/// SELECT. Error-column population per REQ-STATE-7:
///
/// - [`TerminalState::Succeeded`]: `error_code = NULL`, `error_message = NULL`.
/// - [`TerminalState::Failed`]: `error_code` = the `snake_case` spelling of
///   `error.code` (panics-via-`expect` if `error` is `None`, since a Failed
///   transition without a [`BackendError`] cannot describe what failed).
/// - [`TerminalState::Malformed`]: `error_code = NULL`; `error_message` is
///   populated from `error.message` if `error` is `Some`, NULL otherwise. The
///   caller is responsible for supplying a synthetic [`BackendError`] or for
///   accepting the NULL.
///
/// # Errors
///
/// - [`StateError::Sqlite`] for any rusqlite failure.
/// - [`StateError::InvalidStateValue`] from the discriminating SELECT.
///
/// # Panics
///
/// Panics if `terminal == TerminalState::Failed` and `error.is_none()`. The
/// caller is contract-bound to supply the [`BackendError`] alongside a
/// `Failed` outcome; calling without one indicates a bug in the runner's
/// dispatch loop.
#[allow(dead_code)] // wired up by Phase 6 StateManager; tests exercise it now
pub(crate) fn transition_to_terminal(
    conn: &mut Connection,
    intent_id: u64,
    terminal: TerminalState,
    error: Option<&BackendError>,
    now: DateTime<Utc>,
) -> Result<TransitionOutcome, StateError> {
    let id_signed = intent_id_to_signed(intent_id)?;
    let now_str = now.to_rfc3339_opts(SecondsFormat::Secs, true);

    let (error_code, error_message) = error_columns_for_terminal(terminal, error);

    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let rows_affected = tx.execute(
        "UPDATE state \
         SET state = ?1, ended_at = ?2, updated_at = ?2, \
             error_code = ?3, error_message = ?4 \
         WHERE intent_id = ?5 AND state = 'in_progress'",
        params![
            terminal.as_str(),
            now_str,
            error_code,
            error_message,
            id_signed,
        ],
    )?;

    let outcome = match rows_affected {
        1 => TransitionOutcome::Applied,
        0 => discriminate_zero_rows(&tx, intent_id)?,
        n => {
            return Err(StateError::Sqlite(rusqlite::Error::StatementChangedRows(n)));
        }
    };

    tx.commit()?;
    Ok(outcome)
}

/// Pick the `(error_code, error_message)` column values for a terminal write.
///
/// REQ-STATE-7: `error_code` is set on `Failed` only; `error_message` is set
/// on `Failed` and `Malformed`; `Succeeded` clears both.
fn error_columns_for_terminal(
    terminal: TerminalState,
    error: Option<&BackendError>,
) -> (Option<String>, Option<String>) {
    match terminal {
        TerminalState::Succeeded => (None, None),
        TerminalState::Failed => {
            let err = error.expect(
                "transition_to_terminal: Failed requires a BackendError (callers must provide one)",
            );
            (
                Some(backend_error_code_str(err.code).to_string()),
                Some(err.message.clone()),
            )
        }
        TerminalState::Malformed => (None, error.map(|e| e.message.clone())),
    }
}

/// Snake-case wire spelling for [`BackendErrorCode`].
///
/// `BackendErrorCode` already serializes via serde as `snake_case` (see
/// `backend::mod`'s test `backend_error_serializes_with_snake_case_codes`),
/// but pulling the spelling out of serde here would mean storage depends on
/// the JSON output format. Co-locate the storage spelling next to the column
/// it lands in.
const fn backend_error_code_str(code: BackendErrorCode) -> &'static str {
    match code {
        BackendErrorCode::Cancelled => "cancelled",
        BackendErrorCode::Timeout => "timeout",
        BackendErrorCode::Auth => "auth",
        BackendErrorCode::Transport => "transport",
        BackendErrorCode::Protocol => "protocol",
        BackendErrorCode::Internal => "internal",
    }
}

/// Run the discriminating SELECT after a zero-rows-affected UPDATE.
///
/// Inside the same transaction so the SELECT sees the same snapshot as the
/// UPDATE. Returns:
///
/// - [`TransitionOutcome::OperatorClear`] when the row is absent.
/// - [`TransitionOutcome::Stale`] (carrying the observed state) when the row
///   is present. The caller is expected to log `observed` at warn level so
///   the operator can distinguish "another worker raced us into a terminal
///   state" from "the caller invoked this helper from the wrong lifecycle
///   position."
///
/// The "expected" state the caller was matching on is intentionally not a
/// parameter of this function: the discriminator's contract is "tell me why
/// the UPDATE found nothing to update," and what the caller wanted is the
/// caller's concern. Pulling `expected` in only invited the
/// `let _ = expected;` discard pattern that swallowed the observed-state
/// context the audit flagged.
fn discriminate_zero_rows(
    tx: &rusqlite::Transaction<'_>,
    intent_id: u64,
) -> Result<TransitionOutcome, StateError> {
    let id_signed = intent_id_to_signed(intent_id)?;
    let observed: Option<String> = tx
        .query_row(
            "SELECT state FROM state WHERE intent_id = ?1",
            params![id_signed],
            |row| row.get::<_, String>(0),
        )
        .optional()?;

    match observed {
        None => Ok(TransitionOutcome::OperatorClear),
        Some(observed_state) => {
            // Sanity-check the value against the documented enum so a corrupt
            // string surfaces as InvalidStateValue rather than getting buried
            // as a Stale outcome.
            if !is_known_state(&observed_state) {
                return Err(StateError::InvalidStateValue {
                    intent_id,
                    value: observed_state,
                });
            }
            // We reach this branch only because rows_affected was zero.
            // Carry `observed_state` through so the caller can log it at warn
            // level. (Reaching here with observed_state matching the caller's
            // expected state requires an isolation violation; documenting the
            // observed value through Stale lets the operator see that.)
            Ok(TransitionOutcome::Stale {
                observed: observed_state,
            })
        }
    }
}

/// Whether `value` matches one of the documented enum spellings for the
/// `state.state` column. Matches the CHECK constraint in the v1 DDL.
fn is_known_state(value: &str) -> bool {
    matches!(
        value,
        "pending" | "in_progress" | "succeeded" | "failed" | "malformed"
    )
}

/// Convert a `u64` intent id to the `i64` `SQLite` uses for `INTEGER PRIMARY KEY`.
///
/// Mirrors the pattern in `intents.rs`: branches are unreachable for valid
/// intent ids (always non-negative, always within `i64::MAX`), so a failure
/// here implies caller corruption.
fn intent_id_to_signed(intent_id: u64) -> Result<i64, StateError> {
    i64::try_from(intent_id)
        .map_err(|_| StateError::Sqlite(rusqlite::Error::IntegralValueOutOfRange(0, i64::MAX)))
}

// ---- Listings ----

/// List all `intents` rows whose joined `state` row is `in_progress`.
///
/// Used by the recovery sweep at startup (REQ-STATE-9, REQ-RUNNER-11a). The
/// query joins on `intent_id` so the output is the natural-key shape the
/// sweep needs to materialize a "failed by recovery" response file.
///
/// # Errors
///
/// - [`StateError::Sqlite`] for any rusqlite failure.
/// - [`StateError::TimestampParse`] if `intents.created_at` cannot be parsed.
#[allow(dead_code)] // wired up by Phase 6 StateManager; tests exercise it now
pub(crate) fn list_in_progress(conn: &Connection) -> Result<Vec<IntentRow>, StateError> {
    list_intents_by_state(conn, "in_progress")
}

/// List all `intents` rows whose joined `state` row is `pending`.
///
/// Used by the orphaned-pending check at startup (REQ-RUNNER-12b).
///
/// # Errors
///
/// Same as [`list_in_progress`].
#[allow(dead_code)] // wired up by Phase 6 StateManager; tests exercise it now
pub(crate) fn list_pending(conn: &Connection) -> Result<Vec<IntentRow>, StateError> {
    list_intents_by_state(conn, "pending")
}

/// Internal: shared body for [`list_in_progress`] and [`list_pending`].
fn list_intents_by_state(conn: &Connection, want: &str) -> Result<Vec<IntentRow>, StateError> {
    let mut stmt = conn.prepare(
        "SELECT i.intent_id, i.dir_name, i.filename, i.created_at \
         FROM intents i \
         INNER JOIN state s ON s.intent_id = i.intent_id \
         WHERE s.state = ?1 \
         ORDER BY i.intent_id",
    )?;
    let rows = stmt.query_map(params![want], row_to_intent)?;
    let mut out = Vec::new();
    for row_result in rows {
        out.push(row_result??);
    }
    Ok(out)
}

/// List all rows in `dir_name` whose state is one of the three terminal
/// states (`succeeded`, `failed`, `malformed`).
///
/// Used by the stale-terminal sweep applied in plan 3 (REQ-RESPONSE-22a).
///
/// # Errors
///
/// - [`StateError::Sqlite`] for any rusqlite failure.
/// - [`StateError::TimestampParse`] if any timestamp cannot be parsed.
/// - [`StateError::InvalidStateValue`] if the joined `state.state` column
///   carries a value outside the terminal enum (the WHERE clause restricts
///   to terminal states, so this only fires on a corrupt CHECK).
#[allow(dead_code)] // wired up by Phase 6 StateManager; tests exercise it now
pub(crate) fn list_terminal_by_dir(
    conn: &Connection,
    dir_name: &str,
) -> Result<Vec<TerminalRow>, StateError> {
    let mut stmt = conn.prepare(
        "SELECT i.intent_id, i.dir_name, i.filename, \
                s.state, s.content_hash, s.started_at, s.ended_at, \
                s.error_code, s.error_message, s.created_at, s.updated_at \
         FROM intents i \
         INNER JOIN state s ON s.intent_id = i.intent_id \
         WHERE i.dir_name = ?1 \
           AND s.state IN ('succeeded','failed','malformed') \
         ORDER BY i.intent_id",
    )?;
    let rows = stmt.query_map(params![dir_name], row_to_terminal)?;
    let mut out = Vec::new();
    for row_result in rows {
        out.push(row_result??);
    }
    Ok(out)
}

// ---- Sweep helpers (plan step 7) ----

/// Sweep every `in_progress` row to `failed` with the supplied error fields.
///
/// REQ-STATE-9 and REQ-RESPONSE-21 (recovery sweep): called once at runner
/// startup before workers begin. Returns the rows that were transitioned so
/// the caller can iterate and finalize their response files.
///
/// All work happens in a single `IMMEDIATE` transaction:
///
/// 1. Acquire the write lock.
/// 2. SELECT the in-progress rows joined with `intents`.
/// 3. UPDATE every in-progress row to `failed` with the supplied
///    `error_code` / `error_message` and `ended_at = updated_at = now`.
/// 4. Commit.
///
/// # Errors
///
/// - [`StateError::Sqlite`] for any rusqlite failure.
/// - [`StateError::TimestampParse`] if any joined `intents.created_at` cannot
///   be parsed.
#[allow(dead_code)] // wired up by Phase 6 StateManager; tests exercise it now
pub(crate) fn sweep_in_progress_to_failed(
    conn: &mut Connection,
    error_code: &str,
    error_message: &str,
    now: DateTime<Utc>,
) -> Result<Vec<IntentRow>, StateError> {
    let now_str = now.to_rfc3339_opts(SecondsFormat::Secs, true);
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

    let rows = {
        let mut stmt = tx.prepare(
            "SELECT i.intent_id, i.dir_name, i.filename, i.created_at \
             FROM intents i \
             INNER JOIN state s ON s.intent_id = i.intent_id \
             WHERE s.state = 'in_progress' \
             ORDER BY i.intent_id",
        )?;
        let mapped = stmt.query_map([], row_to_intent)?;
        let mut collected = Vec::new();
        for row_result in mapped {
            collected.push(row_result??);
        }
        collected
    };

    let rows_affected = tx.execute(
        "UPDATE state \
         SET state = 'failed', \
             error_code = ?1, \
             error_message = ?2, \
             ended_at = ?3, \
             updated_at = ?3 \
         WHERE state = 'in_progress'",
        params![error_code, error_message, now_str],
    )?;

    // Inside the same IMMEDIATE transaction as the SELECT above; the bulk
    // UPDATE must transition the same row count we just enumerated.
    if rows_affected != rows.len() {
        return Err(StateError::Sqlite(rusqlite::Error::StatementChangedRows(
            rows_affected,
        )));
    }

    tx.commit()?;
    Ok(rows)
}

/// Sweep `pending` rows whose intent file is no longer present on disk.
///
/// `file_check` returns `true` when the file still exists; `false` triggers a
/// transition to `failed` with the supplied `error_code` / `error_message`.
/// The closure is the seam that keeps the filesystem out of this module:
/// callers in plan 5 supply a check that resolves `{dir_path}/{filename}`.
///
/// All work happens in a single `IMMEDIATE` transaction. The closure runs
/// inside that transaction and therefore inside the write lock. Callers
/// MUST keep `file_check` cheap — synchronous, no retries, no blocking I/O
/// beyond a single existence probe — to avoid holding the write lock under
/// concurrent load.
///
/// # Errors
///
/// - [`StateError::Sqlite`] for any rusqlite failure.
/// - [`StateError::TimestampParse`] if any joined `intents.created_at` cannot
///   be parsed.
#[allow(dead_code)] // wired up by Phase 6 StateManager; tests exercise it now
pub(crate) fn sweep_pending_with_missing_files<F>(
    conn: &mut Connection,
    error_code: &str,
    error_message: &str,
    now: DateTime<Utc>,
    file_check: F,
) -> Result<Vec<IntentRow>, StateError>
where
    F: Fn(&IntentRow) -> bool,
{
    let now_str = now.to_rfc3339_opts(SecondsFormat::Secs, true);
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

    let pending_rows = {
        let mut stmt = tx.prepare(
            "SELECT i.intent_id, i.dir_name, i.filename, i.created_at \
             FROM intents i \
             INNER JOIN state s ON s.intent_id = i.intent_id \
             WHERE s.state = 'pending' \
             ORDER BY i.intent_id",
        )?;
        let mapped = stmt.query_map([], row_to_intent)?;
        let mut collected = Vec::new();
        for row_result in mapped {
            collected.push(row_result??);
        }
        collected
    };

    let mut missing = Vec::new();
    for row in pending_rows {
        if !file_check(&row) {
            missing.push(row);
        }
    }

    if !missing.is_empty() {
        let mut stmt = tx.prepare(
            "UPDATE state \
             SET state = 'failed', \
                 error_code = ?1, \
                 error_message = ?2, \
                 ended_at = ?3, \
                 updated_at = ?3 \
             WHERE intent_id = ?4 AND state = 'pending'",
        )?;
        for row in &missing {
            let id_signed = intent_id_to_signed(row.intent_id)?;
            // Inside the same IMMEDIATE transaction as the SELECT above; rows == 1 must hold.
            let rows_affected =
                stmt.execute(params![error_code, error_message, now_str, id_signed])?;
            if rows_affected != 1 {
                return Err(StateError::Sqlite(rusqlite::Error::StatementChangedRows(
                    rows_affected,
                )));
            }
        }
    }

    tx.commit()?;
    Ok(missing)
}

// ---- Decoders ----

/// Decode an `(intent_id, dir_name, filename, created_at)` row into an
/// [`IntentRow`]. Mirrors the pattern in `intents.rs` — same outer/inner
/// `Result` shape so the timestamp-parse failure rides cleanly out of the
/// rusqlite-typed closure.
fn row_to_intent(row: &rusqlite::Row<'_>) -> rusqlite::Result<Result<IntentRow, StateError>> {
    let intent_id_signed: i64 = row.get(0)?;
    let dir_name: String = row.get(1)?;
    let filename: String = row.get(2)?;
    let created_raw: String = row.get(3)?;

    let Ok(intent_id) = u64::try_from(intent_id_signed) else {
        return Ok(Err(StateError::Sqlite(
            rusqlite::Error::IntegralValueOutOfRange(0, intent_id_signed),
        )));
    };

    let created_at = match parse_required_ts("created_at", created_raw) {
        Ok(v) => v,
        Err(e) => return Ok(Err(e)),
    };

    Ok(Ok(IntentRow {
        intent_id,
        dir_name,
        filename,
        created_at,
    }))
}

/// Decode a joined-row tuple into a [`TerminalRow`].
fn row_to_terminal(row: &rusqlite::Row<'_>) -> rusqlite::Result<Result<TerminalRow, StateError>> {
    let intent_id_signed: i64 = row.get(0)?;
    let dir_name: String = row.get(1)?;
    let filename: String = row.get(2)?;
    let state_raw: String = row.get(3)?;
    let content_hash: String = row.get(4)?;
    let started_at_raw: Option<String> = row.get(5)?;
    let ended_at_raw: Option<String> = row.get(6)?;
    let error_code: Option<String> = row.get(7)?;
    let error_message: Option<String> = row.get(8)?;
    let created_raw: String = row.get(9)?;
    let updated_raw: String = row.get(10)?;

    let Ok(intent_id) = u64::try_from(intent_id_signed) else {
        return Ok(Err(StateError::Sqlite(
            rusqlite::Error::IntegralValueOutOfRange(0, intent_id_signed),
        )));
    };

    let state = match state_raw.as_str() {
        "succeeded" => TerminalState::Succeeded,
        "failed" => TerminalState::Failed,
        "malformed" => TerminalState::Malformed,
        _ => {
            return Ok(Err(StateError::InvalidStateValue {
                intent_id,
                value: state_raw,
            }));
        }
    };

    let started_at = match parse_optional_ts("started_at", started_at_raw) {
        Ok(v) => v,
        Err(e) => return Ok(Err(e)),
    };
    let ended_at = match parse_optional_ts("ended_at", ended_at_raw) {
        Ok(v) => v,
        Err(e) => return Ok(Err(e)),
    };

    let created_at = match parse_required_ts("created_at", created_raw) {
        Ok(v) => v,
        Err(e) => return Ok(Err(e)),
    };
    let updated_at = match parse_required_ts("updated_at", updated_raw) {
        Ok(v) => v,
        Err(e) => return Ok(Err(e)),
    };

    Ok(Ok(TerminalRow {
        intent_id,
        dir_name,
        filename,
        state,
        content_hash,
        started_at,
        ended_at,
        error_code,
        error_message,
        created_at,
        updated_at,
    }))
}

/// Parse an `Option<String>` timestamp into `Option<DateTime<Utc>>`, mapping
/// a parse failure to [`StateError::TimestampParse`].
fn parse_optional_ts(
    column: &'static str,
    raw: Option<String>,
) -> Result<Option<DateTime<Utc>>, StateError> {
    raw.map(|s| parse_required_ts(column, s)).transpose()
}

/// Parse a required `String` timestamp into `DateTime<Utc>`, mapping a parse
/// failure to [`StateError::TimestampParse`]. The taken-by-value `raw` lets the
/// error path move the bad string into the variant without an extra clone.
fn parse_required_ts(column: &'static str, raw: String) -> Result<DateTime<Utc>, StateError> {
    match DateTime::parse_from_rfc3339(&raw) {
        Ok(parsed) => Ok(parsed.with_timezone(&Utc)),
        Err(source) => Err(StateError::TimestampParse {
            column,
            value: raw,
            source,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{BackendError, BackendErrorCode};
    use crate::state::{intents, StateDb};

    use chrono::TimeZone;
    use rusqlite::params;
    use tempfile::TempDir;

    /// Open a fresh DB through the public path. Pattern shared with `intents.rs`.
    fn fresh_db() -> (TempDir, StateDb) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("test.db");
        let db = StateDb::open(&path).expect("open");
        (dir, db)
    }

    fn fixed_ts() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 5, 9, 12, 0, 0).unwrap()
    }

    /// Insert an `intents` row + a fresh `pending` state row. Returns `intent_id`.
    fn seed_pending(db: &StateDb, dir_name: &str, filename: &str) -> u64 {
        let ts = fixed_ts();
        let id = intents::insert(db.conn(), dir_name, filename, ts).expect("insert intent");
        insert_pending(db.conn(), id, "deadbeef", ts).expect("insert pending");
        id
    }

    /// Read the raw `state` value for an `intent_id` (or `None` if absent).
    fn read_state(db: &StateDb, intent_id: u64) -> Option<String> {
        let id_signed = i64::try_from(intent_id).expect("signed");
        db.conn()
            .query_row(
                "SELECT state FROM state WHERE intent_id = ?1",
                params![id_signed],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .expect("query state")
    }

    /// Force the state column to an arbitrary value. Bypasses the CHECK
    /// constraint when the value is one of the documented enum spellings;
    /// values outside it are rejected by `SQLite`.
    fn force_state(db: &StateDb, intent_id: u64, value: &str) {
        let id_signed = i64::try_from(intent_id).expect("signed");
        db.conn()
            .execute(
                "UPDATE state SET state = ?1 WHERE intent_id = ?2",
                params![value, id_signed],
            )
            .expect("force state update");
    }

    fn delete_state(db: &StateDb, intent_id: u64) {
        let id_signed = i64::try_from(intent_id).expect("signed");
        db.conn()
            .execute("DELETE FROM state WHERE intent_id = ?1", params![id_signed])
            .expect("delete state");
    }

    // ---- insert_pending ----

    #[test]
    fn insert_pending_creates_row_with_pending_state() {
        let (_dir, db) = fresh_db();
        let id = intents::insert(db.conn(), "dirA", "x.md", fixed_ts()).expect("intent");
        insert_pending(db.conn(), id, "abc123", fixed_ts()).expect("insert pending");
        assert_eq!(read_state(&db, id).as_deref(), Some("pending"));

        // started_at/ended_at/error_* should all be NULL.
        let id_signed = i64::try_from(id).unwrap();
        let (started, ended, code, msg): (
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
        ) = db
            .conn()
            .query_row(
                "SELECT started_at, ended_at, error_code, error_message \
                 FROM state WHERE intent_id = ?1",
                params![id_signed],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .expect("read row");
        assert!(started.is_none());
        assert!(ended.is_none());
        assert!(code.is_none());
        assert!(msg.is_none());
    }

    // ---- transition_to_in_progress ----

    #[test]
    fn transition_to_in_progress_applied_when_pending_exists() {
        let (_dir, mut db) = fresh_db();
        let id = seed_pending(&db, "dirA", "a.md");
        let outcome = transition_to_in_progress(db.conn_mut(), id, fixed_ts()).expect("transition");
        assert_eq!(outcome, TransitionOutcome::Applied);
        assert_eq!(read_state(&db, id).as_deref(), Some("in_progress"));
    }

    #[test]
    fn transition_to_in_progress_operator_clear_when_row_absent() {
        let (_dir, mut db) = fresh_db();
        let id = seed_pending(&db, "dirA", "a.md");
        delete_state(&db, id);
        let outcome = transition_to_in_progress(db.conn_mut(), id, fixed_ts()).expect("transition");
        assert_eq!(outcome, TransitionOutcome::OperatorClear);
        // Row stays absent.
        assert!(read_state(&db, id).is_none());
    }

    #[test]
    fn transition_to_in_progress_stale_when_row_already_in_progress() {
        let (_dir, mut db) = fresh_db();
        let id = seed_pending(&db, "dirA", "a.md");
        // First call applies.
        let first = transition_to_in_progress(db.conn_mut(), id, fixed_ts()).expect("first");
        assert_eq!(first, TransitionOutcome::Applied);
        // Second call sees the row in `in_progress` → Stale.
        let second = transition_to_in_progress(db.conn_mut(), id, fixed_ts()).expect("second");
        assert_eq!(
            second,
            TransitionOutcome::Stale {
                observed: "in_progress".to_string()
            }
        );
    }

    #[test]
    fn transition_to_in_progress_stale_when_row_succeeded() {
        let (_dir, mut db) = fresh_db();
        let id = seed_pending(&db, "dirA", "a.md");
        force_state(&db, id, "succeeded");
        let outcome = transition_to_in_progress(db.conn_mut(), id, fixed_ts()).expect("transition");
        assert_eq!(
            outcome,
            TransitionOutcome::Stale {
                observed: "succeeded".to_string()
            }
        );
    }

    #[test]
    fn transition_to_in_progress_invalid_state_value_surfaces() {
        // CHECK constraint blocks an invalid value, so we can't write one
        // through the public path. Use a raw connection without FK/CHECK
        // enforcement: drop the state row and re-insert with a corrupt value
        // by temporarily disabling the constraint via PRAGMA. SQLite's
        // ignore_check_constraints pragma makes this hermetic.
        let (_dir, mut db) = fresh_db();
        let id = seed_pending(&db, "dirA", "a.md");

        // Disable CHECK enforcement on this connection only and write garbage.
        db.conn()
            .execute_batch("PRAGMA ignore_check_constraints = 1;")
            .expect("disable check");
        force_state(&db, id, "weird_state");
        db.conn()
            .execute_batch("PRAGMA ignore_check_constraints = 0;")
            .expect("re-enable check");

        let err = transition_to_in_progress(db.conn_mut(), id, fixed_ts())
            .expect_err("invalid state must error");
        match err {
            StateError::InvalidStateValue { intent_id, value } => {
                assert_eq!(intent_id, id);
                assert_eq!(value, "weird_state");
            }
            other => panic!("expected InvalidStateValue, got {other:?}"),
        }
    }

    // ---- transition_to_terminal ----

    #[test]
    fn transition_to_terminal_succeeded_clears_error_fields() {
        let (_dir, mut db) = fresh_db();
        let id = seed_pending(&db, "dirA", "a.md");
        transition_to_in_progress(db.conn_mut(), id, fixed_ts()).expect("in_progress");

        let outcome = transition_to_terminal(
            db.conn_mut(),
            id,
            TerminalState::Succeeded,
            None,
            fixed_ts(),
        )
        .expect("succeeded");
        assert_eq!(outcome, TransitionOutcome::Applied);

        let id_signed = i64::try_from(id).unwrap();
        let (state, code, msg, ended): (String, Option<String>, Option<String>, Option<String>) =
            db.conn()
                .query_row(
                    "SELECT state, error_code, error_message, ended_at \
                 FROM state WHERE intent_id = ?1",
                    params![id_signed],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .expect("read row");
        assert_eq!(state, "succeeded");
        assert!(code.is_none());
        assert!(msg.is_none());
        assert!(ended.is_some());
    }

    #[test]
    fn transition_to_terminal_failed_populates_error_code_and_message() {
        let (_dir, mut db) = fresh_db();
        let id = seed_pending(&db, "dirA", "a.md");
        transition_to_in_progress(db.conn_mut(), id, fixed_ts()).expect("in_progress");

        let err = BackendError::new(BackendErrorCode::Transport, "broken pipe", 250, true);
        let outcome = transition_to_terminal(
            db.conn_mut(),
            id,
            TerminalState::Failed,
            Some(&err),
            fixed_ts(),
        )
        .expect("failed");
        assert_eq!(outcome, TransitionOutcome::Applied);

        let id_signed = i64::try_from(id).unwrap();
        let (state, code, msg): (String, Option<String>, Option<String>) = db
            .conn()
            .query_row(
                "SELECT state, error_code, error_message FROM state WHERE intent_id = ?1",
                params![id_signed],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("read row");
        assert_eq!(state, "failed");
        assert_eq!(code.as_deref(), Some("transport"));
        assert_eq!(msg.as_deref(), Some("broken pipe"));
    }

    #[test]
    fn transition_to_terminal_malformed_populates_message_only() {
        let (_dir, mut db) = fresh_db();
        let id = seed_pending(&db, "dirA", "a.md");
        transition_to_in_progress(db.conn_mut(), id, fixed_ts()).expect("in_progress");

        let err = BackendError::new(BackendErrorCode::Protocol, "bad frontmatter", 5, false);
        let outcome = transition_to_terminal(
            db.conn_mut(),
            id,
            TerminalState::Malformed,
            Some(&err),
            fixed_ts(),
        )
        .expect("malformed");
        assert_eq!(outcome, TransitionOutcome::Applied);

        let id_signed = i64::try_from(id).unwrap();
        let (state, code, msg): (String, Option<String>, Option<String>) = db
            .conn()
            .query_row(
                "SELECT state, error_code, error_message FROM state WHERE intent_id = ?1",
                params![id_signed],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("read row");
        assert_eq!(state, "malformed");
        assert!(code.is_none(), "Malformed must not set error_code");
        assert_eq!(msg.as_deref(), Some("bad frontmatter"));
    }

    #[test]
    fn transition_to_terminal_malformed_without_error_leaves_message_null() {
        let (_dir, mut db) = fresh_db();
        let id = seed_pending(&db, "dirA", "a.md");
        transition_to_in_progress(db.conn_mut(), id, fixed_ts()).expect("in_progress");

        let outcome = transition_to_terminal(
            db.conn_mut(),
            id,
            TerminalState::Malformed,
            None,
            fixed_ts(),
        )
        .expect("malformed");
        assert_eq!(outcome, TransitionOutcome::Applied);

        let id_signed = i64::try_from(id).unwrap();
        let msg: Option<String> = db
            .conn()
            .query_row(
                "SELECT error_message FROM state WHERE intent_id = ?1",
                params![id_signed],
                |row| row.get(0),
            )
            .expect("read msg");
        assert!(msg.is_none());
    }

    #[test]
    fn transition_to_terminal_operator_clear_during_dispatch() {
        let (_dir, mut db) = fresh_db();
        let id = seed_pending(&db, "dirA", "a.md");
        transition_to_in_progress(db.conn_mut(), id, fixed_ts()).expect("in_progress");
        // Operator clears mid-dispatch.
        delete_state(&db, id);

        let err = BackendError::new(BackendErrorCode::Internal, "x", 0, false);
        let outcome = transition_to_terminal(
            db.conn_mut(),
            id,
            TerminalState::Failed,
            Some(&err),
            fixed_ts(),
        )
        .expect("transition");
        assert_eq!(outcome, TransitionOutcome::OperatorClear);
        assert!(read_state(&db, id).is_none());
    }

    #[test]
    fn transition_to_terminal_stale_when_row_pending() {
        let (_dir, mut db) = fresh_db();
        let id = seed_pending(&db, "dirA", "a.md");
        // Caller skipped the `pending → in_progress` step.

        let err = BackendError::new(BackendErrorCode::Internal, "x", 0, false);
        let outcome = transition_to_terminal(
            db.conn_mut(),
            id,
            TerminalState::Failed,
            Some(&err),
            fixed_ts(),
        )
        .expect("transition");
        assert_eq!(
            outcome,
            TransitionOutcome::Stale {
                observed: "pending".to_string()
            }
        );
        // Row stays in `pending`.
        assert_eq!(read_state(&db, id).as_deref(), Some("pending"));
    }

    #[test]
    fn backend_error_codes_round_trip_to_known_strings() {
        // Spot-check: every code variant maps to a non-empty snake_case string.
        let cases = [
            (BackendErrorCode::Cancelled, "cancelled"),
            (BackendErrorCode::Timeout, "timeout"),
            (BackendErrorCode::Auth, "auth"),
            (BackendErrorCode::Transport, "transport"),
            (BackendErrorCode::Protocol, "protocol"),
            (BackendErrorCode::Internal, "internal"),
        ];
        for (code, want) in cases {
            assert_eq!(backend_error_code_str(code), want);
        }
    }

    // ---- Listings ----

    #[test]
    fn list_in_progress_returns_empty_on_fresh_db() {
        let (_dir, db) = fresh_db();
        let rows = list_in_progress(db.conn()).expect("list");
        assert!(rows.is_empty());
    }

    #[test]
    fn list_in_progress_returns_only_in_progress_rows() {
        let (_dir, mut db) = fresh_db();
        let id_pending = seed_pending(&db, "dirA", "pending.md");
        let id_in_prog = seed_pending(&db, "dirA", "running.md");
        let id_succeed = seed_pending(&db, "dirA", "ok.md");
        let id_failed = seed_pending(&db, "dirA", "broke.md");

        transition_to_in_progress(db.conn_mut(), id_in_prog, fixed_ts()).expect("ip");
        force_state(&db, id_succeed, "succeeded");
        force_state(&db, id_failed, "failed");

        let rows = list_in_progress(db.conn()).expect("list");
        let ids: Vec<u64> = rows.iter().map(|r| r.intent_id).collect();
        assert_eq!(ids, vec![id_in_prog]);

        let _ = id_pending; // referenced for clarity even though not asserted.
    }

    #[test]
    fn list_pending_returns_only_pending_rows() {
        let (_dir, mut db) = fresh_db();
        let id_p1 = seed_pending(&db, "dirA", "p1.md");
        let id_p2 = seed_pending(&db, "dirA", "p2.md");
        let id_ip = seed_pending(&db, "dirA", "ip.md");
        transition_to_in_progress(db.conn_mut(), id_ip, fixed_ts()).expect("ip");

        let rows = list_pending(db.conn()).expect("list");
        let ids: Vec<u64> = rows.iter().map(|r| r.intent_id).collect();
        // Order is by intent_id ascending.
        assert_eq!(ids, vec![id_p1, id_p2]);
    }

    #[test]
    fn list_terminal_by_dir_filters_by_dir_and_state() {
        let (_dir, db) = fresh_db();
        // dirA: succeeded, failed, malformed, pending
        let id_a_succ = seed_pending(&db, "dirA", "succ.md");
        let id_a_fail = seed_pending(&db, "dirA", "fail.md");
        let id_a_malf = seed_pending(&db, "dirA", "malf.md");
        let _id_a_pend = seed_pending(&db, "dirA", "pending.md");
        force_state(&db, id_a_succ, "succeeded");
        force_state(&db, id_a_fail, "failed");
        force_state(&db, id_a_malf, "malformed");

        // dirB: a single succeeded row that must be excluded.
        let other_dir_id = seed_pending(&db, "dirB", "other.md");
        force_state(&db, other_dir_id, "succeeded");

        let rows = list_terminal_by_dir(db.conn(), "dirA").expect("list");
        let mut got: Vec<u64> = rows.iter().map(|r| r.intent_id).collect();
        got.sort_unstable();
        let mut expected = vec![id_a_succ, id_a_fail, id_a_malf];
        expected.sort_unstable();
        assert_eq!(got, expected);

        // States are decoded correctly.
        for row in rows {
            match row.intent_id {
                id if id == id_a_succ => assert_eq!(row.state, TerminalState::Succeeded),
                id if id == id_a_fail => assert_eq!(row.state, TerminalState::Failed),
                id if id == id_a_malf => assert_eq!(row.state, TerminalState::Malformed),
                other => panic!("unexpected intent_id {other}"),
            }
        }
    }

    // ---- Sweeps ----

    #[test]
    fn sweep_in_progress_to_failed_transitions_all_in_progress() {
        let (_dir, mut db) = fresh_db();
        let id_a = seed_pending(&db, "dirA", "a.md");
        let id_b = seed_pending(&db, "dirA", "b.md");
        transition_to_in_progress(db.conn_mut(), id_a, fixed_ts()).expect("ip a");
        transition_to_in_progress(db.conn_mut(), id_b, fixed_ts()).expect("ip b");

        let swept = sweep_in_progress_to_failed(
            db.conn_mut(),
            "internal",
            "recovered after restart",
            fixed_ts(),
        )
        .expect("sweep");
        let mut got: Vec<u64> = swept.iter().map(|r| r.intent_id).collect();
        got.sort_unstable();
        let mut expected = vec![id_a, id_b];
        expected.sort_unstable();
        assert_eq!(got, expected);

        // Both rows are now `failed` with the supplied error.
        for id in [id_a, id_b] {
            let id_signed = i64::try_from(id).unwrap();
            let (state, code, msg): (String, Option<String>, Option<String>) = db
                .conn()
                .query_row(
                    "SELECT state, error_code, error_message FROM state WHERE intent_id = ?1",
                    params![id_signed],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .expect("read");
            assert_eq!(state, "failed");
            assert_eq!(code.as_deref(), Some("internal"));
            assert_eq!(msg.as_deref(), Some("recovered after restart"));
        }
    }

    #[test]
    fn sweep_in_progress_to_failed_does_not_touch_other_states() {
        let (_dir, mut db) = fresh_db();
        let id_pending = seed_pending(&db, "dirA", "p.md");
        let id_succ = seed_pending(&db, "dirA", "s.md");
        let id_fail = seed_pending(&db, "dirA", "f.md");
        let id_malf = seed_pending(&db, "dirA", "m.md");
        let id_ip = seed_pending(&db, "dirA", "ip.md");
        force_state(&db, id_succ, "succeeded");
        force_state(&db, id_fail, "failed");
        force_state(&db, id_malf, "malformed");
        transition_to_in_progress(db.conn_mut(), id_ip, fixed_ts()).expect("ip");

        let swept =
            sweep_in_progress_to_failed(db.conn_mut(), "internal", "x", fixed_ts()).expect("sweep");
        let ids: Vec<u64> = swept.iter().map(|r| r.intent_id).collect();
        assert_eq!(ids, vec![id_ip]);

        assert_eq!(read_state(&db, id_pending).as_deref(), Some("pending"));
        assert_eq!(read_state(&db, id_succ).as_deref(), Some("succeeded"));
        // The pre-existing failed row should still be failed (not rewritten):
        // we don't re-stamp its error_message.
        let id_signed = i64::try_from(id_fail).unwrap();
        let msg: Option<String> = db
            .conn()
            .query_row(
                "SELECT error_message FROM state WHERE intent_id = ?1",
                params![id_signed],
                |row| row.get(0),
            )
            .expect("read");
        // The seed_pending leaves error_message NULL; the sweep targets
        // state='in_progress' and must not have touched this row.
        assert!(msg.is_none());
        assert_eq!(read_state(&db, id_malf).as_deref(), Some("malformed"));
    }

    #[test]
    fn sweep_pending_with_missing_files_only_transitions_filtered_rows() {
        let (_dir, mut db) = fresh_db();
        let id_present_1 = seed_pending(&db, "dirA", "present1.md");
        let id_missing = seed_pending(&db, "dirA", "missing.md");
        let id_present_2 = seed_pending(&db, "dirA", "present2.md");

        let swept = sweep_pending_with_missing_files(
            db.conn_mut(),
            "internal",
            "intent file no longer present",
            fixed_ts(),
            |row| row.filename != "missing.md",
        )
        .expect("sweep");
        let ids: Vec<u64> = swept.iter().map(|r| r.intent_id).collect();
        assert_eq!(ids, vec![id_missing]);

        assert_eq!(read_state(&db, id_present_1).as_deref(), Some("pending"));
        assert_eq!(read_state(&db, id_present_2).as_deref(), Some("pending"));
        assert_eq!(read_state(&db, id_missing).as_deref(), Some("failed"));
    }

    #[test]
    fn sweep_pending_with_missing_files_does_not_touch_in_progress() {
        let (_dir, mut db) = fresh_db();
        let pending_id = seed_pending(&db, "dirA", "p.md");
        let running_id = seed_pending(&db, "dirA", "ip.md");
        transition_to_in_progress(db.conn_mut(), running_id, fixed_ts()).expect("ip");

        // Closure says everything is missing — but only `pending` rows are eligible.
        let swept = sweep_pending_with_missing_files(
            db.conn_mut(),
            "internal",
            "gone",
            fixed_ts(),
            |_row| false,
        )
        .expect("sweep");
        let ids: Vec<u64> = swept.iter().map(|r| r.intent_id).collect();
        assert_eq!(ids, vec![pending_id]);

        // in_progress row is untouched.
        assert_eq!(read_state(&db, running_id).as_deref(), Some("in_progress"));
        // pending row is now failed.
        assert_eq!(read_state(&db, pending_id).as_deref(), Some("failed"));
    }

    #[test]
    fn sweep_pending_with_missing_files_returns_empty_when_all_present() {
        let (_dir, mut db) = fresh_db();
        let id_a = seed_pending(&db, "dirA", "a.md");
        let id_b = seed_pending(&db, "dirA", "b.md");

        let swept = sweep_pending_with_missing_files(
            db.conn_mut(),
            "internal",
            "n/a",
            fixed_ts(),
            |_row| true,
        )
        .expect("sweep");
        assert!(swept.is_empty());
        assert_eq!(read_state(&db, id_a).as_deref(), Some("pending"));
        assert_eq!(read_state(&db, id_b).as_deref(), Some("pending"));
    }

    #[test]
    fn timestamps_round_trip_in_seconds_z_format() {
        let (_dir, mut db) = fresh_db();
        let id = seed_pending(&db, "dirA", "a.md");
        transition_to_in_progress(db.conn_mut(), id, fixed_ts()).expect("ip");

        let id_signed = i64::try_from(id).unwrap();
        let started: String = db
            .conn()
            .query_row(
                "SELECT started_at FROM state WHERE intent_id = ?1",
                params![id_signed],
                |row| row.get(0),
            )
            .expect("read");
        assert!(started.ends_with('Z'), "expected Z suffix, got {started:?}");
        assert!(
            !started.contains('.'),
            "expected seconds precision, got {started:?}"
        );
    }

    // Phase 8 gap: TerminalState's Display impl (lines 63-64) is used by the
    // CLI's MarkFailedRefusedTerminal error message. This test exercises each
    // variant so the format-trait branch is reachable from coverage tools.
    #[test]
    fn terminal_state_display_renders_wire_spelling() {
        assert_eq!(format!("{}", TerminalState::Succeeded), "succeeded");
        assert_eq!(format!("{}", TerminalState::Failed), "failed");
        assert_eq!(format!("{}", TerminalState::Malformed), "malformed");
    }

    // Phase 8 gap: row_to_intent's TimestampParse branch (lines 641-650) is
    // unreachable from the production code path because every write goes
    // through the seconds-Z formatter. Drive it by corrupting
    // `intents.created_at` directly and confirming list_in_progress surfaces
    // a TimestampParse error rather than producing a row with garbage.
    #[test]
    fn list_in_progress_surfaces_timestamp_parse_for_corrupted_intents_created_at() {
        let (_dir, mut db) = fresh_db();
        let id = seed_pending(&db, "dirA", "a.md");
        transition_to_in_progress(db.conn_mut(), id, fixed_ts()).expect("ip");

        let id_signed = i64::try_from(id).expect("signed");
        // intents.created_at has no CHECK constraint; raw garbage lands.
        db.conn()
            .execute(
                "UPDATE intents SET created_at = ?1 WHERE intent_id = ?2",
                params!["not-a-timestamp", id_signed],
            )
            .expect("corrupt");

        let err = list_in_progress(db.conn()).expect_err("decoder must surface TimestampParse");
        match err {
            StateError::TimestampParse { column, value, .. } => {
                assert_eq!(column, "created_at");
                assert_eq!(value, "not-a-timestamp");
            }
            other => panic!("expected TimestampParse, got {other:?}"),
        }
    }

    // Phase 8 gap: row_to_terminal's TimestampParse branches (lines 701-720)
    // similarly exercised by corrupting `state.created_at` and routing through
    // list_terminal_by_dir.
    #[test]
    fn list_terminal_by_dir_surfaces_timestamp_parse_for_corrupted_state_created_at() {
        let (_dir, mut db) = fresh_db();
        let id = seed_pending(&db, "dirA", "a.md");
        transition_to_in_progress(db.conn_mut(), id, fixed_ts()).expect("ip");
        transition_to_terminal(
            db.conn_mut(),
            id,
            TerminalState::Succeeded,
            None,
            fixed_ts(),
        )
        .expect("terminal");

        let id_signed = i64::try_from(id).expect("signed");
        db.conn()
            .execute(
                "UPDATE state SET created_at = ?1 WHERE intent_id = ?2",
                params!["not-a-timestamp", id_signed],
            )
            .expect("corrupt");

        let err = list_terminal_by_dir(db.conn(), "dirA")
            .expect_err("decoder must surface TimestampParse");
        match err {
            StateError::TimestampParse { column, value, .. } => {
                assert_eq!(column, "created_at");
                assert_eq!(value, "not-a-timestamp");
            }
            other => panic!("expected TimestampParse, got {other:?}"),
        }
    }
}
