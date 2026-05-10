//! `state` and `db` CLI handlers (REQ-STATE-12, REQ-STATE-13, REQ-STATE-14).
//!
//! This module owns:
//!
//! - The clap subcommand enums [`StateCommand`] and [`DbCommand`].
//! - The dispatch entry points [`run_state`] and [`run_db`] (called from
//!   `src/main.rs`). Both load a config (using the temporary stub loader
//!   below), open a [`StateManager`], perform one operation, and let the
//!   manager drop on return so the DB lock is released (REQ-STATE-13).
//! - Pure formatters ([`format_list_row_tabular`], [`format_list_row_json`],
//!   [`format_show_row`]) so the output shape is testable without spinning up
//!   a real DB.
//!
//! The query helpers ([`query_list`], [`query_show`], [`clear_state_row`],
//! [`mark_state_failed`]) live here too rather than in `state_table.rs`
//! because their shape (joined rows, CLI-specific output structs) is dictated
//! by the CLI and is not used by the runner's hot path. They take a borrowed
//! [`rusqlite::Connection`]; [`StateManager`] wraps them in its async lock.

use std::io::Write;
use std::path::Path;

use chrono::{DateTime, SecondsFormat, Utc};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::Serialize;

use crate::state::state_table::TerminalState;
use crate::state::{schema, StateError, StateManager};

// ---- clap structs ------------------------------------------------------

/// Subcommands under `commission-runner state`.
///
/// The naming and arg shapes mirror REQ-STATE-12. Identifier-bearing fields
/// use `#[arg(value_name = "...")]` so clap's auto-generated help reads the
/// same as the spec's positional shape.
#[derive(Debug, clap::Subcommand)]
pub enum StateCommand {
    /// List records, optionally filtered by `--dir` and/or `--state`.
    /// Output is tabular (tab-separated, no header) by default; `--json`
    /// emits one JSON object per line.
    List {
        /// Restrict output to rows whose `dir_name` matches exactly.
        #[arg(long)]
        dir: Option<String>,
        /// Restrict output to rows whose `state` matches the given wire
        /// spelling (`pending`, `in_progress`, `succeeded`, `failed`,
        /// `malformed`).
        #[arg(long)]
        state: Option<String>,
        /// Emit one JSON object per line instead of tab-separated columns.
        #[arg(long)]
        json: bool,
    },

    /// Print the `intent_id` for a `(dir_name, filename)` natural key.
    /// Exits non-zero with a stderr message when no match exists.
    Lookup {
        /// Directory the intent file lives in.
        #[arg(value_name = "DIR_NAME")]
        dir_name: String,
        /// Intent filename within `dir_name`.
        #[arg(value_name = "FILENAME")]
        filename: String,
    },

    /// Print a single record's full field set keyed by `intent_id`.
    Show {
        /// Intent identifier (REQ-STATE-5a).
        #[arg(value_name = "INTENT_ID")]
        intent_id: u64,
    },

    /// Delete the `state` row only; the `intents` row is preserved
    /// (REQ-STATE-12 clear semantics). `--force` is required to clear a row
    /// in `in_progress`.
    Clear {
        /// Intent identifier (REQ-STATE-5a).
        #[arg(value_name = "INTENT_ID")]
        intent_id: u64,
        /// Bypass the `in_progress` safety check.
        #[arg(long)]
        force: bool,
    },

    /// Mark a record as `failed` with an operator-supplied message.
    /// Refuses on terminal records (`succeeded`/`failed`/`malformed`); no
    /// `--force` override is available per REQ-STATE-12, so the field is
    /// not exposed (a documented no-op would be a UX trap that mirrors
    /// `state clear --force`).
    MarkFailed {
        /// Intent identifier (REQ-STATE-5a).
        #[arg(value_name = "INTENT_ID")]
        intent_id: u64,
        /// Human-readable message stored in `error_message`.
        #[arg(long)]
        message: Option<String>,
    },
}

/// Subcommands under `commission-runner db`.
#[derive(Debug, clap::Subcommand)]
pub enum DbCommand {
    /// Print the current schema version (the highest row in
    /// `schema_migrations`) as a plain integer.
    Version,
}

// ---- public output rows ------------------------------------------------

/// Flat row emitted by `state list`. Shape is dictated by REQ-STATE-12: the
/// minimum natural-key + lifecycle columns an operator needs to grep/awk.
///
/// `Serialize`-only to mirror the same rationale that keeps
/// [`crate::state::IntentRow`] non-`Deserialize`: round-tripping authoritative
/// state through serde would let stale on-disk values overwrite values the
/// runner just computed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ListRow {
    /// Intent identifier (REQ-STATE-5a).
    pub intent_id: u64,
    /// Directory name (first half of the natural key).
    pub dir_name: String,
    /// Filename (second half of the natural key).
    pub filename: String,
    /// Wire spelling of the `state` column. Stored as a string rather than
    /// a typed enum so values cleared by an operator (no state row) are
    /// representable as `None` without a sentinel.
    pub state: Option<String>,
    /// Wall-clock time of the `pending → in_progress` transition.
    pub started_at: Option<DateTime<Utc>>,
    /// Wall-clock time of the `in_progress → terminal` transition.
    pub ended_at: Option<DateTime<Utc>>,
}

/// Full record emitted by `state show`. Carries every CLI-visible field on
/// both the `intents` and `state` rows.
///
/// When the `intents` row exists but the `state` row was cleared, all the
/// state-shaped fields are `None` so the CLI can render "intent present,
/// state cleared" without a sentinel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ShowRow {
    /// Intent identifier (REQ-STATE-5a).
    pub intent_id: u64,
    /// Directory name (first half of the natural key).
    pub dir_name: String,
    /// Filename (second half of the natural key).
    pub filename: String,
    /// Time the `intents` row was first inserted.
    pub intent_created_at: DateTime<Utc>,
    /// Wire spelling of the `state` column. `None` when the state row was
    /// cleared.
    pub state: Option<String>,
    /// SHA-256 lowercase hex of the intent file at last processing.
    pub content_hash: Option<String>,
    /// Time the `pending → in_progress` transition committed.
    pub started_at: Option<DateTime<Utc>>,
    /// Time the `in_progress → terminal` transition committed.
    pub ended_at: Option<DateTime<Utc>>,
    /// Backend-error code on `failed` rows.
    pub error_code: Option<String>,
    /// Operator- or backend-supplied message on `failed`/`malformed` rows.
    pub error_message: Option<String>,
    /// Time the state row was first inserted.
    pub state_created_at: Option<DateTime<Utc>>,
    /// Time of the last state-changing UPDATE.
    pub state_updated_at: Option<DateTime<Utc>>,
}

// ---- config loader ----------------------------------------------------

/// Resolve the `--config` arg into a manager. Centralized so both `run_state`
/// and `run_db` agree on the precondition (config supplied → loaded → manager
/// opened) before they branch on subcommand.
///
/// The loader goes through [`crate::config::load`], which runs the full
/// parse + interpolation + validation pipeline. A `claude-sdk` backend is
/// not required for these subcommands (the CLI never instantiates a backend
/// from the config), so we use the empty registry returned by
/// [`crate::backend::registry::default_with_backends`]. Configs that
/// register a `[[intent_dirs]]` block whose `backend = "claude-sdk"` will
/// fail validation here; that's acceptable for the v1 CLI surface — plan 6
/// populates the registry, at which point CLI dispatch picks up the new
/// selectors automatically.
///
/// Multi-line `Display` from [`crate::config::ConfigError`] feeds the
/// `message` field of [`StateError::ConfigLoad`]. Operators reading the
/// CLI's stderr see one or more lines describing the validation failure
/// instead of the previous one-liner.
fn open_manager_from_config(config_path: Option<&Path>) -> Result<StateManager, StateError> {
    let path = config_path.ok_or(StateError::ConfigPathRequired)?;
    let registry = crate::backend::registry::default_with_backends();
    let cfg = crate::config::load(path, &registry).map_err(|e| StateError::ConfigLoad {
        path: path.to_path_buf(),
        message: format!("{e}"),
    })?;
    StateManager::open(&cfg.globals.state_db_path)
}

// ---- dispatch ----------------------------------------------------------

/// Dispatch a `state` subcommand against a config-loaded DB.
///
/// `out` is the writer the handler renders to (stdout in production, a `Vec`
/// in tests). The function returns once the subcommand finishes; the
/// internal [`StateManager`] is dropped on return so the DB connection is
/// released (REQ-STATE-13).
///
/// # Errors
///
/// - [`StateError::ConfigPathRequired`] when `config_path` is `None`.
/// - [`StateError::ConfigLoad`] when the config file is unreadable or
///   malformed.
/// - Any [`StateError`] variant raised by the dispatched subcommand. The
///   binary maps these to a non-zero exit; no error variant is silently
///   swallowed.
pub async fn run_state<W: Write>(
    cmd: StateCommand,
    config_path: Option<&Path>,
    out: &mut W,
) -> Result<(), StateError> {
    let manager = open_manager_from_config(config_path)?;
    run_state_with_manager(&manager, cmd, out).await
}

/// Dispatch a `db` subcommand against a config-loaded DB. Same contract as
/// [`run_state`].
///
/// # Errors
///
/// Same as [`run_state`].
pub async fn run_db<W: Write>(
    cmd: DbCommand,
    config_path: Option<&Path>,
    out: &mut W,
) -> Result<(), StateError> {
    let manager = open_manager_from_config(config_path)?;
    run_db_with_manager(&manager, cmd, out).await
}

/// Write a single line to `out`. Returns `Ok(true)` on success, `Ok(false)` if
/// the writer hit `BrokenPipe` (operator piped through `head -1`, which is a
/// graceful exit, not an error), and `Err(StateError::Io)` for any other I/O
/// failure (e.g., `disk full`). Centralizes the `BrokenPipe` discrimination so
/// every dispatch site agrees on the policy.
fn write_or_pipe<W: Write>(out: &mut W, line: &str) -> Result<bool, StateError> {
    use std::io::ErrorKind;
    match writeln!(out, "{line}") {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == ErrorKind::BrokenPipe => Ok(false),
        Err(e) => Err(StateError::Io(e)),
    }
}

/// Same contract as [`write_or_pipe`] for non-newline writes (the show row's
/// rendered block already carries its own trailing newlines).
fn write_block_or_pipe<W: Write>(out: &mut W, block: &str) -> Result<bool, StateError> {
    use std::io::ErrorKind;
    match write!(out, "{block}") {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == ErrorKind::BrokenPipe => Ok(false),
        Err(e) => Err(StateError::Io(e)),
    }
}

/// Dispatch against an already-opened manager. Lets tests share a manager
/// across multiple subcommand invocations without re-loading the config.
async fn run_state_with_manager<W: Write>(
    manager: &StateManager,
    cmd: StateCommand,
    out: &mut W,
) -> Result<(), StateError> {
    match cmd {
        StateCommand::List { dir, state, json } => {
            let dir_filter = dir.as_deref();
            let state_filter = state.as_deref();
            if let Some(value) = state_filter {
                if !is_known_state_filter(value) {
                    return Err(StateError::UnknownStateFilter {
                        value: value.to_string(),
                    });
                }
            }
            let rows = manager.list(dir_filter, state_filter).await?;
            for row in &rows {
                let line = if json {
                    // ListRow serialization is infallible: no maps with
                    // non-string keys, no NaN. Surface the impossibility in
                    // the panic message rather than fold through an
                    // unrelated typed error.
                    format_list_row_json(row).unwrap_or_else(|e| {
                        unreachable!(
                            "ListRow serialization is infallible: \
                             no maps with non-string keys, no NaN. Got: {e}"
                        )
                    })
                } else {
                    format_list_row_tabular(row)
                };
                if !write_or_pipe(out, &line)? {
                    return Ok(());
                }
            }
            Ok(())
        }
        StateCommand::Lookup { dir_name, filename } => {
            let hit = manager.lookup_natural_key(&dir_name, &filename).await?;
            match hit {
                None => Err(StateError::NaturalKeyNotFound { dir_name, filename }),
                Some(intent_id) => {
                    let _ = write_or_pipe(out, &format!("{intent_id}"))?;
                    Ok(())
                }
            }
        }
        StateCommand::Show { intent_id } => {
            let row = manager.show(intent_id).await?;
            match row {
                None => Err(StateError::IntentNotFound { intent_id }),
                Some(row) => {
                    let _ = write_block_or_pipe(out, &format_show_row(&row))?;
                    Ok(())
                }
            }
        }
        StateCommand::Clear { intent_id, force } => {
            manager.clear(intent_id, force).await?;
            let _ = write_or_pipe(out, &format!("cleared intent_id {intent_id}"))?;
            Ok(())
        }
        StateCommand::MarkFailed { intent_id, message } => {
            manager.mark_failed(intent_id, message.as_deref()).await?;
            let _ = write_or_pipe(out, &format!("marked intent_id {intent_id} as failed"))?;
            Ok(())
        }
    }
}

/// `db`-side analogue of [`run_state_with_manager`].
async fn run_db_with_manager<W: Write>(
    manager: &StateManager,
    cmd: DbCommand,
    out: &mut W,
) -> Result<(), StateError> {
    match cmd {
        DbCommand::Version => {
            let v = manager.schema_version().await?;
            let _ = write_or_pipe(out, &format!("{v}"))?;
            Ok(())
        }
    }
}

// ---- formatters --------------------------------------------------------

/// Tab-separated rendering of a [`ListRow`].
///
/// Stable column order: `intent_id`, `dir_name`, `filename`, `state`,
/// `started_at`, `ended_at`. NULL columns render as the empty string. No
/// header is emitted; `state list` is intended for grep/awk pipelines, not
/// human-only consumption.
#[must_use]
pub fn format_list_row_tabular(row: &ListRow) -> String {
    let state = row.state.as_deref().unwrap_or("");
    let started = row
        .started_at
        .map(|t| t.to_rfc3339_opts(SecondsFormat::Secs, true))
        .unwrap_or_default();
    let ended = row
        .ended_at
        .map(|t| t.to_rfc3339_opts(SecondsFormat::Secs, true))
        .unwrap_or_default();
    format!(
        "{}\t{}\t{}\t{}\t{}\t{}",
        row.intent_id, row.dir_name, row.filename, state, started, ended,
    )
}

/// One-line JSON rendering of a [`ListRow`] (NDJSON, no trailing newline).
///
/// # Errors
///
/// Returns the [`serde_json::Error`] from `serde_json::to_string`. The shape
/// of [`ListRow`] cannot trigger a runtime serialization error in practice
/// (no Maps with non-string keys, no NaN), so the error path is included for
/// API completeness, not because callers need to recover.
pub fn format_list_row_json(row: &ListRow) -> Result<String, serde_json::Error> {
    serde_json::to_string(row)
}

/// Multi-line key/value rendering of a [`ShowRow`] for `state show`.
///
/// One field per line, `key: value` separated by `: `. Missing values render
/// as the empty string after the colon, mirroring the tabular list format.
#[must_use]
pub fn format_show_row(row: &ShowRow) -> String {
    use std::fmt::Write as _;

    fn opt_ts(value: Option<DateTime<Utc>>) -> String {
        value
            .map(|t| t.to_rfc3339_opts(SecondsFormat::Secs, true))
            .unwrap_or_default()
    }
    let intent_created = row
        .intent_created_at
        .to_rfc3339_opts(SecondsFormat::Secs, true);
    let state = row.state.as_deref().unwrap_or("");
    let content_hash = row.content_hash.as_deref().unwrap_or("");
    let error_code = row.error_code.as_deref().unwrap_or("");
    let error_message = row.error_message.as_deref().unwrap_or("");

    let mut out = String::new();
    // `write!` to a String returns Result for API symmetry with io::Write,
    // but the underlying impl is infallible. The lint requires this shape
    // over `push_str(&format!(...))` because it avoids a temporary allocation.
    let _ = writeln!(out, "intent_id: {}", row.intent_id);
    let _ = writeln!(out, "dir_name: {}", row.dir_name);
    let _ = writeln!(out, "filename: {}", row.filename);
    let _ = writeln!(out, "intent_created_at: {intent_created}");
    let _ = writeln!(out, "state: {state}");
    let _ = writeln!(out, "content_hash: {content_hash}");
    let _ = writeln!(out, "started_at: {}", opt_ts(row.started_at));
    let _ = writeln!(out, "ended_at: {}", opt_ts(row.ended_at));
    let _ = writeln!(out, "error_code: {error_code}");
    let _ = writeln!(out, "error_message: {error_message}");
    let _ = writeln!(out, "state_created_at: {}", opt_ts(row.state_created_at));
    let _ = writeln!(out, "state_updated_at: {}", opt_ts(row.state_updated_at));
    out
}

// ---- DB helpers (called from StateManager methods) ---------------------

/// Return whether `value` is one of the documented `state` wire spellings.
fn is_known_state_filter(value: &str) -> bool {
    matches!(
        value,
        "pending" | "in_progress" | "succeeded" | "failed" | "malformed"
    )
}

/// Underlying SELECT for `state list`. Builds the WHERE clause from the
/// optional filters, executes the join, and decodes into [`ListRow`].
pub(crate) fn query_list(
    conn: &Connection,
    dir_filter: Option<&str>,
    state_filter: Option<&str>,
) -> Result<Vec<ListRow>, StateError> {
    let mut sql = String::from(
        "SELECT i.intent_id, i.dir_name, i.filename, \
                s.state, s.started_at, s.ended_at \
         FROM intents i \
         LEFT JOIN state s ON s.intent_id = i.intent_id",
    );
    let mut clauses: Vec<&str> = Vec::new();
    if dir_filter.is_some() {
        clauses.push("i.dir_name = ?1");
    }
    if state_filter.is_some() {
        // Index in the params list depends on whether dir_filter is set.
        if dir_filter.is_some() {
            clauses.push("s.state = ?2");
        } else {
            clauses.push("s.state = ?1");
        }
    }
    if !clauses.is_empty() {
        sql.push_str(" WHERE ");
        sql.push_str(&clauses.join(" AND "));
    }
    sql.push_str(" ORDER BY i.intent_id");

    let mut stmt = conn.prepare(&sql)?;
    let rows = match (dir_filter, state_filter) {
        (Some(d), Some(s)) => stmt.query_map(params![d, s], decode_list_row)?,
        (Some(d), None) => stmt.query_map(params![d], decode_list_row)?,
        (None, Some(s)) => stmt.query_map(params![s], decode_list_row)?,
        (None, None) => stmt.query_map([], decode_list_row)?,
    };
    let mut out = Vec::new();
    for row_result in rows {
        out.push(row_result??);
    }
    Ok(out)
}

/// Underlying SELECT for `state show`. Returns `None` when no `intents` row
/// matches; otherwise returns the joined record. When the `intents` row
/// exists but the `state` row was cleared, the state-shaped fields are
/// `None`.
pub(crate) fn query_show(conn: &Connection, intent_id: u64) -> Result<Option<ShowRow>, StateError> {
    let id_signed = i64::try_from(intent_id)
        .map_err(|_| StateError::Sqlite(rusqlite::Error::IntegralValueOutOfRange(0, i64::MAX)))?;
    let raw = conn
        .query_row(
            "SELECT i.intent_id, i.dir_name, i.filename, i.created_at, \
                    s.state, s.content_hash, s.started_at, s.ended_at, \
                    s.error_code, s.error_message, s.created_at, s.updated_at \
             FROM intents i \
             LEFT JOIN state s ON s.intent_id = i.intent_id \
             WHERE i.intent_id = ?1",
            params![id_signed],
            decode_show_row,
        )
        .optional()?;
    raw.transpose()
}

/// DELETE the state row for `intent_id`. Refuses on `in_progress` without
/// `force`. Single transaction (REQ-STATE-13).
pub(crate) fn clear_state_row(
    conn: &mut Connection,
    intent_id: u64,
    force: bool,
) -> Result<(), StateError> {
    let id_signed = i64::try_from(intent_id)
        .map_err(|_| StateError::Sqlite(rusqlite::Error::IntegralValueOutOfRange(0, i64::MAX)))?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

    // Check the intents row exists. Without it, the clear is a no-op and
    // surfaces as IntentNotFound instead of a silent zero-rows DELETE.
    let intent_present: Option<i64> = tx
        .query_row(
            "SELECT 1 FROM intents WHERE intent_id = ?1",
            params![id_signed],
            |r| r.get::<_, i64>(0),
        )
        .optional()?;
    if intent_present.is_none() {
        return Err(StateError::IntentNotFound { intent_id });
    }

    // Read the state-row state (if any) so we can apply the in_progress
    // refusal before committing.
    let state_value: Option<String> = tx
        .query_row(
            "SELECT state FROM state WHERE intent_id = ?1",
            params![id_signed],
            |r| r.get::<_, String>(0),
        )
        .optional()?;
    if let Some(ref s) = state_value {
        if !is_known_state_filter(s) {
            return Err(StateError::InvalidStateValue {
                intent_id,
                value: s.clone(),
            });
        }
        if s == "in_progress" && !force {
            return Err(StateError::ClearRefusedInProgress { intent_id });
        }
    }
    // If the state row is absent, the DELETE is a no-op; surface success
    // anyway so a clear-after-clear is idempotent.
    if state_value.is_some() {
        let rows = tx.execute("DELETE FROM state WHERE intent_id = ?1", params![id_signed])?;
        // REQ-STATE-10b: SELECT-then-DELETE inside IMMEDIATE guarantees rows == 1; assert to catch future-refactor regressions.
        if rows != 1 {
            return Err(StateError::Sqlite(rusqlite::Error::StatementChangedRows(
                rows,
            )));
        }
    }
    tx.commit()?;
    Ok(())
}

/// UPDATE the state row to `failed` with an operator-supplied message.
/// Refuses on terminal records. Single transaction.
pub(crate) fn mark_state_failed(
    conn: &mut Connection,
    intent_id: u64,
    message: Option<&str>,
    now: DateTime<Utc>,
) -> Result<(), StateError> {
    let id_signed = i64::try_from(intent_id)
        .map_err(|_| StateError::Sqlite(rusqlite::Error::IntegralValueOutOfRange(0, i64::MAX)))?;
    let now_str = now.to_rfc3339_opts(SecondsFormat::Secs, true);

    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

    // Confirm the intents row exists (so we can produce IntentNotFound rather
    // than a silent no-op UPDATE).
    let intent_present: Option<i64> = tx
        .query_row(
            "SELECT 1 FROM intents WHERE intent_id = ?1",
            params![id_signed],
            |r| r.get::<_, i64>(0),
        )
        .optional()?;
    if intent_present.is_none() {
        return Err(StateError::IntentNotFound { intent_id });
    }

    // Discriminate by the current state value. Distinguishes:
    // - state row absent → IntentNotFound (the intents row exists but the
    //   state was cleared; mark-failed has nothing to write to).
    // - terminal → MarkFailedRefusedTerminal (REQ-STATE-12 forbids override).
    // - pending / in_progress → eligible.
    let state_value: Option<String> = tx
        .query_row(
            "SELECT state FROM state WHERE intent_id = ?1",
            params![id_signed],
            |r| r.get::<_, String>(0),
        )
        .optional()?;
    let Some(state) = state_value else {
        return Err(StateError::IntentNotFound { intent_id });
    };
    match state.as_str() {
        "pending" | "in_progress" => {}
        "succeeded" => {
            return Err(StateError::MarkFailedRefusedTerminal {
                intent_id,
                current: TerminalState::Succeeded,
            })
        }
        "failed" => {
            return Err(StateError::MarkFailedRefusedTerminal {
                intent_id,
                current: TerminalState::Failed,
            })
        }
        "malformed" => {
            return Err(StateError::MarkFailedRefusedTerminal {
                intent_id,
                current: TerminalState::Malformed,
            })
        }
        other => {
            return Err(StateError::InvalidStateValue {
                intent_id,
                value: other.to_string(),
            })
        }
    }

    // error_code is hard-coded to "internal" (matches BackendErrorCode::Internal's
    // snake_case wire spelling). The failure is operator-driven; the runner has
    // no backend response to attribute it to.
    let rows = tx.execute(
        "UPDATE state \
         SET state = 'failed', \
             error_code = 'internal', \
             error_message = ?1, \
             ended_at = ?2, \
             updated_at = ?2 \
         WHERE intent_id = ?3",
        params![message, now_str, id_signed],
    )?;
    // REQ-STATE-10b: SELECT-then-UPDATE inside IMMEDIATE guarantees rows == 1; assert to catch future-refactor regressions.
    if rows != 1 {
        return Err(StateError::Sqlite(rusqlite::Error::StatementChangedRows(
            rows,
        )));
    }
    tx.commit()?;
    Ok(())
}

// ---- decoders ----------------------------------------------------------

fn decode_list_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Result<ListRow, StateError>> {
    let intent_id_signed: i64 = row.get(0)?;
    let dir_name: String = row.get(1)?;
    let filename: String = row.get(2)?;
    let state: Option<String> = row.get(3)?;
    let started_raw: Option<String> = row.get(4)?;
    let ended_raw: Option<String> = row.get(5)?;

    let Ok(intent_id) = u64::try_from(intent_id_signed) else {
        return Ok(Err(StateError::Sqlite(
            rusqlite::Error::IntegralValueOutOfRange(0, intent_id_signed),
        )));
    };

    if let Some(ref s) = state {
        if !is_known_state_filter(s) {
            return Ok(Err(StateError::InvalidStateValue {
                intent_id,
                value: s.clone(),
            }));
        }
    }

    let started_at = match parse_optional_ts("started_at", started_raw) {
        Ok(v) => v,
        Err(e) => return Ok(Err(e)),
    };
    let ended_at = match parse_optional_ts("ended_at", ended_raw) {
        Ok(v) => v,
        Err(e) => return Ok(Err(e)),
    };

    Ok(Ok(ListRow {
        intent_id,
        dir_name,
        filename,
        state,
        started_at,
        ended_at,
    }))
}

#[allow(clippy::too_many_lines)] // sequential column decoding is clearest as one flat block
fn decode_show_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Result<ShowRow, StateError>> {
    let intent_id_signed: i64 = row.get(0)?;
    let dir_name: String = row.get(1)?;
    let filename: String = row.get(2)?;
    let intent_created_raw: String = row.get(3)?;
    let state: Option<String> = row.get(4)?;
    let content_hash: Option<String> = row.get(5)?;
    let started_raw: Option<String> = row.get(6)?;
    let ended_raw: Option<String> = row.get(7)?;
    let error_code: Option<String> = row.get(8)?;
    let error_message: Option<String> = row.get(9)?;
    let state_created_raw: Option<String> = row.get(10)?;
    let state_updated_raw: Option<String> = row.get(11)?;

    let Ok(intent_id) = u64::try_from(intent_id_signed) else {
        return Ok(Err(StateError::Sqlite(
            rusqlite::Error::IntegralValueOutOfRange(0, intent_id_signed),
        )));
    };

    if let Some(ref s) = state {
        if !is_known_state_filter(s) {
            return Ok(Err(StateError::InvalidStateValue {
                intent_id,
                value: s.clone(),
            }));
        }
    }

    let intent_created_at = match parse_required_ts("created_at", intent_created_raw) {
        Ok(v) => v,
        Err(e) => return Ok(Err(e)),
    };
    let started_at = match parse_optional_ts("started_at", started_raw) {
        Ok(v) => v,
        Err(e) => return Ok(Err(e)),
    };
    let ended_at = match parse_optional_ts("ended_at", ended_raw) {
        Ok(v) => v,
        Err(e) => return Ok(Err(e)),
    };
    let state_created_at = match parse_optional_ts("created_at", state_created_raw) {
        Ok(v) => v,
        Err(e) => return Ok(Err(e)),
    };
    let state_updated_at = match parse_optional_ts("updated_at", state_updated_raw) {
        Ok(v) => v,
        Err(e) => return Ok(Err(e)),
    };

    Ok(Ok(ShowRow {
        intent_id,
        dir_name,
        filename,
        intent_created_at,
        state,
        content_hash,
        started_at,
        ended_at,
        error_code,
        error_message,
        state_created_at,
        state_updated_at,
    }))
}

fn parse_optional_ts(
    column: &'static str,
    raw: Option<String>,
) -> Result<Option<DateTime<Utc>>, StateError> {
    raw.map(|s| parse_required_ts(column, s)).transpose()
}

/// Parse a required `String` timestamp into `DateTime<Utc>`, mapping a parse
/// failure to [`StateError::TimestampParse`]. Sibling of [`parse_optional_ts`]
/// for columns the schema declares `NOT NULL` (e.g., `intents.created_at`).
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

// Re-export schema's current_version for the dispatch path. (Kept private; the
// public surface is `manager.schema_version()` plus `db version`.)
const _: fn(&Connection) -> Result<u32, schema::MigrationError> = schema::current_version;

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    use crate::backend::{BackendError, BackendErrorCode};
    use crate::state::state_table::TerminalState as TS;
    use chrono::TimeZone;
    use tempfile::TempDir;

    fn fixed_started() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 5, 9, 12, 0, 0).unwrap()
    }

    fn fixed_ended() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 5, 9, 12, 5, 0).unwrap()
    }

    /// Build a config file pointing at a tempfile DB path. Returns the
    /// `TempDir` keeper, the TOML config path, and the DB path.
    ///
    /// Plan 4 swapped the JSON stub loader for the full TOML config validator;
    /// fixtures here moved to TOML accordingly.
    fn fixture_config() -> (TempDir, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("state.sqlite");
        let cfg_path = dir.path().join("config.toml");
        let body = format!(
            "schema_version = 1\n[globals]\nstate_db_path = \"{}\"\n",
            db_path.display(),
        );
        std::fs::write(&cfg_path, body).expect("write config");
        (dir, cfg_path, db_path)
    }

    /// Open a manager directly against a tempfile DB. For tests that exercise
    /// the dispatch entry points without going through the config file.
    fn fresh_manager() -> (TempDir, PathBuf, StateManager) {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("state.sqlite");
        let mgr = StateManager::open(&db_path).expect("open manager");
        (dir, db_path, mgr)
    }

    // ---- formatter unit tests ----

    #[test]
    fn format_list_row_tabular_uses_stable_column_order() {
        let row = ListRow {
            intent_id: 7,
            dir_name: "dirA".to_string(),
            filename: "a.md".to_string(),
            state: Some("succeeded".to_string()),
            started_at: Some(fixed_started()),
            ended_at: Some(fixed_ended()),
        };
        let got = format_list_row_tabular(&row);
        assert_eq!(
            got,
            "7\tdirA\ta.md\tsucceeded\t2026-05-09T12:00:00Z\t2026-05-09T12:05:00Z",
        );
    }

    #[test]
    fn format_list_row_tabular_renders_nulls_as_empty_strings() {
        let row = ListRow {
            intent_id: 1,
            dir_name: "dirA".to_string(),
            filename: "p.md".to_string(),
            state: Some("pending".to_string()),
            started_at: None,
            ended_at: None,
        };
        assert_eq!(format_list_row_tabular(&row), "1\tdirA\tp.md\tpending\t\t",);
    }

    #[test]
    fn format_list_row_tabular_renders_cleared_state_as_empty() {
        let row = ListRow {
            intent_id: 2,
            dir_name: "dirA".to_string(),
            filename: "cleared.md".to_string(),
            state: None,
            started_at: None,
            ended_at: None,
        };
        assert_eq!(format_list_row_tabular(&row), "2\tdirA\tcleared.md\t\t\t",);
    }

    #[test]
    fn format_list_row_json_round_trips_through_serde() {
        let row = ListRow {
            intent_id: 3,
            dir_name: "dirA".to_string(),
            filename: "j.md".to_string(),
            state: Some("failed".to_string()),
            started_at: Some(fixed_started()),
            ended_at: Some(fixed_ended()),
        };
        let s = format_list_row_json(&row).expect("serialize");
        let v: serde_json::Value = serde_json::from_str(&s).expect("parse back");
        assert_eq!(v["intent_id"], 3);
        assert_eq!(v["dir_name"], "dirA");
        assert_eq!(v["filename"], "j.md");
        assert_eq!(v["state"], "failed");
        assert_eq!(v["started_at"], "2026-05-09T12:00:00Z");
        assert_eq!(v["ended_at"], "2026-05-09T12:05:00Z");
    }

    // ---- db version ----

    #[tokio::test]
    async fn db_version_prints_current_version_integer() {
        let (_dir, _path, mgr) = fresh_manager();
        let mut buf = Vec::new();
        run_db_with_manager(&mgr, DbCommand::Version, &mut buf)
            .await
            .expect("db version");
        let out = String::from_utf8(buf).expect("utf8");
        let trimmed = out.trim_end();
        // Just the integer, nothing else.
        let parsed: u32 = trimmed.parse().expect("integer");
        assert_eq!(parsed, mgr.schema_version().await.expect("version"));
    }

    // ---- state lookup ----

    #[tokio::test]
    async fn state_lookup_returns_intent_id_for_known_natural_key() {
        let (_dir, _path, mgr) = fresh_manager();
        let id = mgr.observe("dirA", "a.md", "h").await.expect("observe");
        let mut buf = Vec::new();
        run_state_with_manager(
            &mgr,
            StateCommand::Lookup {
                dir_name: "dirA".to_string(),
                filename: "a.md".to_string(),
            },
            &mut buf,
        )
        .await
        .expect("lookup");
        let out = String::from_utf8(buf).expect("utf8");
        assert_eq!(out.trim_end().parse::<u64>().expect("u64"), id);
    }

    #[tokio::test]
    async fn state_lookup_returns_error_for_unknown_natural_key() {
        let (_dir, _path, mgr) = fresh_manager();
        let mut buf = Vec::new();
        let err = run_state_with_manager(
            &mgr,
            StateCommand::Lookup {
                dir_name: "nope".to_string(),
                filename: "x.md".to_string(),
            },
            &mut buf,
        )
        .await
        .expect_err("lookup must fail");
        assert!(matches!(err, StateError::NaturalKeyNotFound { .. }));
        assert!(buf.is_empty(), "no stdout output on miss");
    }

    // ---- state show ----

    #[tokio::test]
    async fn state_show_prints_full_record() {
        let (_dir, _path, mgr) = fresh_manager();
        let id = mgr
            .observe("dirA", "a.md", "deadbeef")
            .await
            .expect("observe");
        mgr.begin_dispatch(id).await.expect("begin");
        mgr.complete(id, TS::Succeeded, None)
            .await
            .expect("complete");

        let mut buf = Vec::new();
        run_state_with_manager(&mgr, StateCommand::Show { intent_id: id }, &mut buf)
            .await
            .expect("show");
        let out = String::from_utf8(buf).expect("utf8");
        assert!(out.contains(&format!("intent_id: {id}")));
        assert!(out.contains("dir_name: dirA"));
        assert!(out.contains("filename: a.md"));
        assert!(out.contains("state: succeeded"));
        assert!(out.contains("content_hash: deadbeef"));
        assert!(out.contains("started_at:"));
        assert!(out.contains("ended_at:"));
    }

    #[tokio::test]
    async fn state_show_returns_error_for_unknown_intent_id() {
        let (_dir, _path, mgr) = fresh_manager();
        let mut buf = Vec::new();
        let err = run_state_with_manager(&mgr, StateCommand::Show { intent_id: 999_999 }, &mut buf)
            .await
            .expect_err("show must fail");
        assert!(matches!(
            err,
            StateError::IntentNotFound { intent_id: 999_999 }
        ));
        assert!(buf.is_empty());
    }

    // ---- state list ----

    #[tokio::test]
    async fn state_list_outputs_stable_tabular_format() {
        // Seed the DB directly with FIXED timestamps so the dispatch output is
        // byte-comparable. Going through manager.observe()/complete() would
        // stamp wall-clock timestamps, defeating the exact-match assertion.
        // The formatter unit test (`format_list_row_tabular_uses_stable_column_order`)
        // covers per-column shape; this test is the regression guard against a
        // refactor that, e.g., reorders columns or doubles the delimiter.
        let (_dir, path, mgr) = fresh_manager();
        {
            let conn = rusqlite::Connection::open(&path).expect("side-channel open");
            conn.execute(
                "INSERT INTO intents (intent_id, dir_name, filename, created_at) \
                 VALUES (?1, ?2, ?3, ?4)",
                params![1_i64, "dirB", "b.md", "2026-05-09T11:59:00Z"],
            )
            .expect("insert intent 1");
            conn.execute(
                "INSERT INTO state (intent_id, state, content_hash, \
                                    started_at, ended_at, \
                                    created_at, updated_at) \
                 VALUES (?1, 'pending', 'h', NULL, NULL, ?2, ?2)",
                params![1_i64, "2026-05-09T11:59:00Z"],
            )
            .expect("insert state 1");

            conn.execute(
                "INSERT INTO intents (intent_id, dir_name, filename, created_at) \
                 VALUES (?1, ?2, ?3, ?4)",
                params![2_i64, "dirA", "a.md", "2026-05-09T11:58:00Z"],
            )
            .expect("insert intent 2");
            conn.execute(
                "INSERT INTO state (intent_id, state, content_hash, \
                                    started_at, ended_at, \
                                    created_at, updated_at) \
                 VALUES (?1, 'succeeded', 'h', ?2, ?3, ?2, ?3)",
                params![2_i64, "2026-05-09T12:00:00Z", "2026-05-09T12:05:00Z"],
            )
            .expect("insert state 2");
        }

        let mut buf = Vec::new();
        run_state_with_manager(
            &mgr,
            StateCommand::List {
                dir: None,
                state: None,
                json: false,
            },
            &mut buf,
        )
        .await
        .expect("list");

        // Order is by intent_id ASC (per query_list), so id=1 (dirB) comes
        // first. The exact byte match catches column reorder, delimiter
        // change, or trailing-whitespace drift in one assertion.
        let expected = "\
1\tdirB\tb.md\tpending\t\t\n\
2\tdirA\ta.md\tsucceeded\t2026-05-09T12:00:00Z\t2026-05-09T12:05:00Z\n";
        assert_eq!(String::from_utf8(buf).expect("utf8"), expected);
    }

    #[tokio::test]
    async fn state_list_with_dir_filter_returns_only_dir_rows() {
        let (_dir, _path, mgr) = fresh_manager();
        mgr.observe("dirA", "a.md", "h").await.expect("a");
        mgr.observe("dirB", "b.md", "h").await.expect("b");

        let mut buf = Vec::new();
        run_state_with_manager(
            &mgr,
            StateCommand::List {
                dir: Some("dirA".to_string()),
                state: None,
                json: false,
            },
            &mut buf,
        )
        .await
        .expect("list");
        let out = String::from_utf8(buf).expect("utf8");
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("\tdirA\t"));
        assert!(!lines[0].contains("\tdirB\t"));
    }

    #[tokio::test]
    async fn state_list_with_state_filter_returns_only_matching_rows() {
        let (_dir, _path, mgr) = fresh_manager();
        let id_a = mgr.observe("dirA", "a.md", "h").await.expect("a");
        let _id_b = mgr.observe("dirA", "b.md", "h").await.expect("b");
        mgr.begin_dispatch(id_a).await.expect("begin");

        let mut buf = Vec::new();
        run_state_with_manager(
            &mgr,
            StateCommand::List {
                dir: None,
                state: Some("in_progress".to_string()),
                json: false,
            },
            &mut buf,
        )
        .await
        .expect("list");
        let out = String::from_utf8(buf).expect("utf8");
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("\tin_progress\t"));
    }

    #[tokio::test]
    async fn state_list_with_unknown_state_returns_error() {
        let (_dir, _path, mgr) = fresh_manager();
        let mut buf = Vec::new();
        let err = run_state_with_manager(
            &mgr,
            StateCommand::List {
                dir: None,
                state: Some("ennui".to_string()),
                json: false,
            },
            &mut buf,
        )
        .await
        .expect_err("must reject");
        assert!(matches!(err, StateError::UnknownStateFilter { ref value } if value == "ennui"));
        assert!(buf.is_empty());
    }

    #[tokio::test]
    async fn state_list_json_output_is_one_object_per_line() {
        let (_dir, _path, mgr) = fresh_manager();
        mgr.observe("dirA", "a.md", "h").await.expect("a");
        mgr.observe("dirA", "b.md", "h").await.expect("b");

        let mut buf = Vec::new();
        run_state_with_manager(
            &mgr,
            StateCommand::List {
                dir: None,
                state: None,
                json: true,
            },
            &mut buf,
        )
        .await
        .expect("list");
        let out = String::from_utf8(buf).expect("utf8");
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 2);
        for line in lines {
            let v: serde_json::Value = serde_json::from_str(line).expect("parse");
            assert!(v.is_object());
            assert!(v.get("intent_id").is_some());
            assert!(v.get("dir_name").is_some());
            assert!(v.get("filename").is_some());
            assert!(v.get("state").is_some());
        }
    }

    // ---- state clear ----

    #[tokio::test]
    async fn state_clear_succeeds_for_pending() {
        let (_dir, _path, mgr) = fresh_manager();
        let id = mgr.observe("dirA", "a.md", "h").await.expect("observe");
        let mut buf = Vec::new();
        run_state_with_manager(
            &mgr,
            StateCommand::Clear {
                intent_id: id,
                force: false,
            },
            &mut buf,
        )
        .await
        .expect("clear");
        let out = String::from_utf8(buf).expect("utf8");
        assert!(out.starts_with(&format!("cleared intent_id {id}")));

        // State row is gone; intents row remains.
        let row = mgr.show(id).await.expect("show").expect("intent present");
        assert!(row.state.is_none());
    }

    #[tokio::test]
    async fn state_clear_refuses_in_progress_without_force() {
        let (_dir, _path, mgr) = fresh_manager();
        let id = mgr.observe("dirA", "a.md", "h").await.expect("observe");
        mgr.begin_dispatch(id).await.expect("begin");

        let mut buf = Vec::new();
        let err = run_state_with_manager(
            &mgr,
            StateCommand::Clear {
                intent_id: id,
                force: false,
            },
            &mut buf,
        )
        .await
        .expect_err("must refuse");
        assert!(matches!(
            err,
            StateError::ClearRefusedInProgress { intent_id } if intent_id == id
        ));
        // Row is still there.
        let row = mgr.show(id).await.expect("show").expect("present");
        assert_eq!(row.state.as_deref(), Some("in_progress"));
    }

    #[tokio::test]
    async fn state_clear_in_progress_with_force_succeeds() {
        let (_dir, _path, mgr) = fresh_manager();
        let id = mgr.observe("dirA", "a.md", "h").await.expect("observe");
        mgr.begin_dispatch(id).await.expect("begin");

        let mut buf = Vec::new();
        run_state_with_manager(
            &mgr,
            StateCommand::Clear {
                intent_id: id,
                force: true,
            },
            &mut buf,
        )
        .await
        .expect("force clear");
        let row = mgr.show(id).await.expect("show").expect("present");
        assert!(row.state.is_none());
    }

    #[tokio::test]
    async fn state_clear_unknown_intent_id_returns_error() {
        let (_dir, _path, mgr) = fresh_manager();
        let mut buf = Vec::new();
        let err = run_state_with_manager(
            &mgr,
            StateCommand::Clear {
                intent_id: 999_999,
                force: false,
            },
            &mut buf,
        )
        .await
        .expect_err("must fail");
        assert!(matches!(
            err,
            StateError::IntentNotFound { intent_id: 999_999 }
        ));
    }

    #[tokio::test]
    async fn state_clear_preserves_intents_row() {
        let (_dir, _path, mgr) = fresh_manager();
        let id_before = mgr.observe("dirA", "a.md", "h").await.expect("observe");
        let mut buf = Vec::new();
        run_state_with_manager(
            &mgr,
            StateCommand::Clear {
                intent_id: id_before,
                force: false,
            },
            &mut buf,
        )
        .await
        .expect("clear");
        // Lookup the same natural key returns the same intent_id.
        let mut buf2 = Vec::new();
        run_state_with_manager(
            &mgr,
            StateCommand::Lookup {
                dir_name: "dirA".to_string(),
                filename: "a.md".to_string(),
            },
            &mut buf2,
        )
        .await
        .expect("lookup");
        let s = String::from_utf8(buf2).expect("utf8");
        let id_after: u64 = s.trim_end().parse().expect("u64");
        assert_eq!(id_after, id_before);
    }

    // ---- state mark-failed ----

    #[tokio::test]
    async fn state_mark_failed_succeeds_for_pending() {
        let (_dir, _path, mgr) = fresh_manager();
        let id = mgr.observe("dirA", "a.md", "h").await.expect("observe");
        let mut buf = Vec::new();
        run_state_with_manager(
            &mgr,
            StateCommand::MarkFailed {
                intent_id: id,
                message: Some("operator declared dead".to_string()),
            },
            &mut buf,
        )
        .await
        .expect("mark failed");
        let row = mgr.show(id).await.expect("show").expect("present");
        assert_eq!(row.state.as_deref(), Some("failed"));
        assert_eq!(row.error_code.as_deref(), Some("internal"));
        assert_eq!(row.error_message.as_deref(), Some("operator declared dead"));
    }

    #[tokio::test]
    async fn state_mark_failed_succeeds_for_in_progress() {
        let (_dir, _path, mgr) = fresh_manager();
        let id = mgr.observe("dirA", "a.md", "h").await.expect("observe");
        mgr.begin_dispatch(id).await.expect("begin");
        let mut buf = Vec::new();
        run_state_with_manager(
            &mgr,
            StateCommand::MarkFailed {
                intent_id: id,
                message: None,
            },
            &mut buf,
        )
        .await
        .expect("mark failed");
        let row = mgr.show(id).await.expect("show").expect("present");
        assert_eq!(row.state.as_deref(), Some("failed"));
        assert_eq!(row.error_code.as_deref(), Some("internal"));
        assert!(row.error_message.is_none());
    }

    async fn observe_then_force_terminal(mgr: &StateManager, terminal: TS) -> u64 {
        let id = mgr.observe("dirA", "term.md", "h").await.expect("observe");
        mgr.begin_dispatch(id).await.expect("begin");
        let err = match terminal {
            TS::Failed | TS::Malformed => {
                Some(BackendError::new(BackendErrorCode::Internal, "x", 0, false))
            }
            TS::Succeeded => None,
        };
        mgr.complete(id, terminal, err.as_ref())
            .await
            .expect("done");
        id
    }

    #[tokio::test]
    async fn state_mark_failed_refuses_succeeded_record() {
        let (_dir, _path, mgr) = fresh_manager();
        let id = observe_then_force_terminal(&mgr, TS::Succeeded).await;
        let mut buf = Vec::new();
        let err = run_state_with_manager(
            &mgr,
            StateCommand::MarkFailed {
                intent_id: id,
                message: Some("nope".to_string()),
            },
            &mut buf,
        )
        .await
        .expect_err("must refuse");
        match err {
            StateError::MarkFailedRefusedTerminal { intent_id, current } => {
                assert_eq!(intent_id, id);
                assert_eq!(current, TS::Succeeded);
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[tokio::test]
    async fn state_mark_failed_refuses_failed_record() {
        let (_dir, _path, mgr) = fresh_manager();
        let id = observe_then_force_terminal(&mgr, TS::Failed).await;
        let mut buf = Vec::new();
        let err = run_state_with_manager(
            &mgr,
            StateCommand::MarkFailed {
                intent_id: id,
                message: Some("again".to_string()),
            },
            &mut buf,
        )
        .await
        .expect_err("must refuse");
        assert!(matches!(
            err,
            StateError::MarkFailedRefusedTerminal {
                current: TS::Failed,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn state_mark_failed_refuses_malformed_record() {
        let (_dir, _path, mgr) = fresh_manager();
        let id = observe_then_force_terminal(&mgr, TS::Malformed).await;
        let mut buf = Vec::new();
        let err = run_state_with_manager(
            &mgr,
            StateCommand::MarkFailed {
                intent_id: id,
                message: None,
            },
            &mut buf,
        )
        .await
        .expect_err("must refuse");
        assert!(matches!(
            err,
            StateError::MarkFailedRefusedTerminal {
                current: TS::Malformed,
                ..
            }
        ));
    }

    // ---- config-loader paths ----

    #[tokio::test]
    async fn run_state_loads_config_and_dispatches() {
        let (_dir, cfg_path, db_path) = fixture_config();
        // Pre-create the DB so opening through the loader has something to
        // open. The stub config path passes the same db_path.
        {
            let mgr = StateManager::open(&db_path).expect("open mgr");
            mgr.observe("dirA", "x.md", "h").await.expect("observe");
        }
        let mut buf = Vec::new();
        run_state(
            StateCommand::List {
                dir: None,
                state: None,
                json: false,
            },
            Some(cfg_path.as_path()),
            &mut buf,
        )
        .await
        .expect("dispatch");
        let out = String::from_utf8(buf).expect("utf8");
        assert!(out.contains("\tdirA\t"));
    }

    #[tokio::test]
    async fn run_state_without_config_path_returns_error() {
        let mut buf = Vec::new();
        let err = run_state(
            StateCommand::List {
                dir: None,
                state: None,
                json: false,
            },
            None,
            &mut buf,
        )
        .await
        .expect_err("must reject");
        assert!(matches!(err, StateError::ConfigPathRequired));
    }

    #[tokio::test]
    async fn run_state_with_unreadable_config_returns_config_load_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let bogus = dir.path().join("missing.json");
        let mut buf = Vec::new();
        let err = run_state(
            StateCommand::List {
                dir: None,
                state: None,
                json: false,
            },
            Some(bogus.as_path()),
            &mut buf,
        )
        .await
        .expect_err("must fail");
        assert!(matches!(err, StateError::ConfigLoad { .. }));
    }

    // ---- Phase 8 coverage gaps ----
    //
    // The following tests close real-gap branches that the per-phase tests
    // didn't reach. Each is paired with the specific line set it covers.

    // Covers the parse-failure path on the new TOML loader. The plan 4 swap
    // replaced the JSON stub with `crate::config::load`; the previous
    // assertion on a "JSON parse failed" prefix is no longer applicable.
    // We assert on a structural property of the new error path: the
    // `ConfigLoad` variant fires AND the `message` mentions either the
    // missing `schema_version` (the first thing the TOML loader checks) or
    // a generic "config error" prefix (the new `Display` output).
    #[tokio::test]
    async fn run_state_with_malformed_config_toml_returns_config_load_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cfg = dir.path().join("bad.toml");
        // Garbage TOML: unclosed array-of-tables header. The parser surfaces
        // this as `ConfigError::Toml`, which the loader flattens into the
        // `ConfigLoad.message` string.
        std::fs::write(&cfg, b"[[unterminated\nname = \"x\"\n").expect("write bad config");
        let mut buf = Vec::new();
        let err = run_state(
            StateCommand::List {
                dir: None,
                state: None,
                json: false,
            },
            Some(cfg.as_path()),
            &mut buf,
        )
        .await
        .expect_err("must fail");
        match err {
            StateError::ConfigLoad {
                ref message,
                ref path,
            } => {
                assert!(
                    message.contains("config error"),
                    "expected config-error message from new TOML loader, got: {message}"
                );
                // Pin the operator-actionable signal: the path that failed
                // to load is reported verbatim so the operator can find
                // the file they need to fix.
                assert_eq!(path, &cfg, "ConfigLoad.path must echo the input path");
            }
            other => panic!("expected ConfigLoad, got {other:?}"),
        }
    }

    // Covers the run_db config-loader path symmetrically with run_state.
    // Lines 238, 243 (run_db dispatch entry) and the ConfigPathRequired branch
    // when --config is omitted on a `db` invocation.
    #[tokio::test]
    async fn run_db_loads_config_and_dispatches() {
        let (_dir, cfg_path, db_path) = fixture_config();
        // Pre-create the DB so opening through the loader has something to open.
        {
            let _mgr = StateManager::open(&db_path).expect("open mgr");
        }
        let mut buf = Vec::new();
        run_db(DbCommand::Version, Some(cfg_path.as_path()), &mut buf)
            .await
            .expect("dispatch");
        let out = String::from_utf8(buf).expect("utf8");
        let parsed: u32 = out.trim_end().parse().expect("integer");
        assert!(parsed >= 1);
    }

    #[tokio::test]
    async fn run_db_without_config_path_returns_error() {
        let mut buf = Vec::new();
        let err = run_db(DbCommand::Version, None, &mut buf)
            .await
            .expect_err("must reject");
        assert!(matches!(err, StateError::ConfigPathRequired));
    }

    // Covers query_list when both dir_filter AND state_filter are set
    // simultaneously (lines 466-467, 480). Existing tests cover each filter
    // individually but not the combined branch.
    #[tokio::test]
    async fn state_list_with_dir_and_state_filters_combined() {
        let (_dir, _path, mgr) = fresh_manager();
        // dirA has one pending and one in_progress; dirB has one pending.
        let a_pending = mgr.observe("dirA", "p.md", "h").await.expect("a pending");
        let a_running = mgr.observe("dirA", "r.md", "h").await.expect("a running");
        let _b_pending = mgr.observe("dirB", "p.md", "h").await.expect("b pending");
        // Drive a_running to in_progress.
        mgr.begin_dispatch(a_running).await.expect("begin");

        let mut buf = Vec::new();
        run_state_with_manager(
            &mgr,
            StateCommand::List {
                dir: Some("dirA".to_string()),
                state: Some("pending".to_string()),
                json: false,
            },
            &mut buf,
        )
        .await
        .expect("dispatch");

        let out = String::from_utf8(buf).expect("utf8");
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 1, "expected exactly one row, got: {out:?}");
        assert!(
            lines[0].starts_with(&format!("{a_pending}\tdirA\tp.md\tpending\t")),
            "row prefix mismatch: {:?}",
            lines[0]
        );
    }

    // Covers mark_state_failed's IntentNotFound branch at line 596-597.
    #[tokio::test]
    async fn state_mark_failed_unknown_intent_id_returns_error() {
        let (_dir, _path, mgr) = fresh_manager();
        let mut buf = Vec::new();
        let err = run_state_with_manager(
            &mgr,
            StateCommand::MarkFailed {
                intent_id: 9999,
                message: None,
            },
            &mut buf,
        )
        .await
        .expect_err("must reject");
        assert!(
            matches!(err, StateError::IntentNotFound { intent_id } if intent_id == 9999),
            "expected IntentNotFound, got: {err:?}"
        );
    }

    // Covers mark_state_failed's "intents row exists but state row was cleared"
    // branch at line 612-613. The intents row stays after a clear, but the
    // state row is absent; mark-failed has nothing to write to and must
    // surface IntentNotFound.
    #[tokio::test]
    async fn state_mark_failed_after_clear_returns_intent_not_found() {
        let (_dir, _path, mgr) = fresh_manager();
        let id = mgr.observe("dirA", "a.md", "h").await.expect("observe");
        // Clear leaves the intents row, deletes the state row.
        mgr.clear(id, false).await.expect("clear");

        let mut buf = Vec::new();
        let err = run_state_with_manager(
            &mgr,
            StateCommand::MarkFailed {
                intent_id: id,
                message: Some("operator-mark".to_string()),
            },
            &mut buf,
        )
        .await
        .expect_err("must reject");
        assert!(
            matches!(err, StateError::IntentNotFound { intent_id } if intent_id == id),
            "expected IntentNotFound, got: {err:?}"
        );
    }

    // Covers state_list filter-validation when the WHERE clause is built but
    // returns no rows. Already covered indirectly, but this test specifically
    // exercises query_list when clauses is non-empty AND no rows match,
    // ensuring the empty-result + filter branch lands cleanly.
    #[tokio::test]
    async fn state_list_dir_filter_with_no_matching_rows_emits_nothing() {
        let (_dir, _path, mgr) = fresh_manager();
        mgr.observe("dirA", "a.md", "h").await.expect("a");
        let mut buf = Vec::new();
        run_state_with_manager(
            &mgr,
            StateCommand::List {
                dir: Some("dirZ-missing".to_string()),
                state: None,
                json: false,
            },
            &mut buf,
        )
        .await
        .expect("dispatch");
        assert!(buf.is_empty(), "expected empty output, got: {buf:?}");
    }

    // Covers write_or_pipe's BrokenPipe branch (line 256) and Io branch
    // (line 257). Same shape for write_block_or_pipe (267-268).
    //
    // Uses a custom Writer that returns a configurable I/O error on every
    // write call. The dispatch path emits one line; the writer produces the
    // requested error on the very first write.
    #[tokio::test]
    async fn write_or_pipe_treats_broken_pipe_as_graceful_exit() {
        // Custom writer that always returns BrokenPipe.
        struct BrokenPipeWriter;
        impl std::io::Write for BrokenPipeWriter {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "operator piped through head",
                ))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let (_dir, _path, mgr) = fresh_manager();
        // Seed at least one row so the list loop reaches write_or_pipe.
        mgr.observe("dirA", "a.md", "h").await.expect("observe");

        let mut writer = BrokenPipeWriter;
        // BrokenPipe is graceful: dispatch returns Ok, no rows are emitted.
        run_state_with_manager(
            &mgr,
            StateCommand::List {
                dir: None,
                state: None,
                json: false,
            },
            &mut writer,
        )
        .await
        .expect("BrokenPipe must not surface as an error");
    }

    #[tokio::test]
    async fn write_or_pipe_surfaces_other_io_errors() {
        // Custom writer that always returns a non-BrokenPipe I/O error.
        struct DiskFullWriter;
        impl std::io::Write for DiskFullWriter {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("disk full simulated"))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let (_dir, _path, mgr) = fresh_manager();
        mgr.observe("dirA", "a.md", "h").await.expect("observe");

        let mut writer = DiskFullWriter;
        let err = run_state_with_manager(
            &mgr,
            StateCommand::List {
                dir: None,
                state: None,
                json: false,
            },
            &mut writer,
        )
        .await
        .expect_err("disk-full must surface");
        assert!(
            matches!(err, StateError::Io(ref e) if e.kind() == std::io::ErrorKind::Other),
            "expected Io(Other), got: {err:?}"
        );
    }

    // Covers write_block_or_pipe's BrokenPipe branch (line 267) — exercised
    // through `state show`, the only command that uses write_block_or_pipe.
    #[tokio::test]
    async fn write_block_or_pipe_treats_broken_pipe_as_graceful_exit() {
        struct BrokenPipeWriter;
        impl std::io::Write for BrokenPipeWriter {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "head closed",
                ))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let (_dir, _path, mgr) = fresh_manager();
        let id = mgr.observe("dirA", "a.md", "h").await.expect("observe");
        let mut writer = BrokenPipeWriter;
        run_state_with_manager(&mgr, StateCommand::Show { intent_id: id }, &mut writer)
            .await
            .expect("BrokenPipe must not surface as an error");
    }

    // Note on decoder InvalidStateValue branches (cli.rs decode_list_row /
    // decode_show_row at the InvalidStateValue match arms): the schema
    // enforces a CHECK constraint on `state.state` that allows only the five
    // documented enum values, so SQLite refuses to insert garbage from any
    // angle (including raw side-channel UPDATEs). The decoder branches
    // remain in place as defense-in-depth against a future CHECK weakening
    // or migration error; they are deliberately uncovered because exercising
    // them requires deploying a corrupt DB fixture file, which is brittle.

    // Covers decode_show_row's TimestampParse branch for intent_created_at
    // (lines 740-748). Same shape applies to the other parse_optional_ts
    // call sites; one corrupted column is sufficient to drive the branch.
    #[tokio::test]
    async fn query_show_surfaces_timestamp_parse_from_corrupted_row() {
        let (_dir, db_path, mgr) = fresh_manager();
        let id = mgr.observe("dirA", "a.md", "h").await.expect("observe");
        drop(mgr);

        let id_signed = i64::try_from(id).expect("signed");
        let conn = Connection::open(&db_path).expect("side-channel open");
        conn.execute(
            "UPDATE intents SET created_at = ?1 WHERE intent_id = ?2",
            params!["not-a-timestamp", id_signed],
        )
        .expect("corrupt timestamp");
        drop(conn);

        let mgr = StateManager::open(&db_path).expect("re-open");
        let err = mgr.show(id).await.expect_err("must fail");
        assert!(
            matches!(err, StateError::TimestampParse { column: "created_at", ref value, .. } if value == "not-a-timestamp"),
            "expected TimestampParse for created_at, got: {err:?}"
        );
    }

    // Covers write_block_or_pipe's other-Io branch (line 268).
    #[tokio::test]
    async fn write_block_or_pipe_surfaces_other_io_errors() {
        struct DiskFullWriter;
        impl std::io::Write for DiskFullWriter {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("disk full simulated"))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let (_dir, _path, mgr) = fresh_manager();
        let id = mgr.observe("dirA", "a.md", "h").await.expect("observe");
        let mut writer = DiskFullWriter;
        let err = run_state_with_manager(&mgr, StateCommand::Show { intent_id: id }, &mut writer)
            .await
            .expect_err("disk-full must surface");
        assert!(
            matches!(err, StateError::Io(ref e) if e.kind() == std::io::ErrorKind::Other),
            "expected Io(Other), got: {err:?}"
        );
    }
}
