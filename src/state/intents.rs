//! Query helpers for the `intents` table.
//!
//! Phase 4 of the state-db-choice spec. The `intents` table owns intent
//! identity: a monotonically allocated `intent_id`, the natural key
//! `(dir_name, filename)`, and a creation timestamp (REQ-STATE-5, 5a, 7).
//!
//! This layer is intentionally thin and dumb: it provides single-row inserts
//! and lookups against a borrowed [`rusqlite::Connection`]. The
//! `StateManager` API (Phase 6) is responsible for wrapping these calls in a
//! transaction and combining `intents` + `state` writes into a single atomic
//! `observe()`. UNIQUE-constraint races on the natural key surface here as
//! [`StateError::Sqlite`]; the `observe()` lookup-first guard is the
//! authoritative path that avoids triggering them.

use chrono::{DateTime, SecondsFormat, Utc};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;

use super::StateError;

/// One row from the `intents` table.
///
/// `Serialize`-only by design. The same rationale that kept Phase 1's
/// `BackendError` non-`Deserialize` applies: round-tripping authoritative
/// state through serde would let a stale on-disk value overwrite a value the
/// runner just computed. The struct is `Serialize` because Phase 7's CLI
/// `--json` output emits intent rows directly.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct IntentRow {
    /// Stable, monotonically allocated row identifier (REQ-STATE-5a). Mapped
    /// to `INTEGER PRIMARY KEY`, which `SQLite` aliases to `rowid`. Stored
    /// as `i64` in the DB; surfaced as `u64` because intent ids never go
    /// negative in this codebase.
    pub intent_id: u64,
    /// Directory the intent file lives in. Forms the first half of the
    /// natural key (REQ-STATE-5).
    pub dir_name: String,
    /// Intent filename within `dir_name`. Forms the second half of the
    /// natural key.
    pub filename: String,
    /// Wall-clock time the row was first inserted, in UTC. Stored as RFC 3339
    /// with seconds precision and a literal `Z` suffix; parsed back to
    /// `DateTime<Utc>` on read.
    pub created_at: DateTime<Utc>,
}

/// Look up an intent row by its natural key `(dir_name, filename)`.
///
/// Returns `Ok(None)` when no row matches; the unique index on
/// `(dir_name, filename)` guarantees there is at most one. Other rusqlite
/// failures bubble up via [`StateError::Sqlite`].
///
/// # Errors
///
/// - [`StateError::Sqlite`] for unexpected rusqlite errors.
/// - [`StateError::TimestampParse`] if the stored `created_at` is not valid
///   RFC 3339. This indicates DB corruption or external tampering, since the
///   only writer is [`insert`] which always serializes via chrono.
#[allow(dead_code)] // wired up by Phase 6 StateManager; tests exercise it now
pub(crate) fn lookup_by_natural_key(
    conn: &Connection,
    dir_name: &str,
    filename: &str,
) -> Result<Option<IntentRow>, StateError> {
    conn.query_row(
        "SELECT intent_id, dir_name, filename, created_at \
         FROM intents \
         WHERE dir_name = ?1 AND filename = ?2",
        params![dir_name, filename],
        row_to_intent,
    )
    .optional()?
    .transpose()
}

/// Look up an intent row by its primary-key `intent_id`.
///
/// Returns `Ok(None)` when no row matches.
///
/// # Errors
///
/// Same as [`lookup_by_natural_key`].
#[allow(dead_code)] // wired up by Phase 6 StateManager; tests exercise it now
pub(crate) fn lookup_by_id(
    conn: &Connection,
    intent_id: u64,
) -> Result<Option<IntentRow>, StateError> {
    // SQLite's INTEGER PRIMARY KEY column is i64 on the wire. Cast is safe
    // because no path in this crate produces an intent_id outside i64 range.
    let id_signed = i64::try_from(intent_id)
        .map_err(|_| StateError::Sqlite(rusqlite::Error::IntegralValueOutOfRange(0, i64::MAX)))?;
    conn.query_row(
        "SELECT intent_id, dir_name, filename, created_at \
         FROM intents \
         WHERE intent_id = ?1",
        params![id_signed],
        row_to_intent,
    )
    .optional()?
    .transpose()
}

/// Insert a new `intents` row and return the freshly allocated `intent_id`.
///
/// The caller is responsible for the lookup-first guard that avoids hitting
/// the UNIQUE constraint on `(dir_name, filename)`; if one is hit anyway, the
/// rusqlite error surfaces as [`StateError::Sqlite`].
///
/// # Errors
///
/// - [`StateError::Sqlite`] for any rusqlite error, including UNIQUE
///   constraint violations on the natural key.
#[allow(dead_code)] // wired up by Phase 6 StateManager; tests exercise it now
pub(crate) fn insert(
    conn: &Connection,
    dir_name: &str,
    filename: &str,
    now: DateTime<Utc>,
) -> Result<u64, StateError> {
    let created_at = now.to_rfc3339_opts(SecondsFormat::Secs, true);
    conn.execute(
        "INSERT INTO intents (dir_name, filename, created_at) VALUES (?1, ?2, ?3)",
        params![dir_name, filename, created_at],
    )?;
    let raw = conn.last_insert_rowid();
    u64::try_from(raw).map_err(|_| {
        // last_insert_rowid is non-negative for every successful INSERT into
        // an INTEGER PRIMARY KEY column, so this branch is unreachable in
        // practice. Mapping to Sqlite keeps the error surface uniform.
        StateError::Sqlite(rusqlite::Error::IntegralValueOutOfRange(0, raw))
    })
}

/// Decode a single result row into an [`IntentRow`].
///
/// Factored out so both lookup helpers share exactly one decoder.
/// Returns a `Result<IntentRow, StateError>` wrapped in a rusqlite-friendly
/// `rusqlite::Result<...>` so it can be passed straight to `query_row`. The
/// outer `Result` is rusqlite's; the inner `Result` carries the timestamp
/// parse failure that has no rusqlite-native representation.
fn row_to_intent(row: &rusqlite::Row<'_>) -> rusqlite::Result<Result<IntentRow, StateError>> {
    let intent_id_signed: i64 = row.get("intent_id")?;
    let dir_name: String = row.get("dir_name")?;
    let filename: String = row.get("filename")?;
    let created_raw: String = row.get("created_at")?;

    let Ok(intent_id) = u64::try_from(intent_id_signed) else {
        return Ok(Err(StateError::Sqlite(
            rusqlite::Error::IntegralValueOutOfRange(0, intent_id_signed),
        )));
    };

    let created_at = match DateTime::parse_from_rfc3339(&created_raw) {
        Ok(parsed) => parsed.with_timezone(&Utc),
        Err(source) => {
            return Ok(Err(StateError::TimestampParse {
                column: "created_at",
                value: created_raw,
                source,
            }));
        }
    };

    Ok(Ok(IntentRow {
        intent_id,
        dir_name,
        filename,
        created_at,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::StateDb;

    use chrono::TimeZone;
    use rusqlite::params;
    use tempfile::TempDir;

    /// Spin up a fresh DB through the public open path so the schema is wired
    /// the same way it will be in production. The `TempDir` is returned to
    /// keep the directory alive for the test's scope.
    fn fresh_db() -> (TempDir, StateDb) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("test.db");
        let db = StateDb::open(&path).expect("open");
        (dir, db)
    }

    fn fixed_ts() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 5, 8, 12, 0, 0).unwrap()
    }

    #[test]
    fn insert_then_lookup_by_natural_key_round_trips() {
        let (_dir, db) = fresh_db();
        let ts = fixed_ts();

        let id = insert(db.conn(), "dirA", "note.md", ts).expect("insert");
        let row = lookup_by_natural_key(db.conn(), "dirA", "note.md")
            .expect("lookup")
            .expect("row present");

        assert_eq!(row.intent_id, id);
        assert_eq!(row.dir_name, "dirA");
        assert_eq!(row.filename, "note.md");
        assert_eq!(row.created_at, ts);
    }

    #[test]
    fn lookup_by_natural_key_returns_none_for_missing() {
        let (_dir, db) = fresh_db();
        let row = lookup_by_natural_key(db.conn(), "nope", "missing.md").expect("lookup");
        assert!(row.is_none());
    }

    #[test]
    fn insert_returns_distinct_ids_for_distinct_keys() {
        let (_dir, db) = fresh_db();
        let ts = fixed_ts();

        let id_a = insert(db.conn(), "dirA", "a.md", ts).expect("insert a");
        let id_b = insert(db.conn(), "dirA", "b.md", ts).expect("insert b");
        assert_ne!(id_a, id_b);

        let a = lookup_by_natural_key(db.conn(), "dirA", "a.md")
            .expect("lookup a")
            .expect("a present");
        let b = lookup_by_natural_key(db.conn(), "dirA", "b.md")
            .expect("lookup b")
            .expect("b present");
        assert_eq!(a.intent_id, id_a);
        assert_eq!(b.intent_id, id_b);
    }

    #[test]
    fn insert_with_duplicate_natural_key_errors() {
        let (_dir, db) = fresh_db();
        let ts = fixed_ts();

        insert(db.conn(), "dirA", "dup.md", ts).expect("first insert");
        let err = insert(db.conn(), "dirA", "dup.md", ts).expect_err("duplicate must fail");

        match err {
            StateError::Sqlite(ref inner) => {
                let msg = inner.to_string();
                assert!(
                    msg.contains("UNIQUE"),
                    "expected UNIQUE constraint message, got {msg:?}",
                );
            }
            other => panic!("expected Sqlite, got {other:?}"),
        }
    }

    #[test]
    fn lookup_by_id_returns_inserted_row() {
        let (_dir, db) = fresh_db();
        let ts = fixed_ts();

        let id = insert(db.conn(), "dirA", "x.md", ts).expect("insert");
        let row = lookup_by_id(db.conn(), id)
            .expect("lookup")
            .expect("row present");

        assert_eq!(row.intent_id, id);
        assert_eq!(row.dir_name, "dirA");
        assert_eq!(row.filename, "x.md");
        assert_eq!(row.created_at, ts);
    }

    #[test]
    fn lookup_by_id_returns_none_for_missing() {
        let (_dir, db) = fresh_db();
        let row = lookup_by_id(db.conn(), 999_999).expect("lookup");
        assert!(row.is_none());
    }

    #[test]
    fn same_filename_different_dir_are_distinct() {
        let (_dir, db) = fresh_db();
        let ts = fixed_ts();

        let id_a = insert(db.conn(), "dirA", "note.md", ts).expect("insert dirA");
        let id_b = insert(db.conn(), "dirB", "note.md", ts).expect("insert dirB");
        assert_ne!(id_a, id_b);

        let a = lookup_by_natural_key(db.conn(), "dirA", "note.md")
            .expect("lookup a")
            .expect("a present");
        let b = lookup_by_natural_key(db.conn(), "dirB", "note.md")
            .expect("lookup b")
            .expect("b present");
        assert_eq!(a.intent_id, id_a);
        assert_eq!(b.intent_id, id_b);
        assert_ne!(a.intent_id, b.intent_id);
    }

    #[test]
    fn created_at_round_trip_format_is_seconds_z() {
        let (_dir, db) = fresh_db();
        let ts = fixed_ts();
        let id = insert(db.conn(), "dirA", "format.md", ts).expect("insert");

        let id_signed = i64::try_from(id).expect("id fits");
        let raw: String = db
            .conn()
            .query_row(
                "SELECT created_at FROM intents WHERE intent_id = ?1",
                params![id_signed],
                |row| row.get(0),
            )
            .expect("read raw");

        assert!(raw.ends_with('Z'), "expected Z suffix, got {raw:?}");
        assert!(
            !raw.contains('.'),
            "expected no fractional seconds, got {raw:?}",
        );
    }

    // Phase 8 gap: row_to_intent's TimestampParse branch (lines 155-160) is
    // unreachable from the production code path because `insert` always
    // writes an RFC 3339 string. Drive it by corrupting the column directly
    // and confirming the decoder surfaces the error rather than producing a
    // garbage row. The other defensive branches (IntegralValueOutOfRange in
    // last_insert_rowid and decoder; lines 130, 148-149) require an
    // `INTEGER PRIMARY KEY` rowid >= 2^63, which SQLite cannot allocate; they
    // remain deliberately uncovered.
    #[test]
    fn row_to_intent_surfaces_timestamp_parse_for_corrupted_created_at() {
        let (_dir, db) = fresh_db();
        let ts = fixed_ts();
        let id = insert(db.conn(), "dirA", "corrupt.md", ts).expect("insert");

        let id_signed = i64::try_from(id).expect("id fits");
        // Side-channel UPDATE: schema has no CHECK on created_at format, so
        // raw garbage lands.
        db.conn()
            .execute(
                "UPDATE intents SET created_at = ?1 WHERE intent_id = ?2",
                params!["garbage-not-rfc3339", id_signed],
            )
            .expect("corrupt timestamp");

        let err = lookup_by_id(db.conn(), id).expect_err("decoder must surface TimestampParse");
        match err {
            crate::state::StateError::TimestampParse { column, value, .. } => {
                assert_eq!(column, "created_at");
                assert_eq!(value, "garbage-not-rfc3339");
            }
            other => panic!("expected TimestampParse, got {other:?}"),
        }
    }
}
