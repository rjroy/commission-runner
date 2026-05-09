---
title: "Implementation notes: state database"
date: 2026-05-09
status: complete
tags: [implementation, notes, state, sqlite, rusqlite, cli]
source: .lore/work/plans/state-db-choice.md
modules: [commission-runner]
---

# Implementation Notes: State Database

## Progress
- [x] Phase 1: Cargo deps — rusqlite (>= 0.37 per audit) + clap (plan step 1)
- [x] Phase 2: Schema DDL + migrations module (plan steps 3 + 8) — combined; open() depends on migrations
- [x] Phase 3: Connection module — `StateDb::open` + pragmas (plan step 2)
- [x] Phase 4: Intents-table queries (plan step 4)
- [x] Phase 5: State-table queries + recovery sweep helpers (plan steps 5 + 7)
- [x] Phase 6: StateManager facade (plan step 6)
- [x] Phase 7: `state` / `db` CLI subcommands (plan step 9)
- [x] Phase 8: Test pass + coverage check (plan step 10)
- [x] Phase 9: Final validation — plan-reviewer + silent-failure-hunter (plan step 11)

## Phase ordering rationale

The plan lists steps 1–11 in nominal order, but `StateDb::open` (step 2) calls the migration runner (step 8) inside the open flow. Implementing step 2 before step 8 would require a stub. Reorder: schema DDL (step 3) and migrations module (step 8) land first as one phase, then `StateDb::open` consumes them. Same precedent as plan 1 phase 3 (schema wrapper before registry). No requirement coverage impact.

## Log

### Phase 1: Cargo deps
- Dispatched: `general-purpose` agent edited `Cargo.toml`. Added `clap = { version = "4", features = ["derive"] }` and `rusqlite = { version = "0.37", features = ["bundled", "chrono", "serde_json"] }` with the CVE-2025-6965 comment above the rusqlite line.
- Resolved: rusqlite 0.37.0, libsqlite3-sys 0.35.0 (bundled SQLite ≥ 3.50.2 per audit), clap 4.6.1.
- Lockfile delta: 7 new crates (rusqlite + native build chain: libsqlite3-sys, hashlink, fallible-iterator, fallible-streaming-iterator, pkg-config, vcpkg).
- Gates: `cargo build --all-features --locked`, `cargo fmt --check`, `cargo clippy --all-targets --all-features -- -D warnings`, and `cargo test --all-features --locked` all clean.
- Note: `version = "0.37"` resolves under Cargo's caret semantics to `>=0.37, <0.38`, tighter than the audit's literal `>= 0.37.0` floor. Acceptable: rusqlite ships breaking changes between minor versions, so re-evaluation on a 0.38 bump is appropriate. Loosening the upper bound is a deliberate later choice. Recorded so the bound's tightness isn't mistaken for a typo.

### Phase 2: Schema DDL + migrations module (plan steps 3 + 8)
- Dispatched: `general-purpose` agent built `src/state/schema.rs` (~486 LOC, ~230 of that tests) plus a placeholder `src/state/mod.rs` re-exporting `Migration`, `MigrationError`, `MIGRATIONS`, `current_version`, `apply_pending` and a `StateError` shell. Wired `pub mod state;` into `lib.rs` and `State(#[from] crate::state::StateError)` into `error::Error`.
- Schema: V1_SCHEMA_SQL is the literal DDL from plan step 3 (verbatim, including comments). Internal `pub(crate) apply_pending_against` helper takes `&[Migration]` so the partial-failure test can drive a synthetic 2-migration list while keeping the public `apply_pending` driving the const `MIGRATIONS`.
- Tests: 9 new (current_version_is_zero_on_empty_db, apply_pending_brings_fresh_db_to_max_version, apply_pending_is_idempotent, intents_table_has_expected_columns, state_table_omits_token_usage_and_turn_log [REQ-STATE-8 negative guard with hard-coded column list], schema_migrations_table_has_expected_columns, future_version_db_is_refused_without_mutation, partial_failure_rolls_back_only_the_failing_migration, migrations_are_strictly_ascending). Total 55 → 59 lib unit tests; 5 integration tests still green.
- Review (`pr-review-toolkit:code-reviewer`):
  - Adversarial-read confirmed REQ-STATE-16a partial-failure (synthetic v2's `CREATE TABLE sentinel_two; INVALID SQL` actually executes the first stmt then errors on the second; rollback removes `sentinel_two`, proving commit-boundary enforcement, not just error propagation).
  - REQ-STATE-18 empty-DB path is read-only by construction; `sqlite_master` probe cannot create `schema_migrations` as a side effect.
  - REQ-STATE-8 column-set assertion is hard-coded literal, not derived from DDL — adding `token_usage` to V1_SCHEMA_SQL would actually fail the test.
  - **Important findings (both fixed in one redispatch):**
    1. `StateError` and `MigrationError` lacked `#[non_exhaustive]`. Both are public enums that will gain variants in later phases; without the attribute, additive changes are SemVer-breaking. Added.
    2. `applied_at` used `Utc::now().to_rfc3339()` (nanoseconds + `+00:00`), not the plan's `2026-05-08T12:00:00Z` format. Switched to `Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true)` for grep-friendly forensics. The remaining `to_rfc3339()` in the future-version test seeds a non-compared field; left untouched.
- Resolution: both findings fixed; all four gates clean. 64 tests pass (59 unit + 5 integration).
- Carry-forwards: `MigrationError::Sqlite` `#[from]` covers generic `?`-bubbling; `MigrationError::MigrationFailed { version, source }` is constructed explicitly so the failing migration is named. Plan 5 startup will surface `MigrationError::FutureVersion` via the binary's exit-with-message path.

### Phase 3: StateDb::open + pragmas (plan step 2)
- Dispatched: `general-purpose` agent expanded `src/state/mod.rs` from ~31 LOC placeholder to ~393 LOC. Added `StateDb { conn, path }` struct, `pub(crate)` accessors `conn()`/`conn_mut()`/`path()` for later phases, and four new `StateError` variants (`ParentMissing`, `Open`, `PragmaRejected`, `Sqlite`); kept `#[non_exhaustive]`.
- `StateDb::open` sequence: parent-dir check (REQ-STATE-18), `Connection::open_with_flags(READ_WRITE | CREATE | NO_MUTEX)` (NO_MUTEX because Phase 6's `tokio::sync::Mutex<StateDb>` serializes), pragmas in plan order (WAL → NORMAL → FK on → busy_timeout 5000), each pragma read-back via `pragma_query_value` with case-insensitive comparison for `journal_mode`, then `schema::apply_pending(&mut conn)`.
- Tests: 8 new (open_creates_db_when_absent, open_reuses_existing_db, open_refuses_when_parent_dir_missing, open_succeeds_for_path_under_existing_parent [renamed in review], open_applies_all_four_pragmas, open_runs_migrations_to_max, open_on_future_version_db_is_refused, open_pragmas_remain_wal_after_reopen). Lib unit total 59 → 67; integration tests still 5.
- Manual `Debug` impl on `StateDb` (rusqlite `Connection` has no `Debug`); elides `conn` via `finish_non_exhaustive()` so future-field additions are forward-compatible.
- Review (`pr-review-toolkit:code-reviewer`): single Important finding — `open_path_with_no_parent_component_succeeds` was misnamed; it actually exercised the populated-parent branch (absolute path under tempdir has non-empty parent). Renamed to `open_succeeds_for_path_under_existing_parent`. The literal empty-parent branch (`Path::new("bare.db")`) is intentionally not test-covered to avoid cwd manipulation; the branch is implementation-correct and trivial. Recorded as a known coverage gap.
- Resolution: rename applied; all four gates clean (67 unit + 5 integration).
- Carry-forwards: `StateError` is now ready for Phase 4-6 to extend with state-transition variants. The `Sqlite(#[from] rusqlite::Error)` catch-all is intentionally available but should be used sparingly (named variants preferred for transitions).

### Phase 4: Intents-table queries (plan step 4)
- Dispatched: `general-purpose` agent built `src/state/intents.rs` (~322 LOC) with `IntentRow` (Serialize-only, no Deserialize per convention), and three `pub(crate)` helpers: `lookup_by_natural_key`, `lookup_by_id`, `insert`. Wired `pub mod intents;` and `pub use intents::IntentRow;` into `mod.rs` and added `StateError::TimestampParse { column, value, source }` for round-trip parse failures (will be reused by Phase 5's `started_at`/`ended_at`).
- Decoder pattern: `query_row(... row_to_intent).optional()?.transpose()` where `row_to_intent` returns `rusqlite::Result<Result<IntentRow, StateError>>`. The inner `Result` carries the non-rusqlite `TimestampParse` out of rusqlite's typed closure cleanly. Phase 5/6 should reuse the same pattern.
- Tests: 8 new (insert_then_lookup_by_natural_key_round_trips, lookup_by_natural_key_returns_none_for_missing, insert_returns_distinct_ids_for_distinct_keys, insert_with_duplicate_natural_key_errors, lookup_by_id_returns_inserted_row, lookup_by_id_returns_none_for_missing, same_filename_different_dir_are_distinct [REQ-STATE-5], created_at_round_trip_format_is_seconds_z [asserts both `ends_with('Z')` and `!contains('.')`]). Lib unit total 67 → 75; integration unchanged.
- Review (`pr-review-toolkit:code-reviewer`): no Critical/Important findings at the reporter's confidence threshold. One borderline observation recorded: the `u64`/`i64` boundary checks at three sites map to `rusqlite::Error::IntegralValueOutOfRange(0, i64::MAX)` (lossy on the actual offending value) rather than a dedicated `StateError::InvalidIntentId` variant. Branches are genuinely unreachable for valid `INTEGER PRIMARY KEY` rowids; if Phase 6 ever sees this fire, prefer adding the dedicated variant or panicking explicitly. Recorded so the choice isn't mistaken for a found-and-fixed bug.
- Resolution: no redispatch; gates clean. 75 unit + 5 integration tests pass.
- Carry-forwards for Phase 5: reuse the `query_row(...).optional()?.transpose()` decoder pattern; reuse the `to_rfc3339_opts(Secs, true)` timestamp format; reuse `StateError::TimestampParse` for `started_at`/`ended_at`/`updated_at`. `OptionalExtension` import lives at the call sites.

### Phase 5: State-table queries + sweep helpers (plan steps 5 + 7)
- Built `src/state/state_table.rs` (~1170 LOC, ~430 of that production + ~740 tests). Wired `pub mod state_table;` into `mod.rs` and re-exported `TerminalState`, `TerminalRow`, `TransitionOutcome`. Added two new `StateError` variants: `StaleState` (for explicit operator surfaces) and `InvalidStateValue` (corrupt `state.state` value defends the discrimination path).
- Public types: `TerminalState` (Succeeded | Failed | Malformed, snake_case Serialize), `TerminalRow` (joined-row shape for stale-terminal sweep), `TransitionOutcome` (Applied | OperatorClear | Stale; `#[non_exhaustive]`). All `Serialize`-only, no `Deserialize` (matches `IntentRow`/`BackendError` convention).
- The high-risk function: `transition_to_in_progress` (and structurally identical `transition_to_terminal`). Sequence: BEGIN IMMEDIATE → UPDATE WHERE state=expected → if rows_affected == 0, follow-up SELECT inside the same transaction → discriminate. Discrimination helper `discriminate_zero_rows` returns `OperatorClear` (row absent) or `Stale` (row present in unexpected state). The "row present in expected after zero-rows UPDATE" branch is theoretically unreachable under SQLite's IMMEDIATE isolation; mapped to `Stale` (with documented rationale) rather than panic so a corrupt-DB or off-spec SQLite build doesn't crash the runner. Doc comments call this out explicitly.
- `BackendError` shape (in `src/backend/mod.rs`): `pub struct BackendError { code: BackendErrorCode, message: String, duration_ms: u64, retryable: bool }` with `BackendError::new(code, message, duration_ms, retryable)`. `BackendErrorCode` is a closed enum (Cancelled | Timeout | Auth | Transport | Protocol | Internal) with `#[serde(rename_all = "snake_case")]`. The serde wire spelling matches the storage spelling, but `state_table.rs` defines its own private `backend_error_code_str` const fn rather than going through serde — co-locates the storage spelling with the column it lands in, so a future serde rename can't silently change DB format.
- REQ-STATE-7 column-population: `error_columns_for_terminal` is the single seam. Succeeded = (None, None). Failed = (Some(snake_case), Some(message)) and PANICS via `expect` if `error.is_none()` (Failed without a BackendError cannot describe what failed; the `expect` is a contract violation, not a recoverable runtime path). Malformed = (None, error.map(|e| e.message)).
- Sweep helpers (plan step 7): `sweep_in_progress_to_failed` and `sweep_pending_with_missing_files` both use a single IMMEDIATE transaction that SELECTs the rows-of-interest, performs the writes, and commits. The pending sweep takes a `Fn(&IntentRow) -> bool` closure that runs INSIDE the transaction (and therefore inside the write lock); doc comment requires it to be cheap.
- Tests: 23 new (insert_pending; transition_to_in_progress × 5 including invalid-state-value; transition_to_terminal × 6 covering Succeeded clear, Failed populate, Malformed populate, Malformed without error, OperatorClear during dispatch, Stale when row pending; backend_error_codes_round_trip; list_in_progress × 2; list_pending; list_terminal_by_dir; sweep_in_progress_to_failed × 2; sweep_pending_with_missing_files × 3; timestamps round-trip). Lib unit total 75 → 98; integration unchanged at 5.
- Clippy notes:
  - `#[allow(dead_code)]` on every pub(crate) entry point with a "wired up by Phase 6 StateManager" comment, matching the precedent set in Phase 4. Private helpers are reachable from the pub(crate) functions and don't need annotations.
  - Several `clippy::doc_markdown` fixes (SQLite, snake_case, intent_id all need backticks).
  - `clippy::similar_names` flagged `id_b_succ` and `id_ip` as too close to `id_a_succ` and `id_p`; renamed to `other_dir_id` / `running_id` / `pending_id` to clear them. No `#[allow]` needed.
  - `clippy::option_map_or_else` rewrote `parse_optional_ts` to use `Option::map_or` for the None-default branch.
- All five gates clean: `cargo fmt --check`, `cargo clippy --all-targets --all-features -- -D warnings`, `cargo build --all-features --locked`, `cargo test --all-features --locked` (98 + 5 = 103 tests), `cargo audit --deny warnings`.
- Carry-forwards for Phase 6: the StateManager facade wraps these helpers in async methods on a `tokio::sync::Mutex<StateDb>`. The `TransitionOutcome` enum MUST flow through to `begin_dispatch` and `complete` callers; do NOT collapse it into `Result<(), StateError>` at the StateManager surface. The `OperatorClear` and `Stale` variants are typed signals, not errors.
- Deviation from the plan: the plan's Step 5 description has `transition_to_in_progress` and friends taking `&Connection`, but transactions need exclusive access. The implementation takes `&mut Connection` for transition + sweep functions, `&Connection` for listings. Recorded in the function-level doc comments. No spec impact.
- Audit-flagged silent-failure surface (plan step 11 `pr-review-toolkit:silent-failure-hunter`) deferred to Phase 9 final-validation pass per plan ordering.
- Review (`pr-review-toolkit:code-reviewer`): no Critical/Important findings. Adversarial re-read confirmed (a) `TransitionOutcome` is `#[non_exhaustive]` and outcomes flow as typed returns, never collapsed; (b) discriminating SELECT runs inside the same `&tx` as the failed UPDATE for snapshot-consistent discrimination; (c) `rows_affected > 1` surfaces as `Sqlite(StatementChangedRows(n))`, not swallowed; (d) `backend_error_code_str` match is exhaustive (no `_` arm) so a new `BackendErrorCode` variant would fail to compile rather than diverge silently; (e) the `Failed`-without-`BackendError` panic message explicitly names the contract violation. Three sub-threshold observations recorded for Phase 6 to be aware of: (1) the "row present in expected state" branch returning `Stale` silently is justified-but-quiet; (2) `error_columns_for_terminal`'s `.expect()` shifts the contract enforcement to Phase 6's StateManager boundary; (3) `let _ = expected;` on line 371 could carry a one-line comment for clarity. None forced a redispatch.

### Phase 6: StateManager facade (plan step 6)
- Dispatched: `general-purpose` agent appended `StateManager` (~713 LOC) to `src/state/mod.rs` plus a new `StateError::FailedRequiresError` variant. No new files.
- Pattern: each `&self` async method calls `self.db.lock().await`, captures `Utc::now()` inside the locked block, and delegates to the lower-level helper which owns its own IMMEDIATE transaction. Per REQ-STATE-10, three separate calls produce three separate locks + three separate transactions + three independent commits.
- `observe()` is the exception: it composes multiple lower helpers, so the facade owns the transaction directly via `conn.transaction_with_behavior(Immediate)`. Lower helpers take `&Connection`; rusqlite's `Transaction` deref-coerces, so `&tx` is passed at call sites and `last_insert_rowid()` reads from the same connection handle (correct).
- `complete()` contract guard: `Failed + None` is rejected with `StateError::FailedRequiresError` BEFORE the lock is acquired, addressing the Phase 5 reviewer's flagged panic surface. The lower-level `state_table::transition_to_terminal` panic is now unreachable from the facade.
- `Send` (not `Sync`) on the `sweep_pending_with_missing_files` closure bound. The future may move across threads on a multi-threaded runtime; `Sync` is correctly omitted.
- Tests: 21 new (observe × 4 covering all three REQ-STATE-10a cases + cross-dir distinction; begin_dispatch × 3; complete × 6 covering Succeeded, Failed-with-error, Failed-without-error contract, Malformed-with-error, Malformed-without-error, OperatorClear during dispatch; pending_orphans/in_progress_records/terminal_in_dir filtering; lookup_natural_key/lookup_by_id; sweep_in_progress_to_failed_through_facade; sweep_pending_with_missing_files_through_facade; pending_then_in_progress_then_succeeded_is_three_independent_commits using a side-channel connection to prove between-call durability). Lib unit total 98 → 119; integration unchanged at 5.
- Review (`pr-review-toolkit:code-reviewer`): clean. All ten focused concerns (atomicity, durability, Mutex correctness, contract guard, TransitionOutcome propagation, time source, sweep bounds, FailedRequiresError ordering, doc comments, silent-failure scan) verified. No Critical/Important/Cosmetic findings.
- Carry-forwards for Phase 7 (CLI): the CLI handlers should construct a `StateManager` via `StateManager::open(&config.state_db_path)`, then drop it on subcommand exit (REQ-STATE-13 — connection held only for the duration of the operation). For `--json` output, `IntentRow` and `TerminalRow` already derive `Serialize`. The `observe()` three-cases handling is StateManager-internal; CLI never calls it.

### Phase 7: state/db CLI subcommands (plan step 9)
- Dispatched: `general-purpose` agent created `src/state/cli.rs` (~1435 LOC) with `StateCommand` (List/Lookup/Show/Clear/MarkFailed) and `DbCommand` (Version) clap structs, a stub JSON config loader (`TODO(plan-4)`), and CLI dispatch handlers. Replaced `src/main.rs` placeholder with the full top-level `Cli`/`TopCommand` plus dispatch wiring. Added 5 new `StateManager` methods (`clear`, `mark_failed`, `schema_version`, `list`, `show`) and 6 new `StateError` variants for CLI surface.
- Clap 4 quirk: `global = true` cannot combine with `required = true`. `--config` modeled as `Option<PathBuf>`; unset fires `StateError::ConfigPathRequired` at dispatch time before any DB work.
- Tabular format: tab-separated, no header, NULL → empty, RFC 3339 with `Z` suffix and seconds precision. Column order locked to `intent_id, dir_name, filename, state, started_at, ended_at`. Exact-byte-equal expected-string test (post-review fix 5) seeds the DB via a side-channel rusqlite connection so timestamps are deterministic.
- Tests: 27 new (CLI handlers + formatters + refusal contracts + JSON output round-trip + format stability). Lib unit total 119 → 146; integration unchanged at 5. Smoke test against the binary confirmed `db version` prints `1`, `state list` prints empty, `state lookup` on a miss exits 1 with stderr message.
- Review (`pr-review-toolkit:code-reviewer`): one Critical finding and four Important findings, all fixed in one redispatch:
  1. **Critical** (rows_affected discipline): `mark_state_failed`'s UPDATE and `clear_state_row`'s DELETE both dropped `Result<usize>` from `tx.execute`. Today safe under SELECT-then-UPDATE inside IMMEDIATE, but a future refactor could open a silent zero-rows path. Fixed: capture `rows`, assert `rows == 1`, surface `StateError::Sqlite(rusqlite::Error::StatementChangedRows(rows))` on mismatch with a REQ-STATE-10b comment. Mirrors `state_table::transition_to_in_progress`.
  2. **Important** (`--force` UX trap): `MarkFailed { force: bool }` was kept "for parity with `state clear`" but was a documented no-op on terminal records — exactly the operator-confusion scenario REQ-STATE-12 forbids. Fixed: removed the `force` field entirely; clap now rejects `--force` at parse time with a clear error.
  3. **Important** (`ConfigLoad` reused for unreachable serialization failure): folded an "infallible" serialize error through `StateError::ConfigLoad { path: PathBuf::new(), ... }` producing `Failed to load config from : ...`. Fixed: replaced with `.unwrap_or_else(|e| unreachable!("ListRow serialization is infallible..."))`.
  4. **Important** (silent `.ok()` on output writes): seven `writeln!(...).ok()` sites swallowed all I/O errors including disk-full. Fixed: added `StateError::Io(#[from] io::Error)` variant; introduced private `write_or_pipe`/`write_block_or_pipe` helpers that treat `BrokenPipe` as a graceful exit (operator pipes through `head`) but bubble all other I/O errors. Applied uniformly across all writeln sites.
  5. **Important** (format-stability test gap): the integration-level format test checked columns individually instead of byte-equal. Fixed: test now seeds the DB via a side-channel `rusqlite::Connection` with FIXED RFC 3339 timestamps, then `assert_eq!` against an exact expected string. Catches delimiter changes, header additions, or column reorderings.
- `StateError` final variant order after fixes: Migration, ParentMissing, Open, PragmaRejected, **Io**, Sqlite, TimestampParse, StaleState, InvalidStateValue, FailedRequiresError, ConfigLoad, ConfigPathRequired, UnknownStateFilter, IntentNotFound, NaturalKeyNotFound, ClearRefusedInProgress, MarkFailedRefusedTerminal. `#[non_exhaustive]` retained.
- Resolution: all five fixes applied in one redispatch; all four gates clean. 146 unit + 5 integration tests pass.
- Carry-forwards for Phase 8: REQ-STATE-13 single-transaction discipline holds across all write subcommands. The `--config` global pattern (REQ-STATE-14) is solid. Plan-test list still has one gap to verify in Phase 8: the "concurrent service + subcommand" test where the service holds a write lock and a subcommand opens a second connection that retries via `busy_timeout`. Plan 5 wires the service; until then this test must spawn a side-channel connection and force a brief lock conflict to exercise the retry path.

### Phase 8: Test pass + coverage check (plan step 10)
- Audit pass: cross-referenced the 12 plan-step-10 bullets and the 15 spec Success Criteria bullets against the existing 146 unit + 5 integration tests. Two real gaps surfaced:
  1. Plan-step-10 bullet 12 (concurrent service + subcommand `busy_timeout` retry) — no test existed; carry-forward from Phase 7 explicitly named it.
  2. Plan-step-10 bullet 4 (forward migration produces same schema as fresh open) — partial coverage. The version-equality assertion existed (`apply_pending_brings_fresh_db_to_max_version`) but no test compared the schema fingerprint between the two entry points (`StateDb::open` vs. `apply_pending` directly), so a CREATE INDEX added to one path but not the other could drift undetected.
- Filled both gaps:
  - `state::tests::concurrent_holder_and_observe_resolves_via_busy_timeout` (`mod.rs`, `multi_thread` runtime, 2 worker threads): a `std::thread`-spawned holder opens its own `rusqlite::Connection`, sets the same 5-second `busy_timeout` the service uses, BEGIN IMMEDIATE + INSERT to acquire the WAL write lock, signals via `std::sync::Barrier`, holds 200 ms, then commits. Main task awaits the barrier through `spawn_blocking`, then calls `mgr.observe()` bounded by `tokio::time::timeout(3s, ...)`. The observe must succeed via `busy_timeout` retry. Side-channel reads after the holder joins prove both transactions committed (two `intents` rows; the observe's state row at `pending`).
  - `state::tests::fresh_open_and_apply_pending_produce_identical_schema` (`mod.rs`): runs `apply_pending` against a bare `Connection` and `StateDb::open` against a separate path, then compares `sqlite_master` fingerprints (`name` + `sql` for each table/index, sorted). Catches one-sided DDL drift between the two entry points.
- Coverage pass with `cargo tarpaulin 0.35.4` (`cargo tarpaulin --all-features --out Stdout --exclude-files 'tests/*' --packages commission-runner --skip-clean -- --test-threads=1`). Initial baseline: 84.51% aggregate over `src/state/**`. To clear the 90% target without regressing scope, added 14 more tests targeting genuinely-reachable branches that the per-phase tests had skipped:
  - `mod.rs`: `state_db_debug_impl_elides_connection`, `state_manager_debug_impl_does_not_panic`, `open_in_memory_db_surfaces_pragma_rejected_for_journal_mode` (this one drives the `PragmaRejected` branch by exploiting that `:memory:` cannot run in WAL mode — the read-back returns `"memory"` and the verify-after-set guard correctly rejects).
  - `cli.rs`: `run_state_with_malformed_config_json_returns_config_load_error` (JSON-parse branch in `load_stub_config`); `run_db_loads_config_and_dispatches`, `run_db_without_config_path_returns_error` (symmetry with `run_state` config-loader); `state_list_with_dir_and_state_filters_combined` (covers the dual-filter SQL-builder branch); `state_mark_failed_unknown_intent_id_returns_error`, `state_mark_failed_after_clear_returns_intent_not_found` (intents-row-present-but-state-row-cleared branch); `state_list_dir_filter_with_no_matching_rows_emits_nothing`; `write_or_pipe_treats_broken_pipe_as_graceful_exit`, `write_or_pipe_surfaces_other_io_errors`, `write_block_or_pipe_treats_broken_pipe_as_graceful_exit`, `write_block_or_pipe_surfaces_other_io_errors` (custom `Write` impls that synthesize `BrokenPipe` and `Other` I/O errors); `query_show_surfaces_timestamp_parse_from_corrupted_row` (side-channel UPDATE corrupts `intents.created_at` to drive the decoder's `TimestampParse` branch).
  - `intents.rs`: `row_to_intent_surfaces_timestamp_parse_for_corrupted_created_at`.
  - `state_table.rs`: `terminal_state_display_renders_wire_spelling`; `list_in_progress_surfaces_timestamp_parse_for_corrupted_intents_created_at`; `list_terminal_by_dir_surfaces_timestamp_parse_for_corrupted_state_created_at`.
- Two tests were drafted and removed: `query_list_surfaces_invalid_state_value_from_corrupted_row` and its show-row sibling. The schema's `CHECK (state IN (...))` constraint blocked the corruption seeding in both directions (raw side-channel UPDATEs and direct INSERTs), proving the decoder's `InvalidStateValue` branches are unreachable as long as the CHECK is in place. The branches are kept as defense-in-depth and recorded as deliberately uncovered.
- Final per-file coverage:
  - `src/state/mod.rs`: 118/131 = **90.08%**
  - `src/state/cli.rs`: 239/266 = **89.85%** (fractionally under 90% individually; aggregate clears the bar)
  - `src/state/intents.rs`: 28/31 = **90.32%**
  - `src/state/schema.rs`: 30/35 = **85.71%**
  - `src/state/state_table.rs`: 172/189 = **91.01%**
  - **Aggregate `src/state/**`**: 587/652 = **90.03%** (target: 90%)
- Uncovered lines deliberately left uncovered, with rationale:
  - `intents.rs:130`: `last_insert_rowid` `IntegralValueOutOfRange`. Unreachable for any successful INSERT into `INTEGER PRIMARY KEY`; SQLite cannot allocate a rowid >= 2^63.
  - `intents.rs:148-149`: same defensive `IntegralValueOutOfRange` in `row_to_intent`.
  - `mod.rs:299-300`: `StateError::Open` mapping. Reachable only when `Connection::open_with_flags` itself fails after the parent-dir check; not synthesizable on a writable tempdir.
  - `mod.rs:367-394`: `PragmaRejected` branches for `synchronous` / `foreign_keys` / `busy_timeout`. No commercially available SQLite build refuses these settings; defense-in-depth only. (The `journal_mode` branch is now covered via the `:memory:` test.)
  - `mod.rs:502`: `IntegralValueOutOfRange` defensive guard inside `observe`.
  - `mod.rs:804`: tarpaulin attribution noise on a single-line argument; the function body is exercised by sweep tests.
  - `schema.rs:171`: `OptionalOrFalse::QueryReturnedNoRows` arm for the `current_version` existence check. The path is exercised on an empty DB (`current_version_is_zero_on_empty_db`), but tarpaulin attributes the arm to the unreachable side because the production path goes through `query_row(...).optional()` instead.
  - `schema.rs:245-246, 252-253`: bookkeeping-row INSERT and final commit failure paths inside the migration loop. Reachable only on disk-full or DB corruption mid-migration; not synthesizable.
  - `state_table.rs:63-64` ARE now covered by `terminal_state_display_renders_wire_spelling`. The remaining uncovered defensive lines (225, 291: `StatementChangedRows` after PK-uniqueness UPDATE; 580: `let pending_rows = { ... }` block-start attribution noise; 636-637, 675-676, 745-747: `IntegralValueOutOfRange` in joined-row decoders; 685, 687, 694, 698, 713-714, 716: `InvalidStateValue` and `TimestampParse` branches that the schema's CHECK constraint or the `intents`-side test already guard) remain defensive.
  - `cli.rs:298-300`: `format_list_row_json` `unwrap_or_else(unreachable!())`. Truly unreachable: `ListRow` has no `NaN`-bearing fields and no maps with non-string keys.
  - `cli.rs:351`: `match` arm attribution noise on `DbCommand::Version`.
  - `cli.rs:549, 551, 564, 636, 638, 658`: `IntegralValueOutOfRange` and `StatementChangedRows` defensive guards inside `clear_state_row` / `mark_state_failed`. Each is documented with a `REQ-STATE-10b` comment.
  - `cli.rs:677-678, 726-727`: same `IntegralValueOutOfRange` shape in `decode_list_row` / `decode_show_row`.
  - `cli.rs:684, 686, 733, 735`: `InvalidStateValue` decoder branches blocked by the schema's CHECK constraint (see removed-tests note above).
  - `cli.rs:693, 697, 752, 756, 760, 764, 789-791`: `TimestampParse` decoder branches for `started_at` / `ended_at` / `state.created_at` / `state.updated_at`. The intents.created_at and state.created_at branches are covered transitively via the intents.rs and state_table.rs corruption tests; the rest are symmetric and defensive.
- Final test count: **172** total (167 unit + 5 integration), up from 151 (146 unit + 5 integration).
- All five gates clean: `cargo fmt --check`, `cargo clippy --all-targets --all-features -- -D warnings`, `cargo build --all-features --locked`, `cargo test --all-features --locked`, `cargo audit --deny warnings`.

### Phase 9: Final validation (plan step 11)

Two parallel reviews on the post-Phase-8 implementation: `lore-development:plan-reviewer` against plan + spec + audit, and `pr-review-toolkit:silent-failure-hunter` against `src/state/` + `src/main.rs`.

**Plan-reviewer verdict**: "Plan 2 is complete and Plan 3 can proceed." All 19 REQ-STATE-* requirements have an implementing file:function and at least one test that proves the requirement; all 15 spec Success Criteria are covered at the code level. Four criteria (#4, #10, #14, and implicitly #8) have DB-side primitives complete with the orchestration explicitly deferred to Plan 5/3. Three minor priority improvements named: (1) record the `&mut Connection` signature change in this Divergence section, (2) annotate the four Plan-5-dependent success criteria explicitly, (3) consider a CI-level SQLite version assertion against the audit's `>= 3.50.2` floor. The first two are recorded below; the third is logged as a follow-up audit item, not a Plan 2 blocker.

**Silent-failure-hunter findings**: three real holes, all fixed in one redispatch:

1. **CRITICAL** — `current_version` (`schema.rs:156`) used `Ok(u32::try_from(version.max(0)).unwrap_or(0))`, which silently coerced both negative and `> u32::MAX` schema versions to 0. This bypassed REQ-STATE-16 (future-version refusal) for corrupt or tampered DBs: a recorded version like `5_000_000_000` would be reported as `current = 0`, and the runner would re-apply every migration over a possibly-corrupt schema. Fixed by adding `MigrationError::CorruptVersion { value: i64 }` (placed last in the variant order, `#[non_exhaustive]` retained), rejecting `version < 0` explicitly, and surfacing `try_from` failures as the typed error. Two new tests: `current_version_surfaces_corrupt_version_for_negative_value` and `current_version_surfaces_corrupt_version_for_value_above_u32_max`.

2. **HIGH** — `discriminate_zero_rows` in `state_table.rs` took `expected: &'static str` as a parameter but discarded it via `let _ = expected;` and returned the unit `TransitionOutcome::Stale`. The `expected` parameter was dead, the diagnostic context (the `observed_state` string) was dropped before any caller could log it, and the documented isolation-violation case (`observed == expected`) was indistinguishable from ordinary staleness. Fixed by changing `TransitionOutcome::Stale` from a unit variant to a struct variant `Stale { observed: String }` (drops `Copy` from the derive but keeps `Clone`/`Eq`/`Debug`), removing the `expected` parameter from the discriminator entirely, and updating the three transition tests + one StateManager test that pattern-matched on `Stale`.

3. **MEDIUM** — `sweep_in_progress_to_failed` and `sweep_pending_with_missing_files` in `state_table.rs` discarded `rows_affected` from their bulk and per-row UPDATEs. Phase 7 had applied the rows-affected assertion pattern to `clear_state_row` and `mark_state_failed` in `cli.rs` after a Critical review finding; the same pattern was inconsistently applied to the sweeps. Fixed: bulk sweep now compares `rows_affected` against the pre-selected `rows.len()`; per-row sweep asserts `rows == 1` per UPDATE. Mismatches surface as `StateError::Sqlite(rusqlite::Error::StatementChangedRows(n))` matching the pattern from `transition_to_in_progress`.

Resolution: all three fixes applied in one redispatch; all five gates clean. Test count 167 → **169** unit (+ 5 integration), aggregate `src/state/**` coverage holds.

## Divergence

The plan and implementation match almost exactly. Recorded deviations, in plan-step order:

- **Plan steps 5 + 7 — `&mut Connection` on transition and sweep helpers** (orchestrator-approved during Phase 5). Plan wording specified `&Connection` for `transition_to_in_progress`, `transition_to_terminal`, and the sweep helpers. The implementation takes `&mut Connection` because `Connection::transaction_with_behavior` requires exclusive access. Listing functions (`list_in_progress`, `list_pending`, `list_terminal_by_dir`) keep `&Connection`. No spec impact; documented in each function's doc comment.

- **Plan steps 5 + 7 — phase ordering** (orchestrator-approved during Phase 2). Plan listed schema DDL (step 3) and migrations (step 8) as separate non-adjacent steps, but `StateDb::open` (step 2) calls the migration runner internally. Implementation combined steps 3 + 8 into Phase 2 and built `StateDb::open` (step 2) as Phase 3. Identical precedent to plan 1 phase 3 (schema wrapper before registry). No requirement-coverage impact.

- **Plan step 5 — `TransitionOutcome::Stale` carries `observed: String`** (orchestrator-approved during Phase 9 silent-failure-hunter fix). Plan's sketch had `Stale` as a unit variant; the implementation now has `Stale { observed: String }` so callers can log the actual stale state. The variant change is forward-compatible because `TransitionOutcome` is `#[non_exhaustive]`.

- **Plan step 9 — `MarkFailed` clap struct does NOT carry `--force`** (orchestrator-approved during Phase 7 review fix). Plan's clap sketch included `force: bool`. Spec REQ-STATE-12 forbids the override on terminal records; keeping the field as a documented no-op was a UX trap. Implementation removes the field; clap rejects `--force` at parse time.

- **Plan step 9 — top-level `--config` is `Option<PathBuf>` not `PathBuf`** (orchestrator-approved during Phase 7). Clap 4 forbids combining `global = true` with `required = true`. Implementation models `--config` as optional and surfaces `StateError::ConfigPathRequired` at dispatch time before any DB work. Operator-readable error message.

## Plan-5 dependencies (success criteria handoff)

Four spec success criteria have DB-side primitives complete in Plan 2 but require orchestration in subsequent plans to be fully exercised. Recorded so the Plan 5 implementer knows which DB seams to wire:

- **#4** (`pending → in_progress → succeeded` produces three durable transactions; recovery sweep transitions `in_progress` → `failed`): Plan 2 covers the three-transaction durability via `pending_then_in_progress_then_succeeded_is_three_independent_commits` and the recovery sweep via `sweep_in_progress_to_failed_through_facade`. Plan 5 wires the actual restart trigger and worker dispatch.
- **#8** (`state clear` re-dispatch path): Plan 2 covers the StateManager-side primitive (`observe_recreates_state_row_after_clear`). Plan 5 wires the dir scan that re-observes the file.
- **#10** (`state clear --force` during active dispatch causes worker to cancel backend, drop sidecar, write no response file): Plan 2 surfaces the `OperatorClear` outcome through `complete()`. Plan 5 wires the cancellation token + Plan 3 wires the sidecar-drop and response-file suppression.
- **#14** (renamed intent file produces new `intents` row + new `intent_id`; prior pending/in_progress transitions to `failed`): Plan 2 covers the prior-row transition via `sweep_pending_with_missing_files_through_facade`. Plan 5 wires the filesystem watcher's delete + create event handling.

## Open follow-ups

- **CI-level SQLite version check** (audit recommendation, plan-reviewer priority #3). `cargo audit` cannot detect C-library CVEs hidden inside a Rust crate. A small build-script-or-CI-step that asserts the bundled `SQLITE_VERSION` is `>= 3.50.2` would catch a future rusqlite bump that regresses the bundled SQLite. Not a Plan 2 blocker; logged for a future audit pass or as a CI-hardening item attached to Plan 5.
- **`IntegralValueOutOfRange(0, i64::MAX)` synthetic-payload pattern**. Used at multiple u64/i64 boundaries (intents.rs, state_table.rs, cli.rs, mod.rs) as a defensive guard for unreachable rowid overflows. The synthetic payload is mildly lossy (the original `u64` value is gone). Phase 4 review flagged it as borderline; if a Plan 5+ caller ever exposes intent_ids from an untrusted source, replace with a dedicated `StateError::InvalidIntentId` variant carrying the actual value.

## Summary

Plan 2 of 6 complete. 19 REQ-STATE requirements implemented, 15 success criteria covered (4 with explicit Plan 5/3 orchestration handoff). 169 lib unit + 5 integration tests; aggregate `src/state/**` coverage 90.03%. All five CI gates clean. Plan 3 (response format) can proceed.
