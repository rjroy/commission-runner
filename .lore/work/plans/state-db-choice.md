---
title: "Implementation plan: state database"
date: 2026-05-08
status: approved
tags: [plan, state, sqlite, rusqlite, persistence, migrations, cli]
modules: [commission-runner]
related: [.lore/work/specs/state-db-choice.md, .lore/work/plans/foundation-and-backend-trait.md, .lore/work/audits/state-db-choice.md]
---

# Plan: State Database

This is plan 2 of 6. It implements the state-db-choice spec end-to-end: the SQLite schema, migrations, transactional state transitions, the recovery and stale-terminal queries the runner needs at startup, and the operator-facing `state` CLI subcommands. It assumes plan 1 has landed (Cargo skeleton, error type, tracing, registry trait surface).

## Spec Reference

**Spec**: `.lore/work/specs/state-db-choice.md`

Requirements addressed:

- REQ-STATE-1 (rusqlite, plain SQLite file, `sqlite3` inspectable) → Steps 1, 3
- REQ-STATE-2 (WAL mode) → Step 2
- REQ-STATE-3 (`synchronous = NORMAL`) → Step 2
- REQ-STATE-4 (`foreign_keys = ON`, `busy_timeout` ≥ 5000 ms) → Step 2
- REQ-STATE-5 (intents + state tables; natural-key uniqueness; identity rules) → Steps 3, 4, 5
- REQ-STATE-5a (rename produces new intents row; orphan handling) → Steps 4, 6 (delete-of-old + create-of-new path)
- REQ-STATE-7 (column set per table) → Step 3
- REQ-STATE-8 (token usage and turn log NOT in DB) → Step 3 (negative requirement: schema explicitly omits)
- REQ-STATE-9 (access patterns and indexes) → Steps 3, 4, 5, 6, 7
- REQ-STATE-10 (per-transition transactions, each independently durable) → Step 5
- REQ-STATE-10a (insert intents + state(pending) atomically on first observation) → Step 4
- REQ-STATE-10b (mid-dispatch operator-clear race: zero-rows-affected = operator cancel signal) → Step 5
- REQ-STATE-11 (concurrent service + subcommand processes) → Steps 2, 9
- REQ-STATE-12 (`state` subcommand group with documented operations) → Step 9
- REQ-STATE-13 (subcommand writes in single transactions, do not hold the DB) → Step 9
- REQ-STATE-14 (subcommands honor `--config <path>`) → Step 9
- REQ-STATE-15 (schema version table, embedded ordered migrations) → Step 8
- REQ-STATE-16 (forward-only migration on startup; refuse on future-version DB) → Step 8
- REQ-STATE-16a (partial migration failure semantics) → Step 8
- REQ-STATE-17 (migrations are append-only) → Step 8
- REQ-STATE-18 (empty/absent DB → create + run from version 0; parent dir must exist) → Step 8
- REQ-STATE-19 (hot-backup is operator-supplied; not in v1) → noted in module docs; no code

Cross-references that this plan touches but does not own:
- Hashing format (REQ-STATE-7 `content_hash`) is plan 3's spec (REQ-RESPONSE-12 SHA-256 lowercase hex). This plan stores whatever the response writer hands it.
- DB path comes from global config (REQ-CONFIG-11). Plan 4 owns config; this plan accepts a `&Path` at open time.
- Recovery sweep timing (REQ-RUNNER-11a, REQ-RESPONSE-21a) is plan 5's orchestration. This plan provides the queries; plan 5 wires them at startup.

## Codebase Context

After plan 1, `src/backend/` exists. This plan introduces `src/state/`:

```
src/state/
├── mod.rs           # public StateManager facade
├── schema.rs        # migration framework + embedded migrations list
├── intents.rs       # intents-table queries
├── state_table.rs   # state-table queries (transitions, recovery, stale)
└── cli.rs           # `state` subcommand handlers + clap structs
```

`src/main.rs` (plan 1) gets a clap `state` subcommand wired to `state::cli`. `src/error.rs` gets a `Error::State(StateError)` variant.

## Implementation Steps

### Step 1: Add rusqlite dependency

**Files**: `Cargo.toml`

**Addresses**: REQ-STATE-1.

Add `rusqlite = { version = "<latest>", features = ["bundled", "chrono", "serde_json"] }`. The `bundled` feature ships SQLite with the binary so operators don't depend on a system SQLite version. `chrono` and `serde_json` features map our types into rusqlite's `ToSql`/`FromSql`.

Add `clap = { version = "<latest>", features = ["derive"] }` if plan 1 deferred the dependency (this plan and plan 4 both need it; no harm in landing here).

### Step 2: Connection module: open + pragmas

**Files**: `src/state/mod.rs`

**Addresses**: REQ-STATE-2, REQ-STATE-3, REQ-STATE-4, REQ-STATE-11.

Public type:

```rust
pub struct StateDb { conn: rusqlite::Connection, path: PathBuf }
```

`StateDb::open(path: &Path) -> Result<Self, StateError>`:
1. Verify the parent directory exists; return `StateError::ParentMissing(path)` if not (REQ-STATE-18).
2. Open the connection with `OpenFlags::SQLITE_OPEN_READ_WRITE | SQLITE_OPEN_CREATE`.
3. Set pragmas in this order: `journal_mode = WAL`, `synchronous = NORMAL`, `foreign_keys = ON`, `busy_timeout = 5000`. Verify each pragma's effective value via the `PRAGMA <name>;` read-back; mismatch is a `StateError::PragmaRejected` (catches the case where a co-tenant has held the file open in a different journal mode).
4. Run migrations to current version (Step 8).
5. Return the `StateDb`.

The connection is single-threaded (rusqlite's default). Concurrency between worker tasks is achieved by serializing through a Tokio `Mutex<StateDb>` owned by the runner (plan 5 wires this). For subcommand processes (Step 9), the connection is opened just for the duration of the subcommand and dropped, leaving WAL to coordinate (REQ-STATE-11).

### Step 3: Schema constants and DDL strings

**Files**: `src/state/schema.rs`

**Addresses**: REQ-STATE-5, REQ-STATE-7, REQ-STATE-8 (negative — fields explicitly omitted), REQ-STATE-9 (index DDL).

Embed the v1 migration as a `&str` constant. Concrete shape (the spec specifies semantics; this is the pinned DDL):

```sql
CREATE TABLE IF NOT EXISTS schema_migrations (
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
```

Timestamps stored as RFC 3339 strings (e.g., `2026-05-08T12:00:00Z`); rusqlite's `chrono` feature handles conversion. Storing as text rather than INTEGER seconds matches the response file's RFC 3339 format (REQ-RESPONSE-6) and is grep-friendly for forensics.

Per REQ-STATE-8, `token_usage` and turn log columns are deliberately ABSENT from `state`. A compile-time-ish check: a unit test fetches the column list of `state` via PRAGMA and asserts the set exactly matches the documented column names. If the spec changes, the test changes; protects against silent column additions.

### Step 4: Intents-table queries

**Files**: `src/state/intents.rs`

**Addresses**: REQ-STATE-5, REQ-STATE-5a (the create-of-new path), REQ-STATE-9 (natural-key lookup, by-id lookup), REQ-STATE-10a (combined insert).

Functions:

- `pub fn lookup_by_natural_key(conn: &Connection, dir_name: &str, filename: &str) -> Result<Option<IntentRow>, StateError>` — single-row select on the unique index.
- `pub fn lookup_by_id(conn: &Connection, intent_id: u64) -> Result<Option<IntentRow>, StateError>` — primary key lookup.
- `pub fn insert(conn: &Connection, dir_name: &str, filename: &str, now: DateTime<Utc>) -> Result<u64, StateError>` — INSERT and return the `last_insert_rowid()` cast to `u64`. Caller wraps in a transaction (Step 5).

`IntentRow` is `pub struct IntentRow { pub intent_id: u64, pub dir_name: String, pub filename: String, pub created_at: DateTime<Utc> }`.

REQ-STATE-5a (rename = new row): the runner's filesystem-event handling (plan 5) treats a delete + create as two events. The create event calls `lookup_by_natural_key(new_name)` → None → `insert(new_name)`. The old row is left intact. This plan provides the primitives; the orchestration is plan 5's.

### Step 5: State-table queries: insertion, transitions, recovery

**Files**: `src/state/state_table.rs`

**Addresses**: REQ-STATE-5, REQ-STATE-7, REQ-STATE-9 (access patterns), REQ-STATE-10, REQ-STATE-10a, REQ-STATE-10b.

Functions (all take `&Connection`; transactions are caller's responsibility):

- `pub fn insert_pending(conn: &Connection, intent_id: u64, content_hash: &str, now: DateTime<Utc>) -> Result<(), StateError>` — INSERT a row at `state='pending'`. Conflict on the PK is an error (the caller should have looked up first).
- `pub fn transition_to_in_progress(conn: &Connection, intent_id: u64, now: DateTime<Utc>) -> Result<TransitionOutcome, StateError>` — wraps the UPDATE and the discriminating SELECT in a SINGLE write transaction (BEGIN IMMEDIATE in SQLite to acquire the write lock up front), so the UPDATE's zero-rows-affected and the follow-up SELECT see a consistent snapshot. Returns:
  - `TransitionOutcome::Applied` if `rows_affected == 1`.
  - `TransitionOutcome::OperatorClear` if `rows_affected == 0` AND the follow-up SELECT inside the same transaction confirms the row is absent (REQ-STATE-10b). A row that was deleted by `state clear` and then re-inserted at `pending` by a concurrent `observe` call still produces `OperatorClear` from this caller's perspective: the operator's clear stands; the new pending row is unrelated and will be re-dispatched normally on its own.
  - `TransitionOutcome::Stale` if `rows_affected == 0` AND the follow-up SELECT finds the row in a state other than `pending`. This can only happen if another worker for the same dir transitioned it (an invariant violation, since per-dir workers are serial per REQ-RUNNER-19). Treated as a soft error: log warn, return `Stale`.
- `pub fn transition_to_terminal(conn: &Connection, intent_id: u64, terminal: TerminalState, error: Option<&BackendError>, now: DateTime<Utc>) -> Result<TransitionOutcome, StateError>` — UPDATE WHERE state='in_progress'. `terminal` is one of `Succeeded | Failed | Malformed`. `error_code` and `error_message` are populated only on `Failed`/`Malformed`. Same `TransitionOutcome` semantics; `OperatorClear` outcome triggers REQ-STATE-10b cleanup in plan 5 (cancel backend, drop sidecar).
- `pub fn list_in_progress(conn: &Connection) -> Result<Vec<IntentRow>, StateError>` — joined query for the recovery sweep (REQ-STATE-9 access pattern: "List all records in `dir_name` whose state is `in_progress`"; the recovery sweep covers all dirs, so no `dir_name` filter at this layer).
- `pub fn list_pending(conn: &Connection) -> Result<Vec<IntentRow>, StateError>` — for the orphaned-pending check (REQ-RUNNER-12b at startup).
- `pub fn list_terminal_by_dir(conn: &Connection, dir_name: &str) -> Result<Vec<TerminalRow>, StateError>` — for the stale-terminal pass (REQ-RESPONSE-22a, applied in plan 3).

`TerminalState`, `TerminalRow`, and `TransitionOutcome` are this module's types.

### Step 6: StateManager facade

**Files**: `src/state/mod.rs`

**Addresses**: REQ-STATE-10 (transaction scoping), REQ-STATE-10a, REQ-STATE-10b, REQ-STATE-11 (single-process mutex).

Public surface:

```rust
pub struct StateManager { db: Mutex<StateDb> }

impl StateManager {
    pub fn open(path: &Path) -> Result<Self, StateError>;

    /// Idempotent. Implements REQ-STATE-10a's three cases inside a single write transaction:
    ///   (1) Neither intents row nor state row exists → insert both; allocate intent_id; state.state = 'pending'.
    ///   (2) Both rows exist → return existing intent_id; leave state row untouched.
    ///   (3) intents row exists but state row was cleared by `state clear` → reuse intent_id;
    ///       insert a fresh state row at 'pending' (this is the post-clear re-dispatch path REQ-RUNNER-23 depends on).
    /// Returns the canonical intent_id in all three cases.
    pub async fn observe(&self, dir_name: &str, filename: &str, content_hash: &str) -> Result<u64, StateError>;

    pub async fn begin_dispatch(&self, intent_id: u64) -> Result<TransitionOutcome, StateError>;
    pub async fn complete(&self, intent_id: u64, terminal: TerminalState, error: Option<&BackendError>) -> Result<TransitionOutcome, StateError>;

    pub async fn pending_orphans(&self) -> Result<Vec<IntentRow>, StateError>;
    pub async fn in_progress_records(&self) -> Result<Vec<IntentRow>, StateError>;
    pub async fn terminal_in_dir(&self, dir_name: &str) -> Result<Vec<TerminalRow>, StateError>;

    pub async fn lookup_natural_key(&self, dir_name: &str, filename: &str) -> Result<Option<u64>, StateError>;
    pub async fn lookup_by_id(&self, intent_id: u64) -> Result<Option<IntentRow>, StateError>;
}
```

Each method that mutates state opens a transaction inside the locked block, performs the writes, commits, and releases the lock. Per REQ-STATE-10, the entire `pending → in_progress → succeeded` flow is THREE separate transactions (one per state-changing call), not one. The `Mutex` is `tokio::sync::Mutex` so the lock holds across rusqlite's blocking calls without blocking the runtime — except: rusqlite is sync, so the `await` at the lock yields, the closure runs sync. We DON'T spawn-blocking; SQLite calls are fast (sub-millisecond) and the alternative explodes scope. Plan 5 may revisit if profiling shows lock contention.

### Step 7: Sweep helpers for the recovery and stale passes

**Files**: `src/state/state_table.rs` (extends Step 5)

**Addresses**: REQ-STATE-9 (sweep access patterns), REQ-RESPONSE-21 / 22a (called by plan 3 + plan 5).

- `pub async fn StateManager::sweep_in_progress_to_failed(&self, error_message: &str, now: DateTime<Utc>) -> Result<Vec<IntentRow>, StateError>` — single transaction: fetch all `in_progress` rows, transition each to `failed` with `error_code: internal` and the supplied message, return the list so plan 5 can iterate and call plan 3's recovery materializer.
- `pub async fn StateManager::sweep_pending_with_missing_files<F>(&self, file_check: F) -> Result<Vec<IntentRow>, StateError> where F: Fn(&IntentRow) -> bool` — fetch all `pending` rows, filter via the supplied closure (plan 5 supplies the check that resolves `{dir_path}/{filename}`), transition the missing ones to `failed`. Closure-based to keep the file-system check out of the state module.

### Step 8: Migrations module

**Files**: `src/state/schema.rs` (extends Step 3)

**Addresses**: REQ-STATE-15, REQ-STATE-16, REQ-STATE-16a, REQ-STATE-17, REQ-STATE-18.

```rust
pub struct Migration { pub version: u32, pub up_sql: &'static str }

pub const MIGRATIONS: &[Migration] = &[
    Migration { version: 1, up_sql: V1_SCHEMA_SQL },
    // future migrations append here; never edit version 1 (REQ-STATE-17)
];

pub fn current_version(conn: &Connection) -> Result<u32, StateError>;
pub fn apply_pending(conn: &mut Connection) -> Result<(), MigrationError>;
```

`apply_pending`:
1. Read `MAX(version)` from `schema_migrations`. If the table doesn't exist, version is 0 (REQ-STATE-18 empty-DB path).
2. If DB version > max known, return `MigrationError::FutureVersion { db, binary }` (REQ-STATE-16 future-DB refusal).
3. For each pending migration in ascending order:
   - Open a transaction.
   - Execute the migration's `up_sql` as a single batch (`conn.execute_batch`).
   - INSERT into `schema_migrations` with `(version, applied_at)`.
   - Commit. On failure, rollback (REQ-STATE-16a partial-failure semantics: prior migrations stay committed, this migration is fully rolled back, error propagates with the failing version named).

Test: a deliberate failing migration in a test fixture is asserted to leave the DB at the prior version with the prior schema intact.

### Step 9: `state` CLI subcommands

**Files**: `src/state/cli.rs`, `src/main.rs` (wiring)

**Addresses**: REQ-STATE-12, REQ-STATE-13, REQ-STATE-14.

Clap structure (in `src/state/cli.rs`). Identifier-bearing fields use `#[arg(value_name = "...")]` to give clap's auto-generated help readable arg names, matching the spec's positional shape:

```rust
#[derive(clap::Subcommand)]
pub enum StateCommand {
    List {
        #[arg(long)] dir: Option<String>,
        #[arg(long)] state: Option<String>,
        #[arg(long)] json: bool,
    },
    Lookup {
        #[arg(value_name = "DIR_NAME")] dir_name: String,
        #[arg(value_name = "FILENAME")] filename: String,
    },
    Show {
        #[arg(value_name = "INTENT_ID")] intent_id: u64,
    },
    Clear {
        #[arg(value_name = "INTENT_ID")] intent_id: u64,
        #[arg(long)] force: bool,
    },
    MarkFailed {
        #[arg(value_name = "INTENT_ID")] intent_id: u64,
        #[arg(long)] message: Option<String>,
        #[arg(long)] force: bool,
    },
}

#[derive(clap::Subcommand)]
pub enum DbCommand {
    Version,
}
```

Top-level CLI in `src/main.rs`:

```rust
#[derive(clap::Parser)]
struct Cli {
    #[arg(long, global = true)] config: PathBuf,
    #[command(subcommand)] command: TopCommand,
}

#[derive(clap::Subcommand)]
enum TopCommand {
    Serve,                                  // wired by plan 5
    State { #[command(subcommand)] cmd: StateCommand },
    Db    { #[command(subcommand)] cmd: DbCommand },
}
```

`--config <path>` is global (REQ-STATE-14). All subcommand handlers load the config (plan 4), read `state_db_path`, open the DB, perform the operation, drop the connection, exit (REQ-STATE-13). For this plan, since plan 4 isn't done yet, the handler accepts a stub config-loader that just reads `state_db_path` from a minimal TOML with serde_path. This is a temporary scaffold; plan 4 replaces it with the full validator.

Subcommand semantics:

- `list`: SELECT joined `intents` + `state`, optional `--dir` filter, optional `--state` filter. Output: tabular by default (one record per line, columns `intent_id`, `dir_name`, `filename`, `state`, `started_at`, `ended_at`); `--json` emits one JSON object per line. Stable column order is enforced by a unit test that diffs sample output.
- `lookup`: SELECT on the natural-key unique index. Print `intent_id` to stdout on success; exit 1 with stderr message on miss.
- `show`: SELECT joined record by `intent_id`; print key/value pairs on stdout. Exit 1 on miss.
- `clear`: DELETE from `state` WHERE intent_id; refuses if state is `in_progress` and `--force` not given. The `intents` row is preserved (the DELETE is on the `state` table only, not a cascade from `intents`). Mutates inside a single transaction (REQ-STATE-13).
- `mark-failed`: UPDATE state to `failed` with operator-supplied message; refuses on `succeeded`/`failed`/`malformed` records (no `--force` override, per REQ-STATE-12); accepts `pending` and `in_progress`. The spec deliberately disallows `--force` on terminal records; the helper enforces this.
- `db version`: SELECT MAX(version) FROM schema_migrations; print as plain integer.

### Step 10: Tests with in-memory and tempfile SQLite

**Files**: `src/state/tests.rs` or per-module `#[cfg(test)]`

**Expertise**: none specific.

Cover:
- DB open creates file when absent (REQ-STATE-18); refuses on missing parent dir.
- All four pragmas are set and verifiable (REQ-STATE-2/3/4).
- Migration v1 produces the expected schema (column-set assertion).
- Forward migration from version 0 to current produces same schema as fresh open.
- `apply_pending` with an injected failing migration leaves DB at prior version.
- Future-version refusal (DB at version > binary's max).
- `observe` is idempotent: calling twice with the same natural key returns the same `intent_id` and inserts at most one `intents` row.
- `observe` on a known natural key whose `state` row was deleted (operator clear) re-creates the `state` row at `pending` against the same `intent_id` (REQ-STATE-10a, REQ-STATE-12 `clear` post-condition).
- `begin_dispatch`:
  - `Applied` when `pending` exists.
  - `OperatorClear` when row absent (zero rows affected, follow-up SELECT confirms absence).
  - `Stale` when row is in a non-`pending` state.
- `complete` with each `TerminalState`; `Failed` populates `error_code` and `error_message`.
- All CLI subcommands round-trip against a tempfile DB; `--json` output parses as JSON.
- Concurrent service + subcommand: spawn the service-side connection holding a write lock; subcommand on a second connection sees `busy_timeout` retry succeed.

90% coverage target on `src/state/**`.

### Step 11: Validate Against Spec

**Expertise**: fresh-context sub-agent.

Launch `lore-development:plan-reviewer` with this plan and `.lore/work/specs/state-db-choice.md`. Address findings before plan 3 begins.

After implementation lands, dispatch `pr-review-toolkit:silent-failure-hunter` against `src/state/` — the `OperatorClear` and `Stale` paths in `transition_to_*` are exactly the kind of zero-rows-affected cases that get silently swallowed. The hunter catches the antipattern.

## Delegation Guide

- Step 8 (migrations): correctness-critical — REQ-STATE-16a is subtle (commit boundaries determine recovery shape). Worth a fresh-eyes pass after implementation.
- Step 9 (CLI): output stability matters because operators pipe it. The CLI tests that diff sample output against checked-in fixtures catch silent breakage.
- Step 11: `lore-development:plan-reviewer` (planning), `pr-review-toolkit:silent-failure-hunter` (post-implementation).

## Open Questions

- Tabular output column order for `state list`: proposed `intent_id, dir_name, filename, state, started_at, ended_at`. Confirm during implementation if operator usage suggests different priority.
- `state list --state` accepts the lowercase enum string (`pending`, `in_progress`, ...). Reject unknown values at parse time.
- Should `db` be a peer subcommand or live under `state db`? Spec example uses `commission-runner db version`, so peer subcommand. Confirmed.
