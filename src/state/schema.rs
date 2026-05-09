//! Schema DDL constants and the migration runner.
//!
//! Owns three things:
//!
//! 1. The pinned v1 DDL string ([`V1_SCHEMA_SQL`]). The text is verbatim from
//!    plan 2 step 3 of the state-db-choice spec; do not reorder columns or
//!    rename them without spawning a new migration.
//! 2. The append-only migration list [`MIGRATIONS`] (REQ-STATE-15, REQ-STATE-17).
//! 3. The migration runner ([`apply_pending`], [`current_version`]).
//!
//! Future migrations append a new [`Migration`] entry to [`MIGRATIONS`]; never
//! edit a published migration (REQ-STATE-17). Forward-only: the runner does not
//! support down migrations in v1.

use chrono::{SecondsFormat, Utc};
use rusqlite::{params, Connection};
use thiserror::Error;

/// Pinned DDL for schema version 1.
///
/// The exact text from plan 2 step 3 of the state-db-choice spec. The
/// trailing comment is documentation that travels with the schema, not a
/// behavior note: it explains why the index set on `state` is minimal.
pub const V1_SCHEMA_SQL: &str = r"CREATE TABLE IF NOT EXISTS schema_migrations (
    version INTEGER PRIMARY KEY,
    applied_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS intents (
    intent_id INTEGER PRIMARY KEY,
    dir_name TEXT NOT NULL,
    filename TEXT NOT NULL,
    created_at TEXT NOT NULL
);

CREATE UNIQUE INDEX IF NOT EXISTS idx_intents_natural_key
    ON intents (dir_name, filename);

CREATE TABLE IF NOT EXISTS state (
    intent_id INTEGER PRIMARY KEY,
    state TEXT NOT NULL CHECK (state IN ('pending','in_progress','succeeded','failed','malformed')),
    content_hash TEXT NOT NULL,
    started_at TEXT,
    ended_at TEXT,
    error_code TEXT,
    error_message TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    FOREIGN KEY (intent_id) REFERENCES intents(intent_id) ON DELETE CASCADE
);

CREATE INDEX IF NOT EXISTS idx_state_dirname_state
    ON state (intent_id);
-- Recovery and dir-list queries join on intents; the unique index on (dir_name, filename)
-- and the state PK are sufficient for the access patterns in REQ-STATE-9.
";

/// One forward-only schema migration.
///
/// `version` is the schema version this migration produces (the value that
/// gets recorded in `schema_migrations` after a successful apply). `up_sql` is
/// the DDL/DML batch executed inside a single transaction.
pub struct Migration {
    /// Version number this migration upgrades the DB to.
    pub version: u32,
    /// SQL batch (DDL plus any seeding DML) to execute for this migration.
    pub up_sql: &'static str,
}

/// The full ordered migration list known to this binary.
///
/// Append-only (REQ-STATE-17): never edit a published migration; correct a
/// shipped migration by adding a new one with a higher version. The list is
/// expected to be strictly ascending by `version`; the unit tests assert this
/// and [`apply_pending`] additionally `debug_assert!`s it at runtime.
pub const MIGRATIONS: &[Migration] = &[Migration {
    version: 1,
    up_sql: V1_SCHEMA_SQL,
}];

/// Migration runner failures.
///
/// Carries enough context to identify the failing version (REQ-STATE-16a) and
/// to direct operators when a DB has run away from the binary (REQ-STATE-16
/// future-version refusal).
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum MigrationError {
    /// The DB's recorded schema version is higher than anything this binary
    /// ships. Refuse to start; do not modify the DB (REQ-STATE-16).
    #[error(
        "DB schema version {db} exceeds the highest version {binary} this binary knows. \
         Upgrade the binary."
    )]
    FutureVersion {
        /// The schema version found in the DB.
        db: u32,
        /// The highest version this binary knows how to apply.
        binary: u32,
    },

    /// A specific migration failed mid-apply. The transaction is rolled back
    /// by `SQLite` on drop, so partial DDL from this version is gone; prior
    /// versions remain committed (REQ-STATE-16a).
    #[error("Migration {version} failed: {source}")]
    MigrationFailed {
        /// The version of the migration that failed.
        version: u32,
        /// The underlying rusqlite failure.
        #[source]
        source: rusqlite::Error,
    },

    /// A rusqlite error surfaced while reading the `schema_migrations` table
    /// (or determining whether it exists). Distinct from `MigrationFailed`,
    /// which is bookkeeping inside the migration loop.
    #[error("rusqlite error reading schema_migrations: {0}")]
    Sqlite(#[from] rusqlite::Error),

    /// The `schema_migrations` table holds a recorded version that is outside
    /// the representable range for `u32`. Either negative (impossible from a
    /// bookkeeping insert by this binary) or above `u32::MAX` (impossible from
    /// any current migration). Both are corruption signals and must NOT be
    /// silently clamped to 0, because doing so would bypass REQ-STATE-16's
    /// future-version refusal and re-apply migrations against a corrupt
    /// schema.
    #[error("Recorded schema version {value} is outside the representable range")]
    CorruptVersion {
        /// The raw `i64` value read from `schema_migrations`.
        value: i64,
    },
}

/// Read the DB's current schema version.
///
/// Returns 0 when `schema_migrations` does not yet exist (the empty-DB path
/// from REQ-STATE-18). Otherwise returns `MAX(version)`, coercing the empty
/// table to 0 via `COALESCE` (which would be unusual but is handled for
/// completeness; the migration runner always inserts a row after applying).
///
/// # Errors
///
/// Returns [`MigrationError::Sqlite`] if the underlying query fails for any
/// reason other than "table absent" (which is the 0 path, not an error).
pub fn current_version(conn: &Connection) -> Result<u32, MigrationError> {
    // Check for the table's existence. `sqlite_master` is the canonical place
    // to look; querying `schema_migrations` directly would error before we
    // could distinguish "table missing" from "real failure."
    let table_exists: bool = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'schema_migrations'",
            [],
            |_| Ok(true),
        )
        .optional_or_false()?;

    if !table_exists {
        return Ok(0);
    }

    let version: i64 = conn.query_row(
        "SELECT COALESCE(MAX(version), 0) FROM schema_migrations",
        [],
        |row| row.get(0),
    )?;

    // SQLite stores integers as i64; both negative values and values above
    // `u32::MAX` are corruption signals. Surface them as a typed error rather
    // than collapsing them into the empty-DB path: silently clamping to 0
    // would bypass REQ-STATE-16's future-version refusal and re-apply every
    // migration against a possibly-corrupt schema.
    if version < 0 {
        return Err(MigrationError::CorruptVersion { value: version });
    }
    u32::try_from(version).map_err(|_| MigrationError::CorruptVersion { value: version })
}

/// Helper trait that maps `rusqlite`'s `Result<T, Error>` into "value or false"
/// for the existence-check pattern. Inlined to avoid a dependency on the
/// optional rusqlite feature flag.
trait OptionalOrFalse {
    fn optional_or_false(self) -> Result<bool, rusqlite::Error>;
}

impl OptionalOrFalse for Result<bool, rusqlite::Error> {
    fn optional_or_false(self) -> Result<bool, rusqlite::Error> {
        match self {
            Ok(v) => Ok(v),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(false),
            Err(e) => Err(e),
        }
    }
}

/// Apply every pending migration in version order.
///
/// Workflow (REQ-STATE-15, REQ-STATE-16, REQ-STATE-16a):
/// 1. Read [`current_version`].
/// 2. Refuse if the DB is ahead of this binary ([`MigrationError::FutureVersion`]).
/// 3. For each migration whose `version > current`, open a transaction,
///    execute `up_sql`, insert the bookkeeping row in `schema_migrations`,
///    and commit. A failure rolls back this migration only; prior migrations
///    remain committed and the next startup retries from the failing version.
///
/// # Errors
///
/// - [`MigrationError::FutureVersion`] when the DB is ahead.
/// - [`MigrationError::MigrationFailed`] when DDL/DML or the bookkeeping
///   insert fails for a specific migration.
/// - [`MigrationError::Sqlite`] when reading `schema_migrations` fails.
pub fn apply_pending(conn: &mut Connection) -> Result<(), MigrationError> {
    apply_pending_against(conn, MIGRATIONS)
}

/// Apply a custom list of migrations against `conn`. Used by [`apply_pending`]
/// (with the static [`MIGRATIONS`] list) and by tests that need to drive a
/// failing migration without mutating the global const.
///
/// Marked `pub(crate)` so it stays available to future state submodules but
/// does not leak into the crate's public surface.
///
/// # Errors
///
/// Same as [`apply_pending`].
pub(crate) fn apply_pending_against(
    conn: &mut Connection,
    migrations: &[Migration],
) -> Result<(), MigrationError> {
    debug_assert!(
        migrations.windows(2).all(|w| w[0].version < w[1].version),
        "migrations must be strictly ascending by version"
    );

    let current = current_version(conn)?;
    let binary_max = migrations.iter().map(|m| m.version).max().unwrap_or(0);

    if current > binary_max {
        return Err(MigrationError::FutureVersion {
            db: current,
            binary: binary_max,
        });
    }

    for migration in migrations.iter().filter(|m| m.version > current) {
        let version = migration.version;
        // Map any rusqlite failure inside this migration's transaction to
        // MigrationFailed so the caller learns which version went wrong
        // (REQ-STATE-16a). The drop-on-error rollback keeps prior versions
        // committed; only the failing migration is reverted.
        let to_failed = |source| MigrationError::MigrationFailed { version, source };

        let tx = conn.transaction()?;

        // Execute the DDL batch first. If it fails, drop on `tx` rolls back.
        tx.execute_batch(migration.up_sql).map_err(to_failed)?;

        // Bookkeeping row. Same transaction so DDL + version bump are atomic
        // (REQ-STATE-16: the version row commits with the migration's effects).
        tx.execute(
            "INSERT INTO schema_migrations(version, applied_at) VALUES (?, ?)",
            params![
                version,
                Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true)
            ],
        )
        .map_err(to_failed)?;

        tx.commit().map_err(to_failed)?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn open_mem() -> Connection {
        Connection::open_in_memory().expect("in-memory connection")
    }

    fn pragma_columns(conn: &Connection, table: &str) -> Vec<String> {
        let sql = format!("PRAGMA table_info('{table}')");
        let mut stmt = conn.prepare(&sql).expect("prepare PRAGMA");
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(1))
            .expect("query PRAGMA");
        rows.collect::<Result<Vec<String>, _>>()
            .expect("collect PRAGMA rows")
    }

    fn count_schema_migrations(conn: &Connection) -> i64 {
        conn.query_row("SELECT COUNT(*) FROM schema_migrations", [], |row| {
            row.get(0)
        })
        .expect("count schema_migrations")
    }

    fn list_user_tables(conn: &Connection) -> Vec<String> {
        let mut stmt = conn
            .prepare(
                "SELECT name FROM sqlite_master \
                 WHERE type = 'table' AND name NOT LIKE 'sqlite_%' \
                 ORDER BY name",
            )
            .expect("prepare table list");
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .expect("query table list");
        rows.collect::<Result<Vec<String>, _>>()
            .expect("collect table list")
    }

    // current_version on a brand-new connection returns 0 (REQ-STATE-18).
    #[test]
    fn current_version_is_zero_on_empty_db() {
        let conn = open_mem();
        assert_eq!(current_version(&conn).expect("read version"), 0);
    }

    // apply_pending on a fresh DB lands all migrations in order.
    #[test]
    fn apply_pending_brings_fresh_db_to_max_version() {
        let mut conn = open_mem();
        apply_pending(&mut conn).expect("apply migrations");
        let max_known = MIGRATIONS.iter().map(|m| m.version).max().unwrap_or(0);
        assert_eq!(current_version(&conn).expect("read version"), max_known);
    }

    // apply_pending is idempotent: a second call is a no-op.
    #[test]
    fn apply_pending_is_idempotent() {
        let mut conn = open_mem();
        apply_pending(&mut conn).expect("first apply");
        let count_after_first = count_schema_migrations(&conn);
        apply_pending(&mut conn).expect("second apply");
        let count_after_second = count_schema_migrations(&conn);
        assert_eq!(count_after_first, count_after_second);
    }

    // The intents table has exactly the documented columns.
    #[test]
    fn intents_table_has_expected_columns() {
        let mut conn = open_mem();
        apply_pending(&mut conn).expect("apply migrations");
        let cols: HashSet<String> = pragma_columns(&conn, "intents").into_iter().collect();
        let expected: HashSet<String> = ["intent_id", "dir_name", "filename", "created_at"]
            .into_iter()
            .map(String::from)
            .collect();
        assert_eq!(
            cols, expected,
            "intents column set drifted from REQ-STATE-7"
        );
    }

    // REQ-STATE-8 negative requirement: state has no token-usage / turn-log columns.
    #[test]
    fn state_table_omits_token_usage_and_turn_log() {
        let mut conn = open_mem();
        apply_pending(&mut conn).expect("apply migrations");
        let cols: HashSet<String> = pragma_columns(&conn, "state").into_iter().collect();
        let expected: HashSet<String> = [
            "intent_id",
            "state",
            "content_hash",
            "started_at",
            "ended_at",
            "error_code",
            "error_message",
            "created_at",
            "updated_at",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        assert_eq!(
            cols, expected,
            "state column set drifted; REQ-STATE-8 forbids token usage / turn log here"
        );
    }

    // schema_migrations table itself is well-formed.
    #[test]
    fn schema_migrations_table_has_expected_columns() {
        let mut conn = open_mem();
        apply_pending(&mut conn).expect("apply migrations");
        let cols: HashSet<String> = pragma_columns(&conn, "schema_migrations")
            .into_iter()
            .collect();
        let expected: HashSet<String> = ["version", "applied_at"]
            .into_iter()
            .map(String::from)
            .collect();
        assert_eq!(cols, expected);
    }

    // A DB whose recorded version is past the binary's max is refused, and
    // nothing is mutated by the call.
    #[test]
    fn future_version_db_is_refused_without_mutation() {
        let mut conn = open_mem();
        // Bring the DB up to the binary's current version first so
        // schema_migrations exists.
        apply_pending(&mut conn).expect("baseline migrate");

        let binary_max = MIGRATIONS.iter().map(|m| m.version).max().unwrap_or(0);
        let future = binary_max + 1;
        conn.execute(
            "INSERT INTO schema_migrations(version, applied_at) VALUES (?, ?)",
            params![future, Utc::now().to_rfc3339()],
        )
        .expect("seed future row");

        let tables_before = list_user_tables(&conn);
        let count_before = count_schema_migrations(&conn);

        let err = apply_pending(&mut conn).expect_err("future-version DB must be refused");
        match err {
            MigrationError::FutureVersion { db, binary } => {
                assert_eq!(db, future);
                assert_eq!(binary, binary_max);
            }
            other => panic!("expected FutureVersion, got {other:?}"),
        }

        // Nothing changed: same tables, same row count.
        assert_eq!(list_user_tables(&conn), tables_before);
        assert_eq!(count_schema_migrations(&conn), count_before);
    }

    // Partial failure: a failing second migration leaves the first committed
    // and the second fully rolled back.
    #[test]
    fn partial_failure_rolls_back_only_the_failing_migration() {
        let mut conn = open_mem();

        // Two synthetic migrations. Version 1 bootstraps `schema_migrations`
        // (the runner relies on it for bookkeeping) plus a sentinel table.
        // Version 2 contains invalid SQL that must fail.
        let synthetic = [
            Migration {
                version: 1,
                up_sql: "CREATE TABLE schema_migrations (\
                            version INTEGER PRIMARY KEY, applied_at TEXT NOT NULL); \
                         CREATE TABLE sentinel_one (id INTEGER PRIMARY KEY);",
            },
            Migration {
                version: 2,
                up_sql: "CREATE TABLE sentinel_two (id INTEGER PRIMARY KEY); \
                         THIS IS NOT VALID SQL;",
            },
        ];

        let err =
            apply_pending_against(&mut conn, &synthetic).expect_err("second migration must fail");
        match err {
            MigrationError::MigrationFailed { version, .. } => assert_eq!(version, 2),
            other => panic!("expected MigrationFailed, got {other:?}"),
        }

        // Version 1's table exists; its bookkeeping row is committed.
        let tables = list_user_tables(&conn);
        assert!(
            tables.iter().any(|t| t == "sentinel_one"),
            "sentinel_one should exist; tables = {tables:?}"
        );
        assert!(
            !tables.iter().any(|t| t == "sentinel_two"),
            "sentinel_two should NOT exist after rollback; tables = {tables:?}"
        );

        let recorded: Vec<i64> = {
            let mut stmt = conn
                .prepare("SELECT version FROM schema_migrations ORDER BY version")
                .expect("prepare");
            let rows = stmt
                .query_map([], |row| row.get::<_, i64>(0))
                .expect("query");
            rows.collect::<Result<Vec<_>, _>>().expect("collect")
        };
        assert_eq!(recorded, vec![1]);
    }

    // A corrupt negative version in `schema_migrations` must surface as
    // `CorruptVersion`, NOT collapse to 0. Silently clamping would bypass
    // REQ-STATE-16's future-version refusal and re-apply migrations against a
    // corrupt schema.
    #[test]
    fn current_version_surfaces_corrupt_version_for_negative_value() {
        let mut conn = open_mem();
        // Bootstrap `schema_migrations` so we can insert into it.
        apply_pending(&mut conn).expect("baseline migrate");

        // Wipe the legitimate row and seed a negative version directly. The
        // INSERT statement bypasses no constraints here — `version` is an
        // INTEGER column with no CHECK — so the corruption signal is the
        // value itself, which the runner is responsible for refusing.
        conn.execute("DELETE FROM schema_migrations", [])
            .expect("clear");
        conn.execute(
            "INSERT INTO schema_migrations(version, applied_at) VALUES (?, ?)",
            params![-1_i64, Utc::now().to_rfc3339()],
        )
        .expect("seed negative version");

        let err = current_version(&conn).expect_err("negative version must error");
        match err {
            MigrationError::CorruptVersion { value } => assert_eq!(value, -1),
            other => panic!("expected CorruptVersion, got {other:?}"),
        }
    }

    // A version above `u32::MAX` is similarly a corruption signal. The old
    // `unwrap_or(0)` chain would have silently swallowed the `try_from`
    // failure and returned 0; the typed error path now surfaces it.
    #[test]
    fn current_version_surfaces_corrupt_version_for_value_above_u32_max() {
        let mut conn = open_mem();
        apply_pending(&mut conn).expect("baseline migrate");

        conn.execute("DELETE FROM schema_migrations", [])
            .expect("clear");
        let big: i64 = 5_000_000_000; // > u32::MAX (4_294_967_295)
        conn.execute(
            "INSERT INTO schema_migrations(version, applied_at) VALUES (?, ?)",
            params![big, Utc::now().to_rfc3339()],
        )
        .expect("seed oversized version");

        let err = current_version(&conn).expect_err("oversized version must error");
        match err {
            MigrationError::CorruptVersion { value } => assert_eq!(value, big),
            other => panic!("expected CorruptVersion, got {other:?}"),
        }
    }

    // The MIGRATIONS list is strictly ascending by version. Compile-time-ish
    // guard: surfaces if an editor drops a duplicate or reorders.
    #[test]
    fn migrations_are_strictly_ascending() {
        let versions: Vec<u32> = MIGRATIONS.iter().map(|m| m.version).collect();
        for window in versions.windows(2) {
            assert!(
                window[0] < window[1],
                "MIGRATIONS not strictly ascending: {versions:?}"
            );
        }
        assert!(
            !versions.is_empty(),
            "MIGRATIONS must contain v1 at minimum"
        );
    }
}
