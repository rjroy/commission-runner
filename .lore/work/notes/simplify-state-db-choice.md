---
title: "Simplification notes: state-db-choice"
date: 2026-05-09
status: complete
tags: [simplify, cleanup, code-quality, rust, state]
modules: [commission-runner]
---

# Simplification Notes: state-db-choice

## Files Processed

- src/state/mod.rs
- src/state/schema.rs
- src/state/intents.rs
- src/state/state_table.rs
- src/state/cli.rs
- src/main.rs

## Cleanup Agents Run

- code-simplifier:code-simplifier

## Results

### Simplification

- Agent: code-simplifier:code-simplifier
  Changes:
  - `src/state/schema.rs`: collapsed three near-identical `if let Err(e) = ... { return Err(MigrationError::MigrationFailed { version, source: e }) }` blocks in `apply_pending_against` into a single closure `to_failed = |source| MigrationError::MigrationFailed { version, source }` applied via `.map_err(to_failed)?` to the three rusqlite calls (execute_batch, execute, commit).
  - `src/state/state_table.rs`: extracted `parse_required_ts(column, raw) -> Result<DateTime<Utc>, StateError>` sibling helper to the existing `parse_optional_ts`. Replaced three inline `match DateTime::parse_from_rfc3339(...)` blocks (`row_to_intent`, plus `created_at` and `updated_at` in `row_to_terminal`). `parse_optional_ts` now delegates to `parse_required_ts` via `raw.map(...).transpose()`.
  - `src/state/cli.rs`: same `parse_required_ts` extraction next to the existing `parse_optional_ts`. Replaced the inline `intent_created_at` parse in `decode_show_row`.
  - `src/state/intents.rs`: no change (single timestamp parse site; helper would not pay for itself).
  - `src/state/mod.rs`: no change. The four-pragma block is structurally similar but each branch carries its own type-specific (string vs i64) read-back comparison; collapsing would risk simplifying away the defense-in-depth read-back protected by hard rule #6. Other near-duplications (StateManager async facade methods) are deliberate.
  - `src/main.rs`: no change (already minimal; the two-arm dispatch is 4 lines each — extracting a helper would not pay).
  - Public API surface unchanged. All 20 hard rules respected: `#[non_exhaustive]` enums untouched; `IntegralValueOutOfRange` synthetic-payload, `InvalidStateValue`, `TimestampParse`, `PragmaRejected` defensive branches preserved; `StatementChangedRows` rows-affected discipline + REQ-STATE-10b comments intact; panic in `error_columns_for_terminal` preserved; `Stale { observed }` struct variant preserved; manual `Debug` impls preserved.

### Testing

- Command: `cargo clean -p commission-runner && cargo fmt --all -- --check && cargo clippy --all-targets --all-features -- -D warnings && cargo build --all-features --locked && cargo test --all-features --locked && cargo audit --deny warnings`
  Result: Pass
  Tests: 169 unit + 5 integration (matches pre-cleanup baseline exactly; no tests added/removed/ignored). Independent verifier ran `cargo clean -p commission-runner` to defeat incremental caching before re-running gates. All six canonical "must keep working" tests present and passing: `partial_failure_rolls_back_only_the_failing_migration`, `concurrent_holder_and_observe_resolves_via_busy_timeout`, `pending_then_in_progress_then_succeeded_is_three_independent_commits`, `state_list_outputs_stable_tabular_format`, `current_version_surfaces_corrupt_version_for_negative_value`, `transition_to_in_progress_stale_when_row_already_in_progress`. Zero new clippy diagnostics surfaced under fresh build; `cargo audit` clean against 216 deps.

### Review

- Agent: pr-review-toolkit:code-reviewer
  Result: no issues
  Findings: behavior preserved at every site. The `to_failed` closure in `apply_pending_against` is rebuilt each loop iteration after `let version = migration.version` so each iteration captures its own version correctly; operation order (execute_batch → execute → commit) unchanged; `tx.transaction()?` deliberately NOT routed through the closure because that error precedes any version-specific work, matching pre-cleanup behavior. `parse_required_ts` in `state_table.rs` and `cli.rs` produces an identical `StateError::TimestampParse { column, value, source }` to the prior inlined match arms; `value` carries the moved `raw` string with no clone; `parse_optional_ts`'s delegation via `raw.map(...).transpose()` preserves `None → Ok(None)` and `Some(s) → parse → ...`. All three call sites in `state_table.rs` and the one in `cli.rs::decode_show_row` keep the rusqlite-friendly `Ok(Err(e))` outer shape; column labels (`"created_at"`, `"started_at"`, `"ended_at"`, `"updated_at"`) match originals. Regression tests (`row_to_intent_surfaces_timestamp_parse_for_corrupted_created_at`, the joined-row TimestampParse tests, and `query_show_surfaces_timestamp_parse_from_corrupted_row`) still pass against the helper. All 20 hard rules verified preserved by file:line spot-check. Both `parse_required_ts` helpers (state_table + cli) are doc-commented; the cli-side `parse_optional_ts` is private `fn`, not `pub(crate)`, so `#![warn(missing_docs)]` does not fire on it. Public API surface unchanged.

## Failures

(empty until something requires user intervention)
