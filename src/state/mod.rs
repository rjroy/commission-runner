//! State database: `SQLite` via rusqlite, owning intent identity and lifecycle rows.
//!
//! Implements the state-db-choice spec (`.lore/work/specs/state-db-choice.md`).
//! Phase 2 landed the schema DDL constant and the migration runner. Phase 3
//! adds the [`StateDb`] connection wrapper: parent-dir validation, a typed
//! open with the four mandatory pragmas, and migration-on-open. Later phases
//! add transactional state transitions, recovery and stale-terminal queries,
//! and the `state` CLI subcommands.
//!
//! Hot-backup tooling (REQ-STATE-19) is operator-supplied; the runner does not
//! provide a backup subcommand in v1.

pub mod cli;
pub mod intents;
pub mod schema;
pub mod state_table;

pub use cli::{run_db, run_state, DbCommand, ListRow, ShowRow, StateCommand};
pub use intents::IntentRow;
pub use schema::{apply_pending, current_version, Migration, MigrationError, MIGRATIONS};
pub use state_table::{TerminalRow, TerminalState, TransitionOutcome};

use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags, OptionalExtension};
use thiserror::Error;

/// Top-level error type for the state module.
///
/// `#[non_exhaustive]` is preserved so later phases (transactions, CLI) can
/// extend the enum without breaking matches at call sites that already handle
/// the documented variants. The [`Self::Sqlite`] catch-all exists for queries
/// that aren't worth a bespoke variant; named variants are preferred for state
/// transitions when those land in later phases.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum StateError {
    /// Migration runner failure (DDL apply, future-version refusal, or a
    /// rusqlite error reading the bookkeeping table).
    #[error("Migration error: {0}")]
    Migration(#[from] schema::MigrationError),

    /// The directory that should contain the DB file does not exist
    /// (REQ-STATE-18). The runner refuses to silently `mkdir -p` because the
    /// parent dir is operator-controlled state.
    #[error("Parent directory of state DB path does not exist: {path}")]
    ParentMissing {
        /// The missing parent directory.
        path: PathBuf,
    },

    /// `rusqlite` rejected the open call. Carries the path so the diagnostic
    /// is actionable when multiple DBs are in play.
    #[error("Failed to open state DB at {path}: {source}")]
    Open {
        /// The path that was passed to [`StateDb::open`].
        path: PathBuf,
        /// The underlying rusqlite failure.
        #[source]
        source: rusqlite::Error,
    },

    /// A pragma was set but did not take effect when read back. The most
    /// common cause is a different connection (or another tenant) holding
    /// the journal in a conflicting mode (REQ-STATE-2).
    #[error("PRAGMA {name} did not take effect (expected {expected}, observed {observed})")]
    PragmaRejected {
        /// The pragma name (e.g., `journal_mode`).
        name: &'static str,
        /// The value [`StateDb::open`] tried to set.
        expected: String,
        /// The value observed on read-back.
        observed: String,
    },

    /// I/O error from writing to the CLI dispatch writer. The `state` and
    /// `db` handlers stream output via `writeln!`, and a `disk full` (or
    /// similar) failure must surface rather than be silently dropped. The
    /// dispatch path special-cases `BrokenPipe` (operator piping through
    /// `head -1` is a graceful exit, not an error), so this variant carries
    /// only the genuine errors.
    #[error("I/O error writing CLI output: {0}")]
    Io(#[from] std::io::Error),

    /// Catch-all for rusqlite errors raised inside state operations that
    /// don't merit a named variant. Use sparingly; new state transitions
    /// should introduce their own variants when added.
    #[error("rusqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    /// A timestamp column read from the DB could not be parsed as RFC 3339.
    /// Indicates DB corruption or external tampering since every writer in
    /// this crate serializes via chrono. Reused by Phase 5's `started_at`
    /// and `ended_at` columns.
    #[error("Failed to parse timestamp '{value}' for column {column}: {source}")]
    TimestampParse {
        /// Column the bad value came from (e.g., `"created_at"`).
        column: &'static str,
        /// Raw string read from the DB.
        value: String,
        /// The chrono parse failure.
        #[source]
        source: chrono::ParseError,
    },

    /// A state-row transition observed the row in a state other than the one
    /// the caller expected. Distinct from
    /// [`state_table::TransitionOutcome::Stale`] (a soft signal returned by
    /// the transition helpers): this variant is for code paths that need to
    /// surface the unexpected state as a hard error, e.g., diagnostics in the
    /// future CLI.
    #[error("Transition for intent_id {intent_id}: expected state {expected}, found {observed}")]
    StaleState {
        /// Intent id whose state row drifted.
        intent_id: u64,
        /// State the caller expected to UPDATE from (e.g., `"pending"`).
        expected: &'static str,
        /// State the row was actually found in.
        observed: String,
    },

    /// A `state` column read from the DB held a value outside the documented
    /// enum. The CHECK constraint in the v1 schema makes this unreachable for
    /// rows written by this binary; firing here indicates DB corruption or
    /// external tampering.
    #[error("Invalid state value '{value}' read from DB for intent_id {intent_id}")]
    InvalidStateValue {
        /// Intent id whose row carried the bad value.
        intent_id: u64,
        /// Raw string read from the `state` column.
        value: String,
    },

    /// The caller passed [`state_table::TerminalState::Failed`] to
    /// [`StateManager::complete`] without a corresponding [`crate::backend::BackendError`].
    /// A `Failed` terminal row is required by REQ-STATE-7 to carry the
    /// backend's structured failure; without one there is no payload to
    /// populate `error_code` and `error_message`. Surfaced as a typed error
    /// (rather than a panic) at the [`StateManager`] boundary so a runner bug
    /// does not crash the worker pool.
    #[error("transition_to_terminal: TerminalState::Failed requires a BackendError")]
    FailedRequiresError,

    /// The stub config loader (Phase 7 CLI) could not read or parse the file
    /// `--config` pointed at. Plan 4 replaces the stub with the full validator;
    /// this variant is the temporary surface for "the operator gave us an
    /// unreadable or malformed config" until then.
    #[error("Failed to load config from {path}: {message}")]
    ConfigLoad {
        /// Path the stub loader tried to read.
        path: PathBuf,
        /// Human-readable failure (IO error, JSON parse error, missing field).
        message: String,
    },

    /// `--config` was not supplied. Clap can't mark a `global = true` arg as
    /// required, so dispatch surfaces the missing value as a typed error to
    /// produce a clean message instead of a panic.
    #[error("--config <PATH> is required for `state` and `db` subcommands")]
    ConfigPathRequired,

    /// The operator passed a `--state` value that is not one of the documented
    /// state strings. Surfaced before any DB work happens so a typo doesn't
    /// silently match nothing.
    #[error(
        "Unknown state filter '{value}'; expected one of: \
         pending, in_progress, succeeded, failed, malformed"
    )]
    UnknownStateFilter {
        /// The unknown value the operator supplied.
        value: String,
    },

    /// The CLI was asked to act on an `intent_id` that has no `intents` row.
    /// Distinct from [`Self::Sqlite`] so the dispatch layer can map it to a
    /// dedicated exit message without inspecting the rusqlite payload.
    #[error("no intent found for intent_id {intent_id}")]
    IntentNotFound {
        /// The id the operator asked for.
        intent_id: u64,
    },

    /// `state lookup` was asked for a `(dir_name, filename)` that has no
    /// matching `intents` row.
    #[error("no intent found for {dir_name}/{filename}")]
    NaturalKeyNotFound {
        /// Directory part of the natural key.
        dir_name: String,
        /// Filename part of the natural key.
        filename: String,
    },

    /// `state clear` was invoked on a row in `in_progress` without `--force`.
    /// REQ-STATE-12 mandates the override so an operator does not accidentally
    /// drop state under a running dispatch.
    #[error(
        "intent_id {intent_id} is in_progress; pass --force to clear (a dispatch may be running)"
    )]
    ClearRefusedInProgress {
        /// The id the operator asked to clear.
        intent_id: u64,
    },

    /// `state mark-failed` was invoked on a record already in a terminal state.
    /// REQ-STATE-12 disallows the override here: rewriting a terminal record
    /// to `failed` would corrupt audit history. The operator's recourse is
    /// `state clear` followed by re-dispatch.
    #[error(
        "intent_id {intent_id} is already terminal ({current}); \
         use `state clear` and re-dispatch instead of mark-failed"
    )]
    MarkFailedRefusedTerminal {
        /// The id the operator asked to mark failed.
        intent_id: u64,
        /// The terminal state the row is currently in.
        current: state_table::TerminalState,
    },
}

/// Owned wrapper around a single `SQLite` connection plus the originating path.
///
/// Concurrency model: the connection is opened with `SQLITE_OPEN_NO_MUTEX`,
/// matching rusqlite's standard "single-threaded connection" pattern. Cross-
/// task serialization happens at the `tokio::sync::Mutex<StateDb>` layer that
/// Phase 6 wires up; this type does not lock internally.
///
/// Visibility on the fields is `pub(crate)` so later submodules in `src/state/`
/// can reach `conn` directly while external callers must go through the API
/// `StateManager` will expose.
pub struct StateDb {
    /// The live connection. Read access via [`Self::conn`].
    pub(crate) conn: Connection,
    /// The path the DB was opened from. Useful for diagnostics, hot-backup
    /// tooling, and the `state` CLI subcommands that print the location.
    pub(crate) path: PathBuf,
}

// `rusqlite::Connection` does not implement `Debug`, so a manual impl is the
// only path to `Debug` for `StateDb`. Tests rely on `Result::expect_err` which
// requires `Debug`; the runtime impl prints just the path, omitting the
// connection's internal state.
impl std::fmt::Debug for StateDb {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // `conn` is intentionally elided: rusqlite's Connection has no Debug
        // impl, and dumping its internals would not aid diagnostics anyway.
        f.debug_struct("StateDb")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

impl StateDb {
    /// Open the DB at `path`, applying mandatory pragmas and running pending
    /// migrations. The connection is created if missing (REQ-STATE-18); the
    /// parent directory is not.
    ///
    /// Sequence:
    /// 1. Verify the parent directory exists. A path with no parent component
    ///    (e.g., `"db.sqlite"`) treats the implicit cwd as parent and is
    ///    allowed.
    /// 2. Open with `READ_WRITE | CREATE | NO_MUTEX`.
    /// 3. Apply the four mandatory pragmas in order: `journal_mode = WAL`,
    ///    `synchronous = NORMAL`, `foreign_keys = ON`, `busy_timeout = 5000`
    ///    (REQ-STATE-2/3/4/11). Each is read back; a mismatch surfaces as
    ///    [`StateError::PragmaRejected`].
    /// 4. Run pending migrations via [`schema::apply_pending`] (REQ-STATE-16).
    ///
    /// # Errors
    ///
    /// - [`StateError::ParentMissing`] when the parent dir is absent.
    /// - [`StateError::Open`] when rusqlite fails to open the file.
    /// - [`StateError::PragmaRejected`] when a pragma did not take effect.
    /// - [`StateError::Migration`] when migrations fail or the DB is ahead
    ///   of this binary.
    /// - [`StateError::Sqlite`] for unexpected rusqlite failures during
    ///   pragma setup.
    pub fn open(path: &Path) -> Result<Self, StateError> {
        // 1. Parent-dir check (REQ-STATE-18).
        if let Some(parent) = path.parent() {
            // A path like "db.sqlite" yields an empty parent ("") rather than
            // None; that means the cwd is implicit and there's nothing to
            // verify. Only check when the parent has actual path components.
            if !parent.as_os_str().is_empty() && !parent.exists() {
                return Err(StateError::ParentMissing {
                    path: parent.to_path_buf(),
                });
            }
        }

        // 2. Open. NO_MUTEX is correct here: serialization is the runner's
        // responsibility (tokio::sync::Mutex in Phase 6), and SQLite's own
        // mutex is dead weight when we already guarantee single-threaded
        // access at a higher layer.
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let mut conn =
            Connection::open_with_flags(path, flags).map_err(|source| StateError::Open {
                path: path.to_path_buf(),
                source,
            })?;

        // 3. Pragmas. Order matters: WAL must be set before any write
        // (the runner hasn't issued one yet), and busy_timeout interacts
        // with WAL contention so it goes last.
        apply_and_verify_pragmas(&conn)?;

        // 4. Migrations (REQ-STATE-16). `apply_pending` is idempotent and
        // handles the empty-DB and future-version paths.
        schema::apply_pending(&mut conn)?;

        Ok(Self {
            conn,
            path: path.to_path_buf(),
        })
    }

    /// Borrow the underlying connection. Used by submodules in `src/state/`
    /// (and tests) for read-only queries that don't need a transaction.
    #[must_use]
    #[allow(dead_code)] // wired up by Phase 4 queries; kept for forward utility
    pub(crate) const fn conn(&self) -> &Connection {
        &self.conn
    }

    /// Borrow the underlying connection mutably. Required by APIs like
    /// `Connection::transaction()` that need exclusive access.
    #[allow(dead_code)] // wired up by Phase 4 transactions; kept for forward utility
    pub(crate) const fn conn_mut(&mut self) -> &mut Connection {
        &mut self.conn
    }

    /// Borrow the path the DB was opened from.
    #[must_use]
    #[allow(dead_code)] // surfaced by Phase 7 CLI; kept for forward utility
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

/// Apply the four mandatory pragmas and verify each took effect.
///
/// Split out of [`StateDb::open`] for readability. Each pragma is set, then
/// read back; a mismatch becomes [`StateError::PragmaRejected`]. The
/// `journal_mode` read-back is normalized to lowercase because `SQLite`
/// accepts `WAL` and reports `wal`.
fn apply_and_verify_pragmas(conn: &Connection) -> Result<(), StateError> {
    // journal_mode = WAL (REQ-STATE-2). Use pragma_update_and_check so a hard
    // refusal (e.g., :memory: rejecting WAL) surfaces as Sqlite, not as a
    // silent fallback we'd discover only on read-back.
    conn.pragma_update(None, "journal_mode", "WAL")?;
    let observed_journal: String =
        conn.pragma_query_value(None, "journal_mode", |row| row.get::<_, String>(0))?;
    if !observed_journal.eq_ignore_ascii_case("wal") {
        return Err(StateError::PragmaRejected {
            name: "journal_mode",
            expected: "wal".to_string(),
            observed: observed_journal,
        });
    }

    // synchronous = NORMAL (REQ-STATE-3). Read back as integer (1 == NORMAL).
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    let observed_sync: i64 =
        conn.pragma_query_value(None, "synchronous", |row| row.get::<_, i64>(0))?;
    if observed_sync != 1 {
        return Err(StateError::PragmaRejected {
            name: "synchronous",
            expected: "1".to_string(),
            observed: observed_sync.to_string(),
        });
    }

    // foreign_keys = ON (REQ-STATE-4). Read back as integer (1 == on).
    conn.pragma_update(None, "foreign_keys", "ON")?;
    let observed_fk: i64 =
        conn.pragma_query_value(None, "foreign_keys", |row| row.get::<_, i64>(0))?;
    if observed_fk != 1 {
        return Err(StateError::PragmaRejected {
            name: "foreign_keys",
            expected: "1".to_string(),
            observed: observed_fk.to_string(),
        });
    }

    // busy_timeout = 5000 (REQ-STATE-11). Read back as integer ms.
    conn.pragma_update(None, "busy_timeout", 5000_i64)?;
    let observed_busy: i64 =
        conn.pragma_query_value(None, "busy_timeout", |row| row.get::<_, i64>(0))?;
    if observed_busy != 5000 {
        return Err(StateError::PragmaRejected {
            name: "busy_timeout",
            expected: "5000".to_string(),
            observed: observed_busy.to_string(),
        });
    }

    Ok(())
}

/// Async facade that the runner and `state` CLI subcommands consume.
///
/// `StateManager` is the only public surface for state-table writes. It owns a
/// [`tokio::sync::Mutex<StateDb>`] so concurrent worker tasks serialize through
/// a single connection (REQ-STATE-11), and each method opens, runs, and
/// commits its own transaction. Per REQ-STATE-10 the lifecycle
/// `pending → in_progress → terminal` is THREE separate calls and therefore
/// THREE independent commits; this type does not provide a "do it all" helper
/// because doing so would conflate independently-durable writes.
///
/// The mutex is `tokio::sync::Mutex` (not `std::sync::Mutex`) so `lock().await`
/// yields cooperatively. The closure inside the lock runs synchronously
/// because rusqlite is sync; `SQLite` calls are sub-millisecond, so we do not
/// `spawn_blocking`. Plan 5 may revisit if profiling shows lock contention.
///
/// Transition outcomes ([`state_table::TransitionOutcome::OperatorClear`],
/// [`state_table::TransitionOutcome::Stale`]) are surfaced typed all the way
/// through [`Self::begin_dispatch`] and [`Self::complete`]; callers MUST NOT
/// collapse them into a generic error or a boolean.
pub struct StateManager {
    /// The wrapped DB connection. Every method on `StateManager` acquires this
    /// lock for the duration of one transaction and releases it before
    /// returning.
    db: tokio::sync::Mutex<StateDb>,
}

impl std::fmt::Debug for StateManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The inner StateDb's Debug impl prints just the path; the mutex
        // wrapper would surface a poison flag, which is irrelevant for
        // tokio::sync::Mutex (it does not poison). Elide both and report the
        // type name only.
        f.debug_struct("StateManager").finish_non_exhaustive()
    }
}

impl StateManager {
    /// Open the underlying DB and wrap it for async, serialized access.
    ///
    /// Delegates to [`StateDb::open`] for parent-dir validation, pragma
    /// application, and migration; see that function's docstring for the full
    /// error surface.
    ///
    /// # Errors
    ///
    /// Propagates every error variant [`StateDb::open`] can produce.
    pub fn open(path: &Path) -> Result<Self, StateError> {
        let db = StateDb::open(path)?;
        Ok(Self {
            db: tokio::sync::Mutex::new(db),
        })
    }

    /// Idempotent first-observation of an intent file.
    ///
    /// Implements REQ-STATE-10a's three cases inside ONE write transaction
    /// (`BEGIN IMMEDIATE`):
    ///
    /// 1. Neither an `intents` nor a `state` row exists. Insert both;
    ///    allocate `intent_id` from the `intents` PK; the `state` row lands
    ///    at `pending`. Returns the new `intent_id`.
    /// 2. Both rows exist. Returns the existing `intent_id` and leaves the
    ///    `state` row untouched.
    /// 3. The `intents` row exists but the `state` row was deleted by
    ///    `state clear`. Reuse the existing `intent_id` and INSERT a fresh
    ///    `state` row at `pending`. This is the post-clear re-dispatch path
    ///    REQ-RUNNER-23 depends on.
    ///
    /// Returns the canonical `intent_id` in all three cases.
    ///
    /// # Errors
    ///
    /// - [`StateError::Sqlite`] for any rusqlite failure inside the
    ///   transaction (including UNIQUE-constraint races on the natural key,
    ///   which the lookup-first guard avoids in well-formed callers).
    /// - [`StateError::TimestampParse`] if a stored timestamp on an existing
    ///   row cannot be parsed back.
    pub async fn observe(
        &self,
        dir_name: &str,
        filename: &str,
        content_hash: &str,
    ) -> Result<u64, StateError> {
        let mut guard = self.db.lock().await;
        let now = chrono::Utc::now();
        let conn = &mut guard.conn;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;

        let existing = intents::lookup_by_natural_key(&tx, dir_name, filename)?;
        let intent_id = match existing {
            None => {
                // Case 1: neither row exists. Allocate intent_id and insert
                // both rows.
                let id = intents::insert(&tx, dir_name, filename, now)?;
                state_table::insert_pending(&tx, id, content_hash, now)?;
                id
            }
            Some(row) => {
                // Cases 2 / 3: intents row exists. Decide based on whether
                // the state row is present.
                let id_signed = i64::try_from(row.intent_id).map_err(|_| {
                    StateError::Sqlite(rusqlite::Error::IntegralValueOutOfRange(0, i64::MAX))
                })?;
                let state_present: Option<i64> = tx
                    .query_row(
                        "SELECT 1 FROM state WHERE intent_id = ?1",
                        rusqlite::params![id_signed],
                        |r| r.get::<_, i64>(0),
                    )
                    .optional()?;
                if state_present.is_none() {
                    // Case 3: post-clear re-dispatch. Insert a fresh pending
                    // row against the same intent_id.
                    state_table::insert_pending(&tx, row.intent_id, content_hash, now)?;
                }
                // Case 2 falls through with no write.
                row.intent_id
            }
        };

        tx.commit()?;
        // Release the lock before returning. The clippy
        // significant_drop_tightening lint flags an implicit drop at end of
        // scope as potentially holding the lock longer than needed; making it
        // explicit narrows the critical section to the transaction body.
        drop(guard);
        Ok(intent_id)
    }

    /// Transition `intent_id` from `pending` to `in_progress`.
    ///
    /// Wraps [`state_table::transition_to_in_progress`]. Returns the typed
    /// [`state_table::TransitionOutcome`] so the caller can distinguish
    /// `Applied` from the `OperatorClear` cancel signal (REQ-STATE-10b) and
    /// from `Stale` (per-dir worker invariant violation per REQ-RUNNER-19).
    ///
    /// # Errors
    ///
    /// Same as [`state_table::transition_to_in_progress`].
    pub async fn begin_dispatch(
        &self,
        intent_id: u64,
    ) -> Result<state_table::TransitionOutcome, StateError> {
        let mut guard = self.db.lock().await;
        let now = chrono::Utc::now();
        state_table::transition_to_in_progress(&mut guard.conn, intent_id, now)
    }

    /// Transition `intent_id` from `in_progress` to a terminal state.
    ///
    /// Returns the typed [`state_table::TransitionOutcome`] (NOT collapsed
    /// into a generic `Result<(), _>`). `OperatorClear` is the typed cancel
    /// signal the runner reacts to per REQ-STATE-10b.
    ///
    /// Contract: when `terminal == TerminalState::Failed`, `error` MUST be
    /// `Some`. The lower-level helper would panic in that case; this facade
    /// surfaces a typed [`StateError::FailedRequiresError`] before any DB
    /// work happens, so a runner bug does not crash the worker pool.
    ///
    /// # Errors
    ///
    /// - [`StateError::FailedRequiresError`] when `terminal` is `Failed` and
    ///   `error` is `None`. The state row is not modified.
    /// - Otherwise, same as [`state_table::transition_to_terminal`].
    pub async fn complete(
        &self,
        intent_id: u64,
        terminal: state_table::TerminalState,
        error: Option<&crate::backend::BackendError>,
    ) -> Result<state_table::TransitionOutcome, StateError> {
        // Contract enforcement BEFORE we touch the DB. The lower-level
        // helper panics in this case; promoting it to a typed error here
        // keeps the facade panic-free.
        if matches!(terminal, state_table::TerminalState::Failed) && error.is_none() {
            return Err(StateError::FailedRequiresError);
        }

        let mut guard = self.db.lock().await;
        let now = chrono::Utc::now();
        state_table::transition_to_terminal(&mut guard.conn, intent_id, terminal, error, now)
    }

    /// List all rows in `state='pending'` joined with their `intents` row.
    ///
    /// Used by the orphaned-pending check at startup (REQ-RUNNER-12b).
    ///
    /// # Errors
    ///
    /// Same as [`state_table::list_pending`].
    pub async fn pending_orphans(&self) -> Result<Vec<IntentRow>, StateError> {
        let guard = self.db.lock().await;
        state_table::list_pending(&guard.conn)
    }

    /// List all rows in `state='in_progress'` joined with their `intents` row.
    ///
    /// Used by the recovery sweep at startup (REQ-RUNNER-11a).
    ///
    /// # Errors
    ///
    /// Same as [`state_table::list_in_progress`].
    pub async fn in_progress_records(&self) -> Result<Vec<IntentRow>, StateError> {
        let guard = self.db.lock().await;
        state_table::list_in_progress(&guard.conn)
    }

    /// List terminal rows (`succeeded`, `failed`, `malformed`) in `dir_name`.
    ///
    /// Used by the stale-terminal sweep applied in plan 3 (REQ-RESPONSE-22a).
    ///
    /// # Errors
    ///
    /// Same as [`state_table::list_terminal_by_dir`].
    pub async fn terminal_in_dir(
        &self,
        dir_name: &str,
    ) -> Result<Vec<state_table::TerminalRow>, StateError> {
        let guard = self.db.lock().await;
        state_table::list_terminal_by_dir(&guard.conn, dir_name)
    }

    /// Look up an `intent_id` by natural key `(dir_name, filename)`.
    ///
    /// Returns `Ok(None)` when no row matches. Convenience over
    /// [`Self::lookup_by_id`] when the caller already has the natural key.
    ///
    /// # Errors
    ///
    /// Same as [`intents::lookup_by_natural_key`].
    pub async fn lookup_natural_key(
        &self,
        dir_name: &str,
        filename: &str,
    ) -> Result<Option<u64>, StateError> {
        let guard = self.db.lock().await;
        Ok(
            intents::lookup_by_natural_key(&guard.conn, dir_name, filename)?
                .map(|row| row.intent_id),
        )
    }

    /// Look up the full [`IntentRow`] by `intent_id`.
    ///
    /// Returns `Ok(None)` when no row matches.
    ///
    /// # Errors
    ///
    /// Same as [`intents::lookup_by_id`].
    pub async fn lookup_by_id(&self, intent_id: u64) -> Result<Option<IntentRow>, StateError> {
        let guard = self.db.lock().await;
        intents::lookup_by_id(&guard.conn, intent_id)
    }

    /// Sweep every `in_progress` row to `failed` with the supplied error
    /// fields.
    ///
    /// Plan step 7. Wraps [`state_table::sweep_in_progress_to_failed`] inside
    /// the manager's lock so the sweep serializes against ordinary
    /// transitions.
    ///
    /// # Errors
    ///
    /// Same as [`state_table::sweep_in_progress_to_failed`].
    pub async fn sweep_in_progress_to_failed(
        &self,
        error_code: &str,
        error_message: &str,
    ) -> Result<Vec<IntentRow>, StateError> {
        let mut guard = self.db.lock().await;
        let now = chrono::Utc::now();
        state_table::sweep_in_progress_to_failed(&mut guard.conn, error_code, error_message, now)
    }

    /// List joined `intents`+`state` rows, optionally filtered by `dir_name`
    /// and/or `state`. Backs the `state list` CLI subcommand.
    ///
    /// `state_filter` is the wire spelling stored in the `state.state` column
    /// (`pending`, `in_progress`, `succeeded`, `failed`, `malformed`); the CLI
    /// validates the value before calling.
    ///
    /// Output order is stable: `intent_id` ascending. The query uses the same
    /// join shape as the existing list helpers so the output is consistent
    /// with `terminal_in_dir` and `pending_orphans`.
    ///
    /// # Errors
    ///
    /// - [`StateError::Sqlite`] for any rusqlite failure.
    /// - [`StateError::TimestampParse`] if any timestamp cannot be parsed.
    /// - [`StateError::InvalidStateValue`] if a stored `state` value falls
    ///   outside the documented enum.
    pub async fn list(
        &self,
        dir_filter: Option<&str>,
        state_filter: Option<&str>,
    ) -> Result<Vec<cli::ListRow>, StateError> {
        let guard = self.db.lock().await;
        cli::query_list(&guard.conn, dir_filter, state_filter)
    }

    /// Look up a single record (joined `intents` + `state`) by `intent_id`.
    /// Backs the `state show` subcommand.
    ///
    /// Returns `Ok(None)` when no `intents` row matches. When the `intents`
    /// row exists but the `state` row was cleared, the state-shaped fields on
    /// the returned [`cli::ShowRow`] are `None` so the CLI can render
    /// "intent present, state cleared" rather than a 404.
    ///
    /// # Errors
    ///
    /// - [`StateError::Sqlite`] for any rusqlite failure.
    /// - [`StateError::TimestampParse`] if any timestamp cannot be parsed.
    /// - [`StateError::InvalidStateValue`] if a stored `state` value falls
    ///   outside the documented enum.
    pub async fn show(&self, intent_id: u64) -> Result<Option<cli::ShowRow>, StateError> {
        let guard = self.db.lock().await;
        cli::query_show(&guard.conn, intent_id)
    }

    /// DELETE the `state` row for `intent_id`, leaving the `intents` row in
    /// place (REQ-STATE-12 clear semantics). Backs `state clear`.
    ///
    /// `force == false` refuses to clear a row in `in_progress` to protect a
    /// running dispatch; the CLI surfaces this as
    /// [`StateError::ClearRefusedInProgress`]. Single transaction (REQ-STATE-13).
    ///
    /// # Errors
    ///
    /// - [`StateError::IntentNotFound`] if no `intents` row exists for
    ///   `intent_id`.
    /// - [`StateError::ClearRefusedInProgress`] if the row is `in_progress`
    ///   and `force` is false.
    /// - [`StateError::Sqlite`] for rusqlite failures.
    /// - [`StateError::InvalidStateValue`] if the row's `state` is unknown.
    pub async fn clear(&self, intent_id: u64, force: bool) -> Result<(), StateError> {
        let mut guard = self.db.lock().await;
        cli::clear_state_row(&mut guard.conn, intent_id, force)
    }

    /// UPDATE the `state` row for `intent_id` to `failed` with an
    /// operator-supplied message. Backs `state mark-failed`.
    ///
    /// Accepts rows in `pending` and `in_progress`; refuses `succeeded`,
    /// `failed`, and `malformed` regardless of any flag. REQ-STATE-12
    /// disallows a `--force` override on terminal records: rewriting a
    /// terminal row to `failed` would corrupt audit history.
    ///
    /// `error_code` is hard-coded to the snake-case spelling of
    /// [`crate::backend::BackendErrorCode::Internal`] (`"internal"`) since the
    /// failure is an operator action, not a backend response. Single
    /// transaction (REQ-STATE-13).
    ///
    /// # Errors
    ///
    /// - [`StateError::IntentNotFound`] if no `intents` row exists.
    /// - [`StateError::MarkFailedRefusedTerminal`] if the row is already in
    ///   `succeeded`, `failed`, or `malformed`.
    /// - [`StateError::Sqlite`] for rusqlite failures.
    /// - [`StateError::InvalidStateValue`] if the row's `state` is unknown.
    pub async fn mark_failed(
        &self,
        intent_id: u64,
        message: Option<&str>,
    ) -> Result<(), StateError> {
        let mut guard = self.db.lock().await;
        let now = chrono::Utc::now();
        cli::mark_state_failed(&mut guard.conn, intent_id, message, now)
    }

    /// Read the current schema version. Backs `db version`.
    ///
    /// # Errors
    ///
    /// Propagates [`StateError::Migration`] when the bookkeeping table read
    /// fails.
    pub async fn schema_version(&self) -> Result<u32, StateError> {
        let guard = self.db.lock().await;
        Ok(schema::current_version(&guard.conn)?)
    }

    /// Sweep `pending` rows whose intent file is no longer present on disk.
    ///
    /// Plan step 7. The closure is called inside the write transaction; keep
    /// it cheap (single existence probe, no retries). See
    /// [`state_table::sweep_pending_with_missing_files`] for the contract.
    ///
    /// # Errors
    ///
    /// Same as [`state_table::sweep_pending_with_missing_files`].
    pub async fn sweep_pending_with_missing_files<F>(
        &self,
        error_code: &str,
        error_message: &str,
        file_check: F,
    ) -> Result<Vec<IntentRow>, StateError>
    where
        F: Fn(&IntentRow) -> bool + Send,
    {
        let mut guard = self.db.lock().await;
        let now = chrono::Utc::now();
        state_table::sweep_pending_with_missing_files(
            &mut guard.conn,
            error_code,
            error_message,
            now,
            file_check,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use rusqlite::params;
    use tempfile::tempdir;

    fn max_known_version() -> u32 {
        MIGRATIONS.iter().map(|m| m.version).max().unwrap_or(0)
    }

    // open() creates the DB file when absent under an existing parent dir.
    #[test]
    fn open_creates_db_when_absent() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("state.sqlite");
        assert!(!path.exists(), "precondition: file should not exist yet");

        let db = StateDb::open(&path).expect("open should create the DB");

        assert!(path.exists(), "DB file should exist after open");
        assert_eq!(db.path(), path.as_path());
    }

    // open() against an existing DB succeeds and the schema is intact.
    #[test]
    fn open_reuses_existing_db() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("state.sqlite");

        {
            let db = StateDb::open(&path).expect("first open");
            assert_eq!(
                schema::current_version(db.conn()).expect("read version"),
                max_known_version()
            );
        }

        let db = StateDb::open(&path).expect("second open");
        assert_eq!(
            schema::current_version(db.conn()).expect("read version after reopen"),
            max_known_version()
        );

        // Sanity: tables created on the first open are still there.
        let tables: Vec<String> = {
            let mut stmt = db
                .conn()
                .prepare(
                    "SELECT name FROM sqlite_master \
                     WHERE type = 'table' AND name NOT LIKE 'sqlite_%' \
                     ORDER BY name",
                )
                .expect("prepare table list");
            let rows = stmt
                .query_map([], |row| row.get::<_, String>(0))
                .expect("query");
            rows.collect::<Result<_, _>>().expect("collect")
        };
        assert!(tables.iter().any(|t| t == "intents"));
        assert!(tables.iter().any(|t| t == "state"));
        assert!(tables.iter().any(|t| t == "schema_migrations"));
    }

    // Missing parent directory is a hard error and does NOT create the file.
    #[test]
    fn open_refuses_when_parent_dir_missing() {
        let dir = tempdir().expect("tempdir");
        let missing = dir.path().join("subdir");
        let path = missing.join("state.sqlite");
        assert!(!missing.exists(), "precondition: subdir absent");

        let err = StateDb::open(&path).expect_err("must refuse");
        match err {
            StateError::ParentMissing { path: reported } => {
                assert_eq!(reported, missing);
            }
            other => panic!("expected ParentMissing, got {other:?}"),
        }

        assert!(!path.exists(), "DB file must not be created on refusal");
        assert!(!missing.exists(), "subdir must not be created on refusal");
    }

    // A path whose parent is the current dir (no parent component) is fine.
    // We give it an absolute path with an existing parent to keep the test
    // hermetic without manipulating cwd.
    #[test]
    fn open_succeeds_for_path_under_existing_parent() {
        let dir = tempdir().expect("tempdir");
        // Bare filename in an existing tempdir, joined to absolute path.
        let path = dir.path().join("bare.db");
        let db = StateDb::open(&path).expect("open should succeed");
        assert_eq!(db.path(), path.as_path());
    }

    // All four pragmas take effect after open().
    #[test]
    fn open_applies_all_four_pragmas() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("state.sqlite");
        let db = StateDb::open(&path).expect("open");

        let journal: String = db
            .conn()
            .pragma_query_value(None, "journal_mode", |row| row.get::<_, String>(0))
            .expect("read journal_mode");
        assert!(
            journal.eq_ignore_ascii_case("wal"),
            "journal_mode should be wal, got {journal:?}"
        );

        let sync: i64 = db
            .conn()
            .pragma_query_value(None, "synchronous", |row| row.get::<_, i64>(0))
            .expect("read synchronous");
        assert_eq!(sync, 1, "synchronous should be NORMAL (1)");

        let fk: i64 = db
            .conn()
            .pragma_query_value(None, "foreign_keys", |row| row.get::<_, i64>(0))
            .expect("read foreign_keys");
        assert_eq!(fk, 1, "foreign_keys should be ON (1)");

        let busy: i64 = db
            .conn()
            .pragma_query_value(None, "busy_timeout", |row| row.get::<_, i64>(0))
            .expect("read busy_timeout");
        assert_eq!(busy, 5000, "busy_timeout should be 5000ms");
    }

    // open() drives migrations to the binary's max version.
    #[test]
    fn open_runs_migrations_to_max() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("state.sqlite");
        let db = StateDb::open(&path).expect("open");

        assert_eq!(
            schema::current_version(db.conn()).expect("read version"),
            max_known_version()
        );
    }

    // A DB whose recorded version is past the binary's max is refused, and
    // open() does not mutate the DB.
    #[test]
    fn open_on_future_version_db_is_refused() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("state.sqlite");

        // Bring the DB up to the binary's max so schema_migrations exists.
        {
            let _db = StateDb::open(&path).expect("baseline open");
        }

        // Now seed a future-version row using a raw connection.
        let binary_max = max_known_version();
        let future = binary_max + 1;
        {
            let conn = Connection::open(&path).expect("raw open for seeding");
            conn.execute(
                "INSERT INTO schema_migrations(version, applied_at) VALUES (?, ?)",
                params![future, "2030-01-01T00:00:00Z"],
            )
            .expect("seed future row");
        }

        // Snapshot the schema_migrations rows before the failing open.
        let before_rows: Vec<i64> = {
            let conn = Connection::open(&path).expect("raw open for snapshot");
            let mut stmt = conn
                .prepare("SELECT version FROM schema_migrations ORDER BY version")
                .expect("prepare");
            let rows = stmt
                .query_map([], |row| row.get::<_, i64>(0))
                .expect("query");
            rows.collect::<Result<Vec<_>, _>>().expect("collect")
        };
        assert!(before_rows.contains(&i64::from(future)));

        let err = StateDb::open(&path).expect_err("future-version DB must be refused");
        match err {
            StateError::Migration(MigrationError::FutureVersion { db, binary }) => {
                assert_eq!(db, future);
                assert_eq!(binary, binary_max);
            }
            other => panic!("expected Migration(FutureVersion), got {other:?}"),
        }

        // DB is unchanged: same row set.
        let after_rows: Vec<i64> = {
            let conn = Connection::open(&path).expect("raw open for snapshot");
            let mut stmt = conn
                .prepare("SELECT version FROM schema_migrations ORDER BY version")
                .expect("prepare");
            let rows = stmt
                .query_map([], |row| row.get::<_, i64>(0))
                .expect("query");
            rows.collect::<Result<Vec<_>, _>>().expect("collect")
        };
        assert_eq!(before_rows, after_rows);
    }

    // Re-opening preserves WAL mode (regression guard for the journal_mode
    // verification path: WAL is sticky, so the second open's read-back must
    // continue to see "wal").
    #[test]
    fn open_pragmas_remain_wal_after_reopen() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("state.sqlite");
        {
            let _db = StateDb::open(&path).expect("first open");
        }
        let db = StateDb::open(&path).expect("second open");
        let journal: String = db
            .conn()
            .pragma_query_value(None, "journal_mode", |row| row.get::<_, String>(0))
            .expect("read journal_mode");
        assert!(journal.eq_ignore_ascii_case("wal"));
    }

    // ---- StateManager facade tests (Phase 6) ----
    //
    // The async tests share a small set of helpers: a tempdir-backed
    // StateManager and a separate read-only `Connection` against the same
    // path so we can inspect DB state outside the manager's lock. The
    // separate-connection pattern is what the three-transaction test relies
    // on to verify the lifecycle is observable as three independent commits.

    use crate::backend::{BackendError, BackendErrorCode};
    use crate::state::state_table::{TerminalState, TransitionOutcome};

    /// Spin up a `StateManager` against a fresh tempfile DB. Returns the
    /// manager, the path (so tests can open a side-channel `Connection`),
    /// and the `TempDir` keeper to keep the directory alive.
    fn fresh_manager() -> (tempfile::TempDir, std::path::PathBuf, StateManager) {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("state.sqlite");
        let mgr = StateManager::open(&path).expect("open manager");
        (dir, path, mgr)
    }

    /// Count rows in the `intents` table via a side-channel connection.
    fn count_intents(path: &std::path::Path) -> i64 {
        let conn = Connection::open(path).expect("side-channel open");
        conn.query_row("SELECT COUNT(*) FROM intents", [], |row| row.get(0))
            .expect("count")
    }

    /// Read the raw `state` value for `intent_id` via a side-channel connection.
    fn read_state(path: &std::path::Path, intent_id: u64) -> Option<String> {
        let conn = Connection::open(path).expect("side-channel open");
        let id_signed = i64::try_from(intent_id).expect("signed");
        conn.query_row(
            "SELECT state FROM state WHERE intent_id = ?1",
            params![id_signed],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .expect("query state")
    }

    /// Read `(state, error_code, error_message)` for `intent_id`.
    fn read_state_full(
        path: &std::path::Path,
        intent_id: u64,
    ) -> Option<(String, Option<String>, Option<String>)> {
        let conn = Connection::open(path).expect("side-channel open");
        let id_signed = i64::try_from(intent_id).expect("signed");
        conn.query_row(
            "SELECT state, error_code, error_message FROM state WHERE intent_id = ?1",
            params![id_signed],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .expect("query state")
    }

    /// Delete the `state` row for an `intent_id` via a side-channel
    /// connection, simulating an operator `state clear`. The manager's lock
    /// must NOT be held when this runs (`SQLite` would block on the WAL write
    /// lock); tests that use this helper drop the manager's reference first.
    fn delete_state_row(path: &std::path::Path, intent_id: u64) {
        let conn = Connection::open(path).expect("side-channel open");
        let id_signed = i64::try_from(intent_id).expect("signed");
        conn.execute("DELETE FROM state WHERE intent_id = ?1", params![id_signed])
            .expect("delete state row");
    }

    // ---- observe ----

    #[tokio::test]
    async fn observe_inserts_both_rows_on_first_call() {
        let (_dir, path, mgr) = fresh_manager();
        let id = mgr.observe("dirA", "a.md", "hash1").await.expect("observe");

        assert_eq!(count_intents(&path), 1);
        assert_eq!(read_state(&path, id).as_deref(), Some("pending"));
    }

    #[tokio::test]
    async fn observe_is_idempotent_when_state_row_exists() {
        let (_dir, path, mgr) = fresh_manager();
        let id1 = mgr
            .observe("dirA", "a.md", "hash1")
            .await
            .expect("observe 1");
        let id2 = mgr
            .observe("dirA", "a.md", "hash1")
            .await
            .expect("observe 2");
        assert_eq!(id1, id2);
        assert_eq!(count_intents(&path), 1, "should not duplicate intents");
        // Still pending, untouched.
        assert_eq!(read_state(&path, id1).as_deref(), Some("pending"));
    }

    #[tokio::test]
    async fn observe_recreates_state_row_after_clear() {
        let (_dir, path, mgr) = fresh_manager();
        let id = mgr
            .observe("dirA", "a.md", "hash1")
            .await
            .expect("observe 1");
        // Drive it forward so we can verify the post-clear path lands at
        // pending again, not at whatever it was.
        let outcome = mgr.begin_dispatch(id).await.expect("begin");
        assert_eq!(outcome, TransitionOutcome::Applied);

        // Operator clears.
        delete_state_row(&path, id);
        assert!(read_state(&path, id).is_none());

        // Re-observe with the SAME natural key. Same intent_id; new state row
        // at pending. This is REQ-STATE-10a case 3 / REQ-RUNNER-23.
        let id2 = mgr
            .observe("dirA", "a.md", "hash2")
            .await
            .expect("observe 2");
        assert_eq!(id2, id, "intent_id must be reused after clear");
        assert_eq!(count_intents(&path), 1);
        assert_eq!(read_state(&path, id).as_deref(), Some("pending"));
    }

    #[tokio::test]
    async fn observe_distinguishes_natural_keys() {
        let (_dir, _path, mgr) = fresh_manager();
        let id_a = mgr
            .observe("dirA", "shared.md", "hash")
            .await
            .expect("observe a");
        let id_b = mgr
            .observe("dirB", "shared.md", "hash")
            .await
            .expect("observe b");
        assert_ne!(id_a, id_b);
    }

    // ---- begin_dispatch ----

    #[tokio::test]
    async fn begin_dispatch_returns_applied_for_pending() {
        let (_dir, path, mgr) = fresh_manager();
        let id = mgr.observe("dirA", "a.md", "h").await.expect("observe");
        let outcome = mgr.begin_dispatch(id).await.expect("begin");
        assert_eq!(outcome, TransitionOutcome::Applied);
        assert_eq!(read_state(&path, id).as_deref(), Some("in_progress"));
    }

    #[tokio::test]
    async fn begin_dispatch_returns_operator_clear_when_row_absent() {
        let (_dir, path, mgr) = fresh_manager();
        let id = mgr.observe("dirA", "a.md", "h").await.expect("observe");
        delete_state_row(&path, id);
        let outcome = mgr.begin_dispatch(id).await.expect("begin");
        assert_eq!(outcome, TransitionOutcome::OperatorClear);
        assert!(read_state(&path, id).is_none());
    }

    #[tokio::test]
    async fn begin_dispatch_returns_stale_when_row_in_progress() {
        let (_dir, _path, mgr) = fresh_manager();
        let id = mgr.observe("dirA", "a.md", "h").await.expect("observe");
        let first = mgr.begin_dispatch(id).await.expect("first");
        assert_eq!(first, TransitionOutcome::Applied);
        let second = mgr.begin_dispatch(id).await.expect("second");
        assert_eq!(
            second,
            TransitionOutcome::Stale {
                observed: "in_progress".to_string()
            }
        );
    }

    // ---- complete ----

    #[tokio::test]
    async fn complete_with_succeeded_clears_error_columns() {
        let (_dir, path, mgr) = fresh_manager();
        let id = mgr.observe("dirA", "a.md", "h").await.expect("observe");
        mgr.begin_dispatch(id).await.expect("begin");

        let outcome = mgr
            .complete(id, TerminalState::Succeeded, None)
            .await
            .expect("complete");
        assert_eq!(outcome, TransitionOutcome::Applied);

        let (state, code, msg) = read_state_full(&path, id).expect("row present");
        assert_eq!(state, "succeeded");
        assert!(code.is_none());
        assert!(msg.is_none());
    }

    #[tokio::test]
    async fn complete_with_failed_populates_error_code_and_message() {
        let (_dir, path, mgr) = fresh_manager();
        let id = mgr.observe("dirA", "a.md", "h").await.expect("observe");
        mgr.begin_dispatch(id).await.expect("begin");

        let err = BackendError::new(BackendErrorCode::Transport, "broken pipe", 250, true);
        let outcome = mgr
            .complete(id, TerminalState::Failed, Some(&err))
            .await
            .expect("complete");
        assert_eq!(outcome, TransitionOutcome::Applied);

        let (state, code, msg) = read_state_full(&path, id).expect("row present");
        assert_eq!(state, "failed");
        assert_eq!(code.as_deref(), Some("transport"));
        assert_eq!(msg.as_deref(), Some("broken pipe"));
    }

    #[tokio::test]
    async fn complete_with_failed_and_no_error_returns_failed_requires_error() {
        let (_dir, path, mgr) = fresh_manager();
        let id = mgr.observe("dirA", "a.md", "h").await.expect("observe");
        mgr.begin_dispatch(id).await.expect("begin");

        let err = mgr
            .complete(id, TerminalState::Failed, None)
            .await
            .expect_err("must reject Failed without BackendError");
        assert!(matches!(err, StateError::FailedRequiresError));

        // The row is unchanged: still in_progress with NULL error fields.
        let (state, code, msg) = read_state_full(&path, id).expect("row present");
        assert_eq!(state, "in_progress");
        assert!(code.is_none());
        assert!(msg.is_none());
    }

    #[tokio::test]
    async fn complete_with_malformed_with_error_populates_message_only() {
        let (_dir, path, mgr) = fresh_manager();
        let id = mgr.observe("dirA", "a.md", "h").await.expect("observe");
        mgr.begin_dispatch(id).await.expect("begin");

        let err = BackendError::new(BackendErrorCode::Protocol, "bad frontmatter", 5, false);
        let outcome = mgr
            .complete(id, TerminalState::Malformed, Some(&err))
            .await
            .expect("complete");
        assert_eq!(outcome, TransitionOutcome::Applied);

        let (state, code, msg) = read_state_full(&path, id).expect("row present");
        assert_eq!(state, "malformed");
        assert!(code.is_none(), "Malformed must not set error_code");
        assert_eq!(msg.as_deref(), Some("bad frontmatter"));
    }

    #[tokio::test]
    async fn complete_with_malformed_without_error_writes_null_message() {
        let (_dir, path, mgr) = fresh_manager();
        let id = mgr.observe("dirA", "a.md", "h").await.expect("observe");
        mgr.begin_dispatch(id).await.expect("begin");

        let outcome = mgr
            .complete(id, TerminalState::Malformed, None)
            .await
            .expect("complete");
        assert_eq!(outcome, TransitionOutcome::Applied);

        let (state, code, msg) = read_state_full(&path, id).expect("row present");
        assert_eq!(state, "malformed");
        assert!(code.is_none());
        assert!(msg.is_none());
    }

    #[tokio::test]
    async fn complete_returns_operator_clear_when_row_absent() {
        let (_dir, path, mgr) = fresh_manager();
        let id = mgr.observe("dirA", "a.md", "h").await.expect("observe");
        mgr.begin_dispatch(id).await.expect("begin");
        delete_state_row(&path, id);

        let outcome = mgr
            .complete(id, TerminalState::Succeeded, None)
            .await
            .expect("complete");
        assert_eq!(outcome, TransitionOutcome::OperatorClear);
        assert!(read_state(&path, id).is_none());
    }

    // ---- listings ----

    #[tokio::test]
    async fn pending_orphans_returns_pending_rows_only() {
        let (_dir, _path, mgr) = fresh_manager();
        let id_p1 = mgr.observe("dirA", "p1.md", "h").await.expect("observe");
        let id_p2 = mgr.observe("dirA", "p2.md", "h").await.expect("observe");
        let id_ip = mgr.observe("dirA", "ip.md", "h").await.expect("observe");
        mgr.begin_dispatch(id_ip).await.expect("begin");

        let rows = mgr.pending_orphans().await.expect("pending");
        let ids: Vec<u64> = rows.iter().map(|r| r.intent_id).collect();
        assert_eq!(ids, vec![id_p1, id_p2]);
    }

    #[tokio::test]
    async fn in_progress_records_returns_in_progress_rows_only() {
        let (_dir, _path, mgr) = fresh_manager();
        let id_p = mgr.observe("dirA", "p.md", "h").await.expect("observe");
        let id_ip1 = mgr.observe("dirA", "ip1.md", "h").await.expect("observe");
        let id_ip2 = mgr.observe("dirA", "ip2.md", "h").await.expect("observe");
        mgr.begin_dispatch(id_ip1).await.expect("begin 1");
        mgr.begin_dispatch(id_ip2).await.expect("begin 2");

        let rows = mgr.in_progress_records().await.expect("in_progress");
        let mut ids: Vec<u64> = rows.iter().map(|r| r.intent_id).collect();
        ids.sort_unstable();
        let mut expected = vec![id_ip1, id_ip2];
        expected.sort_unstable();
        assert_eq!(ids, expected);
        // p stays out.
        assert!(!ids.contains(&id_p));
    }

    #[tokio::test]
    async fn terminal_in_dir_filters_correctly() {
        let (_dir, _path, mgr) = fresh_manager();
        // dirA: one succeeded, one pending.
        let id_target = mgr.observe("dirA", "s.md", "h").await.expect("observe");
        let _id_a_pending = mgr.observe("dirA", "p.md", "h").await.expect("observe");
        mgr.begin_dispatch(id_target).await.expect("begin");
        mgr.complete(id_target, TerminalState::Succeeded, None)
            .await
            .expect("complete");

        // dirB: one succeeded, must be excluded by terminal_in_dir("dirA").
        let other_dir_id = mgr.observe("dirB", "s.md", "h").await.expect("observe");
        mgr.begin_dispatch(other_dir_id).await.expect("begin");
        mgr.complete(other_dir_id, TerminalState::Succeeded, None)
            .await
            .expect("complete");

        let rows = mgr.terminal_in_dir("dirA").await.expect("terminal");
        let ids: Vec<u64> = rows.iter().map(|r| r.intent_id).collect();
        assert_eq!(ids, vec![id_target]);
    }

    // ---- lookups ----

    #[tokio::test]
    async fn lookup_natural_key_returns_intent_id_or_none() {
        let (_dir, _path, mgr) = fresh_manager();
        let miss = mgr
            .lookup_natural_key("nope", "missing.md")
            .await
            .expect("lookup");
        assert!(miss.is_none());

        let id = mgr.observe("dirA", "a.md", "h").await.expect("observe");
        let hit = mgr
            .lookup_natural_key("dirA", "a.md")
            .await
            .expect("lookup");
        assert_eq!(hit, Some(id));
    }

    #[tokio::test]
    async fn lookup_by_id_returns_row_or_none() {
        let (_dir, _path, mgr) = fresh_manager();
        let miss = mgr.lookup_by_id(999_999).await.expect("lookup");
        assert!(miss.is_none());

        let id = mgr.observe("dirA", "a.md", "h").await.expect("observe");
        let row = mgr.lookup_by_id(id).await.expect("lookup").expect("row");
        assert_eq!(row.intent_id, id);
        assert_eq!(row.dir_name, "dirA");
        assert_eq!(row.filename, "a.md");
    }

    // ---- sweeps ----

    #[tokio::test]
    async fn sweep_in_progress_to_failed_through_facade() {
        let (_dir, path, mgr) = fresh_manager();
        let id_a = mgr.observe("dirA", "a.md", "h").await.expect("observe");
        let id_b = mgr.observe("dirA", "b.md", "h").await.expect("observe");
        mgr.begin_dispatch(id_a).await.expect("begin a");
        mgr.begin_dispatch(id_b).await.expect("begin b");

        let swept = mgr
            .sweep_in_progress_to_failed("internal", "recovered after restart")
            .await
            .expect("sweep");
        let mut ids: Vec<u64> = swept.iter().map(|r| r.intent_id).collect();
        ids.sort_unstable();
        let mut expected = vec![id_a, id_b];
        expected.sort_unstable();
        assert_eq!(ids, expected);

        for id in [id_a, id_b] {
            let (state, code, msg) = read_state_full(&path, id).expect("row present");
            assert_eq!(state, "failed");
            assert_eq!(code.as_deref(), Some("internal"));
            assert_eq!(msg.as_deref(), Some("recovered after restart"));
        }
    }

    #[tokio::test]
    async fn sweep_pending_with_missing_files_through_facade() {
        let (_dir, path, mgr) = fresh_manager();
        let id_present = mgr
            .observe("dirA", "present.md", "h")
            .await
            .expect("observe");
        let id_missing = mgr
            .observe("dirA", "missing.md", "h")
            .await
            .expect("observe");

        let swept = mgr
            .sweep_pending_with_missing_files("internal", "intent file no longer present", |row| {
                row.filename != "missing.md"
            })
            .await
            .expect("sweep");
        let ids: Vec<u64> = swept.iter().map(|r| r.intent_id).collect();
        assert_eq!(ids, vec![id_missing]);

        assert_eq!(read_state(&path, id_present).as_deref(), Some("pending"));
        assert_eq!(read_state(&path, id_missing).as_deref(), Some("failed"));
    }

    // ---- three-transaction lifecycle ----

    #[tokio::test]
    async fn pending_then_in_progress_then_succeeded_is_three_independent_commits() {
        let (_dir, path, mgr) = fresh_manager();

        // Commit 1: observe → pending.
        let id = mgr.observe("dirA", "a.md", "h").await.expect("observe");
        // A side-channel reader sees `pending` as soon as observe returns,
        // proving the first commit happened independently.
        assert_eq!(read_state(&path, id).as_deref(), Some("pending"));

        // Commit 2: begin_dispatch → in_progress.
        let outcome = mgr.begin_dispatch(id).await.expect("begin");
        assert_eq!(outcome, TransitionOutcome::Applied);
        assert_eq!(
            read_state(&path, id).as_deref(),
            Some("in_progress"),
            "the second transaction must have committed before complete()"
        );

        // Commit 3: complete → succeeded.
        let outcome = mgr
            .complete(id, TerminalState::Succeeded, None)
            .await
            .expect("complete");
        assert_eq!(outcome, TransitionOutcome::Applied);
        assert_eq!(read_state(&path, id).as_deref(), Some("succeeded"));
    }

    // ---- Phase 8 gap: concurrent service + subcommand busy_timeout retry ----
    //
    // Plan step 10 final bullet (REQ-STATE-11): when one connection holds the
    // WAL write lock, a second connection must retry via `busy_timeout` and
    // ultimately succeed once the holder commits. Plan 5 wires the actual
    // service; for Phase 8 we simulate by opening a raw `rusqlite::Connection`
    // that holds an IMMEDIATE transaction while a `StateManager` write call
    // races for the lock on a separate runtime thread.
    //
    // Synchronization uses a `std::sync::Barrier` so the lock-holder thread
    // signals "lock acquired" before the writer call begins. We do NOT sleep
    // to "wait until the observe is retrying"; SQLite's `busy_timeout`
    // tolerates the writer arriving at any point during the 5000ms window.
    // The bounded `tokio::time::timeout(3s, ...)` guards against a regression
    // where `busy_timeout` is dropped to zero or the lock is never released.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_holder_and_observe_resolves_via_busy_timeout() {
        use std::sync::Arc;
        use std::time::Duration;

        let (_dir, path, mgr) = fresh_manager();

        let barrier = Arc::new(std::sync::Barrier::new(2));

        // Holder thread: opens its own connection, sets the busy_timeout the
        // service uses, BEGIN IMMEDIATE + a real write to acquire the WAL
        // write lock. Signals via the barrier, holds for a bounded interval,
        // commits, releases the connection.
        let holder_path = path.clone();
        let holder_barrier = Arc::clone(&barrier);
        let holder = std::thread::spawn(move || {
            let mut conn = Connection::open(&holder_path).expect("holder open");
            // Match the service's pragmas so contention semantics line up.
            conn.busy_timeout(Duration::from_secs(5))
                .expect("set busy_timeout");

            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .expect("begin immediate");
            // A real write inside the transaction guarantees the WAL write
            // lock is held; BEGIN IMMEDIATE alone already takes it, but the
            // INSERT makes the contention unmistakable.
            tx.execute(
                "INSERT INTO intents (dir_name, filename, created_at) VALUES (?, ?, ?)",
                params!["holder-dir", "holder.md", "2026-05-09T00:00:00Z"],
            )
            .expect("holder insert");

            // Tell the writer side: lock is held; race begins now.
            holder_barrier.wait();

            // Hold the lock briefly so the writer's first attempt observes
            // SQLITE_BUSY and enters busy_timeout retry. 200 ms is well under
            // the 5_000 ms budget and well under the test's 3 s outer bound.
            std::thread::sleep(Duration::from_millis(200));

            tx.commit().expect("holder commit");
        });

        // Wait for the holder to acquire the lock before issuing the writer.
        // The barrier crosses sync/async cleanly because std::sync::Barrier
        // is just a parking primitive; the await-less wait blocks the runtime
        // worker thread momentarily, which is acceptable on multi_thread.
        let starter = Arc::clone(&barrier);
        tokio::task::spawn_blocking(move || starter.wait())
            .await
            .expect("barrier wait join");

        // Now race for the lock. The call must succeed via busy_timeout
        // retry, not error with SQLITE_BUSY. Bounded by 3 seconds total.
        let observe_outcome =
            tokio::time::timeout(Duration::from_secs(3), mgr.observe("dirA", "a.md", "h"))
                .await
                .expect("observe must complete within busy_timeout window")
                .expect("observe must succeed once holder commits");

        // The holder's INSERT also produced an intents row; assert both rows
        // exist and the writer's row has a state record at pending. This
        // proves the writer's transaction actually committed (not just that
        // the call returned).
        holder.join().expect("holder thread join");

        assert_eq!(
            count_intents(&path),
            2,
            "holder + observe should each produce one intents row"
        );
        assert_eq!(
            read_state(&path, observe_outcome).as_deref(),
            Some("pending"),
            "observe must have committed its state row"
        );
    }

    // ---- Phase 8 gap: Debug impls on StateDb / StateManager ----
    //
    // The manual Debug impls (mod.rs:243, 246-247 for StateDb; 428, 433 for
    // StateManager) elide the rusqlite Connection (which has no Debug). They
    // exist so the crate-level `clippy::missing_debug_implementations` lint is
    // satisfied without printing connection internals; a smoke test ensures
    // the formatter calls don't panic and produce a reasonable shape.
    #[test]
    fn state_db_debug_impl_elides_connection() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("debug.sqlite");
        let db = StateDb::open(&path).expect("open");
        let rendered = format!("{db:?}");
        assert!(rendered.contains("StateDb"), "got: {rendered}");
        assert!(rendered.contains("path"), "got: {rendered}");
    }

    // Phase 8 gap: PragmaRejected branch coverage (lines 354-359 for
    // journal_mode). SQLite's `:memory:` connection cannot enable WAL — the
    // pragma_update silently keeps it in "memory" mode, which the read-back
    // verification correctly flags as a rejection. This is the only ergonomic
    // way to drive the verify-after-set guard from a test without monkey-
    // patching SQLite. The remaining three pragmas (synchronous, foreign_keys,
    // busy_timeout) accept any setting on `:memory:`; their PragmaRejected
    // branches remain coverage-uncovered (defensive, no commercially
    // available SQLite build refuses them).
    #[test]
    fn open_in_memory_db_surfaces_pragma_rejected_for_journal_mode() {
        // Path::new(":memory:") is the SQLite sentinel for an in-memory DB.
        // The parent-component check passes (no parent) and Connection::open
        // accepts the sentinel; only the WAL read-back fails.
        let path = std::path::Path::new(":memory:");
        let err = StateDb::open(path).expect_err("in-memory DB should refuse WAL");
        match err {
            StateError::PragmaRejected {
                name,
                expected,
                observed,
            } => {
                assert_eq!(name, "journal_mode");
                assert_eq!(expected, "wal");
                assert!(
                    observed.eq_ignore_ascii_case("memory"),
                    "expected `memory` for in-memory DB, got {observed:?}"
                );
            }
            other => panic!("expected PragmaRejected, got {other:?}"),
        }
    }

    #[test]
    fn state_manager_debug_impl_does_not_panic() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("debug.sqlite");
        let mgr = StateManager::open(&path).expect("open mgr");
        let rendered = format!("{mgr:?}");
        assert!(rendered.contains("StateManager"), "got: {rendered}");
    }

    // ---- Phase 8 gap: forward-migration round-trip fidelity ----
    //
    // Plan step 10 bullet 4: "Forward migration from version 0 to current
    // produces same schema as fresh open." Existing tests cover that
    // `apply_pending` advances the version (schema.rs) and that `StateDb::open`
    // does the same (`open_runs_migrations_to_max`), but no test asserts the
    // resulting schema fingerprint is identical between the two entry points.
    // This guard catches divergence introduced by, e.g., adding `CREATE INDEX`
    // statements to one path but not the other.
    #[test]
    fn fresh_open_and_apply_pending_produce_identical_schema() {
        // Compare the schema dump (CREATE TABLE / CREATE INDEX statements
        // sorted by name). `sqlite_master.sql` returns the original DDL
        // verbatim; sorting by `name` makes the comparison deterministic.
        // `sqlite_sequence` and other auto-tables are excluded.
        fn schema_fingerprint(conn: &Connection) -> Vec<(String, String)> {
            let mut stmt = conn
                .prepare(
                    "SELECT name, COALESCE(sql, '') \
                     FROM sqlite_master \
                     WHERE type IN ('table', 'index') \
                       AND name NOT LIKE 'sqlite_%' \
                     ORDER BY name",
                )
                .expect("prepare fingerprint");
            let rows = stmt
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .expect("query fingerprint");
            rows.collect::<Result<_, _>>().expect("collect fingerprint")
        }

        // Path A: bare `Connection` driven only by `apply_pending`.
        let dir_a = tempdir().expect("tempdir a");
        let path_a = dir_a.path().join("apply.sqlite");
        let mut conn_a = Connection::open(&path_a).expect("open a");
        schema::apply_pending(&mut conn_a).expect("apply_pending");

        // Path B: full `StateDb::open` (pragmas + migrations).
        let dir_b = tempdir().expect("tempdir b");
        let path_b = dir_b.path().join("open.sqlite");
        let db_b = StateDb::open(&path_b).expect("open b");

        let fp_a = schema_fingerprint(&conn_a);
        let fp_b = schema_fingerprint(db_b.conn());

        assert_eq!(
            fp_a, fp_b,
            "apply_pending and StateDb::open must produce identical schemas"
        );
        // Sanity: at least the three expected tables landed.
        let names: Vec<&String> = fp_a.iter().map(|(n, _)| n).collect();
        for expected in ["intents", "schema_migrations", "state"] {
            assert!(
                names.iter().any(|n| n.as_str() == expected),
                "expected table {expected} missing from fingerprint: {names:?}"
            );
        }
    }
}
