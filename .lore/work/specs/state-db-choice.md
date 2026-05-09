---
title: State Database
date: 2026-05-08
status: draft
tags: [database, sqlite, state, persistence, schema, migrations, cli]
modules: [commission-runner]
related: [.lore/work/specs/commission-runner-service.md, .lore/work/specs/global-config-schema.md, .lore/work/specs/response-format.md]
req-prefix: STATE
---

# Spec: State Database

## Overview

The state database is the single source of truth for "has this intent been processed and how did it end?". It records one row per intent across all watched directories: lifecycle state, content hash, the most recently observed file path, error details on failure, and timing. SQLite (via rusqlite, WAL mode) is the chosen technology. The DB is a single file at the path declared by the global config; concurrent writes from the runner's worker tasks are safe; the path is immutable at runtime.

This spec defines the technology choice, the schema's external semantics (column meaning, identity rules, indexes), the migration policy, the operator CLI surface for inspecting and clearing state, and the concurrency contract between the running service and operator-invoked subcommands. Internal storage details and exact column types are plan-territory; this spec specifies the contract.

## Entry Points

- The runner opens the state DB on startup (after config load, before the recovery sweep) per response-format spec REQ-RESPONSE-21a.
- Worker tasks read and write state during dispatch (transition `pending → in_progress → succeeded | failed`) per parent spec REQ-RUNNER-10.
- The startup recovery sweep transitions `in_progress → failed` for any orphan record (parent spec REQ-RUNNER-11a).
- Operators invoke state subcommands on the runner binary (REQ-STATE-12) which open the same DB file; these subcommands run alongside or independent of the running service.

## Requirements

### Technology choice

- REQ-STATE-1: The state DB is a single SQLite file accessed via the rusqlite crate. No alternative backend is offered in v1. The file format is plain SQLite, inspectable with the `sqlite3` CLI by operators when needed for forensics.
- REQ-STATE-2: SQLite is configured in WAL journaling mode. WAL allows concurrent reads alongside writes and tolerates the runner process and an operator subcommand process both having the DB open at the same time.
- REQ-STATE-3: Synchronous mode is set to `NORMAL` (not `FULL`). This is the standard durability/throughput tradeoff for SQLite + WAL: an OS crash within milliseconds of a commit may lose the most recent commit, but a process crash cannot corrupt the DB. Acceptable given the recovery semantics of parent spec REQ-RUNNER-11a (in-flight intents are marked failed on restart).
- REQ-STATE-4: The DB is opened with `foreign_keys = ON` and `busy_timeout` set to a non-zero value (e.g., 5000 ms) so brief lock contention between the service and an operator subcommand resolves without erroring.

### Identity and uniqueness

- REQ-STATE-5: The primary key for a state record is the compound `(dir_name, intent_id)`. `dir_name` is the per-dir name from global config (global-config-schema spec REQ-CONFIG-13); `intent_id` is the frontmatter `id` from parent spec REQ-RUNNER-12. Two intents with the same `id` in different dirs are distinct records; two intents with the same `id` in the same dir are a duplicate-id violation.
- REQ-STATE-5a: Identity is by id only; `last_seen_path` (REQ-STATE-7) is advisory metadata. This means rename detection works regardless of how the filesystem notifier delivers the event: a single rename notification, or a delete-of-old-path followed by create-of-new-path, both resolve to the same row because the lookup keys are `(dir_name, intent_id)` from the file's frontmatter, not the file's path. An implementer who keys file-detection logic by path (rather than by parsing frontmatter for `id` first) breaks this guarantee. Path is for logging and debugging; id is for identity.
- REQ-STATE-6: This compound-key rule resolves the ambiguity in parent spec REQ-RUNNER-12a (which did not state whether duplicate-id is per-dir or global). The authoritative rule is per-dir: cross-dir id collisions are permitted; within-dir collisions are recorded as `malformed` per REQ-RUNNER-12a.

### Schema (external semantics)

- REQ-STATE-7: The DB stores at minimum the following per-record fields. Exact SQL types and constraints are plan-territory; the contract is the field's meaning and presence.
  - `dir_name` (string, part of primary key)
  - `intent_id` (string, part of primary key)
  - `state` (enum string, one of `pending` | `in_progress` | `succeeded` | `failed` | `malformed`; matches parent spec REQ-RUNNER-10)
  - `content_hash` (string, SHA-256 lowercase hex of the intent file at last processing attempt; matches response-format spec REQ-RESPONSE-12)
  - `last_seen_path` (string, the most recent absolute path at which this intent was observed; updated when the file is detected at a new path within the same dir)
  - `started_at` (timestamp, set at the `pending → in_progress` transition; null before)
  - `ended_at` (timestamp, set at any `in_progress → succeeded | failed` transition; null when state is `pending` or `in_progress`)
  - `error_code` (string, set when state is `failed`; one of the BackendError codes per backend-trait spec REQ-BACKEND-9 plus `internal`; null otherwise)
  - `error_message` (string, set when state is `failed` or `malformed`; null otherwise)
  - `created_at` (timestamp, set at row insert; never updated)
  - `updated_at` (timestamp, set at row insert and updated on every state transition)
- REQ-STATE-8: Token usage and the full turn log are NOT stored in the DB. They live in the response file (response-format spec REQ-RESPONSE-7/9). The DB stores enough to make routing decisions and to drive recovery; the response file carries the full record.

### Indexes (external semantics)

- REQ-STATE-9: The DB MUST support efficient queries for these access patterns:
  - "Is this `(dir_name, intent_id)` a known record, and what is its state?" — primary key lookup.
  - "List all records in `dir_name` whose state is `in_progress`." — used by the recovery sweep.
  - "List all records in `dir_name`." — used by the `state list` subcommand.
  - Choice of indexes to satisfy these is plan-territory; the requirement is the access pattern, not the index definition.

### Concurrency contract

- REQ-STATE-10: Within the running service, state writes happen in transactions scoped to a single state transition (e.g., the entire pending→in_progress→succeeded sequence is a series of three transactions, not one). Each transition is independently durable.
- REQ-STATE-10a: Row creation: a state row is inserted at state `pending` when the runner first observes an intent file (typically during a dir scan or a filesystem create event) and only then transitioned to `in_progress` when the worker actually dispatches. Workers do not insert directly at `in_progress`. This makes the queue durable: an intent observed but not yet dispatched survives a crash as a `pending` row that the next scan will pick up.
- REQ-STATE-10b: Mid-dispatch row deletion (operator-driven race): if a worker attempts a state transition write (UPDATE targeting `(dir_name, intent_id)`) and zero rows are affected because the row was deleted by `state clear --force` during dispatch, the worker:
  1. Treats the deletion as an explicit operator cancel signal.
  2. Cancels the in-flight backend via the cancellation token (backend-trait spec REQ-BACKEND-11).
  3. Does NOT write a final response file. Any partial sidecar log is deleted.
  4. Exits the dispatch silently (no error logged at error level; an info-level log records the operator-cancel and the dropped sidecar).
  The operator's clear stands; the next scan will pick up the file as a fresh `pending` record per REQ-STATE-10a.
- REQ-STATE-11: The running service and an operator subcommand process MAY have the DB open simultaneously (WAL mode allows this). Operator writes (REQ-STATE-13) take SQLite's standard write lock; the service retries via `busy_timeout` on contention. Operator reads (REQ-STATE-14) require no coordination beyond the SQLite default.

### Operator CLI

- REQ-STATE-12: The runner binary exposes a `state` subcommand group on the same binary used to run the service. Subcommands:
  - `commission-runner state list [--dir <dir_name>] [--state <state>]` — list records, optionally filtered by dir and/or state. Output is a stable tabular format suitable for grep/awk; a `--json` flag emits JSON lines.
  - `commission-runner state show <dir_name> <intent_id>` — print a single record's full field set.
  - `commission-runner state clear <dir_name> <intent_id>` — delete a state record. After this, the next dir scan or filesystem event causes the intent to be reprocessed (parent spec REQ-RUNNER-23). Refuses to clear a record in `in_progress` state unless `--force` is given (this is the case where a running service is mid-dispatch).
  - `commission-runner state mark-failed <dir_name> <intent_id> [--message <text>]` — explicitly transition a record to `failed` (operator-supplied error_message). For administrative use, e.g., declaring a stuck `in_progress` row dead without restarting the service. Only `pending` and `in_progress` records are eligible. The subcommand refuses on `succeeded`, `failed`, and `malformed` records with no `--force` override available; rewriting a terminal record to `failed` would corrupt audit history. To re-process a terminal record, the operator uses `state clear` and lets the next scan re-dispatch.
  - `commission-runner db version` — print the current DB schema version (REQ-STATE-15).
- REQ-STATE-13: All `state` subcommands that mutate the DB perform their writes within a single transaction. SQLite WAL acquires the write lock implicitly on the first write statement in the transaction and releases it on commit. Subcommands MUST NOT keep the DB open longer than the operation requires.
- REQ-STATE-14: All `state` subcommands respect the same `--config <path>` flag the service does (global-config-schema spec REQ-CONFIG-2) so they read the same `state_db_path` global. There is no separate DB-path flag; the config file is the single source of truth for DB location.

### Migrations

- REQ-STATE-15: The DB carries a schema version (an integer stored in a dedicated migrations table). Migration files (or migration objects) are embedded in the binary in an ordered list keyed by version.
- REQ-STATE-16: On startup, the runner compares the DB's schema version to the highest version known to the binary:
  - If equal, no migration runs; service proceeds.
  - If the binary is newer (DB version < binary's max version), the runner applies all pending forward migrations in order, each in its own transaction, before the recovery sweep. The schema version in the migrations table is bumped within the same transaction as the migration's DDL/DML; commit is atomic. Migration failure aborts startup with an error.
  - If the DB is newer (DB version > binary's max version), the runner refuses to start with an error directing the operator to upgrade the binary. The DB is not modified.
- REQ-STATE-16a: Partial migration failure semantics: because each migration is its own transaction, a failure during migration N+1 leaves migrations 1..N committed and the DB at version N (the last fully-applied version). Migration N+1's partial work is rolled back by SQLite. The runner exits non-zero with an error naming the failing migration's version. On the next startup, the runner will retry from migration N+1. Operators MUST treat migration failures as a binary bug: the failing migration is fixed in source (or replaced by a corrective new migration per REQ-STATE-17, since published migrations are append-only) and a corrected binary released.
- REQ-STATE-17: Migrations are append-only. A migration that has been published cannot be edited; corrections require a new migration. The runner does not support backwards migrations in v1.
- REQ-STATE-18: An empty DB file (or absent DB file at startup) causes the runner to create the file and run all migrations from version 0. The path's parent directory must exist; the runner does not auto-create parent directories.

### Backups and copying

- REQ-STATE-19: The DB file is safe to copy while the service is stopped. Copying while the service is running requires the SQLite online-backup API or `VACUUM INTO`; the runner does NOT provide a backup subcommand in v1. Operators who need hot backups use SQLite's standard tools against the live DB file.

## Exit Points

| Exit | Triggers When | Target |
|------|---------------|--------|
| DB opened (existing) | Service or subcommand startup, file present | DB ready for transactions |
| DB created | File absent at startup | New file with schema at the binary's max version |
| Migration applied | DB version < binary version | DB advanced one version per applied migration |
| Migration refused | DB version > binary version | Process exits non-zero with upgrade message |
| State transition | Worker dispatch, recovery sweep, or operator subcommand | Single committed transaction |
| Subcommand exit | Operator command completes | DB closed; process exits 0 (success) or non-zero (failure) with stderr message |

## Success Criteria

- [ ] Service starts cleanly against a missing DB file: file is created, all migrations applied, schema version equals the binary's max.
- [ ] Service starts against a DB at the binary's current version: no migration runs, recovery sweep proceeds.
- [ ] Service refuses to start against a DB whose schema version exceeds the binary; the DB is not modified.
- [ ] A `pending → in_progress → succeeded` flow produces three durable transactions; killing the service after the second leaves a record in `in_progress` that the next startup transitions to `failed` per parent spec REQ-RUNNER-11a.
- [ ] Two intents with identical `intent_id` in different `dir_name` produce two distinct rows and process independently.
- [ ] Two intents with identical `intent_id` in the same `dir_name` cause the second to be recorded as `malformed` (per REQ-RUNNER-12a).
- [ ] `state list` and `state show` produce stable, tabular output that an operator can pipe into standard Unix tools.
- [ ] `state clear` removes a record; the next dir scan re-dispatches the intent.
- [ ] `state clear` on an `in_progress` record refuses without `--force` and succeeds with `--force`.
- [ ] `state clear --force` issued during an active dispatch causes the worker to cancel the backend, drop the partial sidecar, and write no final response file (REQ-STATE-10b). The DB has no row for that intent afterward; the next scan re-creates it as `pending`.
- [ ] `state mark-failed` refuses on `succeeded`, `failed`, and `malformed` records with no `--force` override; succeeds on `pending` and `in_progress`.
- [ ] A migration that fails mid-sequence leaves the DB at the last fully-applied version (verified by reading the migrations table after a forced failure injection). The runner exits non-zero with the failing migration's version in the error message.
- [ ] An operator subcommand and the running service can run concurrently without deadlocks; busy waits are bounded by `busy_timeout` and resolve without manual intervention.
- [ ] A renamed intent file within the same dir (same id, different path) updates `last_seen_path` rather than creating a duplicate row.
- [ ] The DB file is plain SQLite: `sqlite3 commission-runner.state.db ".schema"` produces the expected table definitions.

## AI Validation

**Defaults** (apply unless overridden):
- Unit tests with in-memory SQLite (no real filesystem) for state-transition logic.
- 90%+ coverage on the state manager, recovery sweep, migration runner, and CLI handlers.
- Code review by fresh-context sub-agent.

**Custom**:
- An integration test runs the binary in service mode against a temp DB while a second process invokes `state list` and `state clear`; asserts the operations interleave correctly without DB corruption or hangs.
- A migration test asserts that applying migrations in order from version 0 produces the same schema as a fresh-DB startup at the latest version (round-trip fidelity).
- A future-version refusal test creates a DB with a schema_version higher than the binary's max and asserts the runner refuses to start without modifying the DB (verified by checksum before/after).
- A rename-detection test moves an intent file within its dir mid-run and asserts the corresponding state row's `last_seen_path` is updated to the new path on next event, with no new row created.
- A `--force` semantics test asserts the documented refusals (clearing `in_progress` without `--force`; marking-failed an already-terminal record without `--force`) and that `--force` overrides them.

## Constraints

- SQLite via rusqlite. No alternative backend in v1.
- WAL mode, `synchronous = NORMAL`, `foreign_keys = ON`, `busy_timeout` ≥ 5000 ms.
- DB path comes from global config `state_db_path` (global-config-schema spec REQ-CONFIG-11). The path's parent directory must exist.
- Schema is owned by the binary; operators do not edit the schema directly. Operator interactions go through the documented `state` subcommands or read-only inspection.
- Hot-backup tooling is operator-supplied (SQLite online backup or `VACUUM INTO`); not part of the runner in v1.
- This spec defines the contract. Concrete column types, index DDL, migration files, and the rusqlite-specific transaction code live in plan-territory and the eventual implementation.

## Context

Resolves the [STUB: state-db-choice] referenced by parent specs commission-runner-service and global-config-schema.

This spec depends on:
- commission-runner-service spec REQ-RUNNER-10 (state values), REQ-RUNNER-11a (recovery), REQ-RUNNER-12 (intent identity), REQ-RUNNER-12a (duplicate-id rule), REQ-RUNNER-21 (concurrent writes), REQ-RUNNER-23 (operator-driven retry).
- global-config-schema spec REQ-CONFIG-11 (state_db_path), REQ-CONFIG-12 (single shared DB), REQ-CONFIG-22 (path immutable at runtime).
- response-format spec REQ-RESPONSE-12 (SHA-256 lowercase hex hash format), REQ-RESPONSE-21a (recovery before workers start).

Adjustments inherited by parent specs:
- Tightens parent spec REQ-RUNNER-12a: duplicate-id is per-dir, not global. (Cross-dir id reuse is permitted by design.)

Stubs spawned by this spec:
- None new. The remaining open stub across the spec set is: [STUB: claude-sdk-backend].
