---
title: State DB implementation (plan 2 of 6)
date: 2026-05-09
status: open
tags: [implementation, state, sqlite, rusqlite, cli, migrations, silent-failure, orchestrator]
modules: [commission-runner, state]
related:
  - .lore/work/specs/state-db-choice.md
  - .lore/work/plans/state-db-choice.md
  - .lore/work/audits/state-db-choice.md
  - .lore/work/notes/state-db-choice.md
  - .lore/work/notes/simplify-state-db-choice.md
---

# State DB implementation (plan 2 of 6)

The work was building plan 2: the SQLite-backed state database (rusqlite, WAL, single-file), per-transition transactions, schema migrations, and the operator-facing `state` / `db version` CLI subcommands. Nine phases, ~6275 lines added, 169 unit + 5 integration tests, 90.03% aggregate coverage on `src/state/**`. All five CI gates clean, committed and pushed.

## What ran differently than the plan

The plan listed 11 steps in nominal order. Two reorderings were needed before code went down. Step 2 (`StateDb::open`) calls the migration runner from step 8 in its open flow, so step 8 had to land first. The orchestrator combined them into Phase 2 with a written rationale. This was the same precedent plan 1 hit (schema wrapper before registry); same fix.

The plan's clap sketches had `transition_to_in_progress` and friends taking `&Connection`. The implementation needed `&mut Connection` because `Connection::transaction_with_behavior` requires exclusive access. Caught at implementation time, recorded in each function's doc comment, written into the Divergence section at the end.

The plan's `MarkFailed` clap struct included a `force: bool` field. The implementation initially kept it as a documented no-op "for parity with `state clear`." Phase 7 review flagged this as a UX trap — REQ-STATE-12 is unambiguous about no `--force` override on terminal records. The field came out entirely; clap now rejects `--force` at parse time.

The plan's `--config` was sketched as global+required. Clap 4 forbids that combination. The fix was modeling `--config` as `Option<PathBuf>` and surfacing `StateError::ConfigPathRequired` at dispatch time. This is recorded in Divergence; future plans on this binary will inherit the workaround.

## Where the orchestrator process broke its own rules

Twice the implementation agent wrote Phase log entries directly into the notes file rather than waiting for the orchestrator to record them — once after Phase 5 and once after Phase 8. Both times the user signaled the change as intentional. The orchestrator accepted the in-place updates, validated against the diff, and continued. The orchestrator's process docs say only the orchestrator updates the notes; the practical answer ended up "the implementation agent can also update the notes if its scope crosses a phase boundary, and the orchestrator validates rather than rewrites." Worth noting that the convention is descriptive, not prescriptive.

The `transition_to_in_progress` discriminator branch where `observed_state == expected` (theoretically unreachable under IMMEDIATE isolation) initially folded silently into `Stale`. The Phase 5 reviewer flagged it sub-threshold ("justified-but-quiet"). It survived to Phase 9, where the silent-failure-hunter named it as a real finding: the `expected` parameter was dead, the `Stale` variant was a unit so the observed state was dropped before any caller could log it, and a real isolation violation looked identical to ordinary staleness. Fix: changed `Stale` to a struct variant `Stale { observed: String }`, removed the dead `expected` parameter from the discriminator. Drops `Copy` from `TransitionOutcome`; keeps `Clone`.

## Phase 9 silent-failure-hunter findings

Three real issues, all fixed in one redispatch:

- `current_version` in `schema.rs:156` did `Ok(u32::try_from(version.max(0)).unwrap_or(0))`. The `.max(0)` silently clamped negative versions; the `.unwrap_or(0)` silently swallowed `try_from` failures for values above `u32::MAX`. Both paths reported `current = 0` to `apply_pending_against`, which then re-applied every migration over a possibly-corrupt schema. REQ-STATE-16's future-version refusal was bypassed for exactly the corrupt-DB scenarios it was supposed to catch. New variant `MigrationError::CorruptVersion { value: i64 }` plus two regression tests.
- `discriminate_zero_rows` (above).
- `sweep_in_progress_to_failed` and `sweep_pending_with_missing_files` discarded `rows_affected` from their UPDATE statements. The bulk sweep didn't compare against the pre-selected `rows.len()`; the per-row sweep didn't assert `rows == 1`. Phase 7's review had applied the rows-affected assertion to `clear_state_row` and `mark_state_failed` in `cli.rs` after a Critical finding; the same pattern wasn't applied to the sweeps. Same antipattern, inconsistently caught.

The third one is the most interesting: an antipattern got caught in one file at Phase 7 and missed in a sibling file because nobody re-ran the same scan against state_table.rs. The plan called out the silent-failure-hunter for exactly this kind of cross-file consistency check at Phase 11.

## Phase 7 review took the most rounds

Five actionable findings on a single redispatch — one Critical (rows_affected discipline on `clear`/`mark-failed`), four Important (`--force` UX trap, `ConfigLoad` reused for unreachable JSON-serialize, silent `.ok()` on output writes, format-stability test asserting columns individually rather than byte-equal). All five were fixed in one round; all five were in `cli.rs`. The CLI surface was the highest-density review zone of the entire plan, which tracks — it's the operator-facing surface where silent failures are visible to humans piping `state list | awk`.

The `.ok()` on output writes fix introduced `write_or_pipe`/`write_block_or_pipe` private helpers in `cli.rs`. Treating `BrokenPipe` as a graceful exit but bubbling all other I/O errors solves the operator-pipes-through-`head` ergonomics without swallowing disk-full. The cleanup pass at the end of the plan didn't touch these.

The format-stability test fix needed pre-seeding the DB via a side-channel `rusqlite::Connection` because `manager.observe()` calls `Utc::now()` internally and timestamps had to be deterministic for byte-equal comparison. The orchestrator originally suggested either making the writer parameterizable for the dispatch test OR seeding directly; the implementer picked seeding. Both routes work; the pick was reasonable.

## The `IntegralValueOutOfRange(0, i64::MAX)` pattern

The synthetic-payload error variant showed up at u64/i64 boundaries across `intents.rs`, `state_table.rs`, `cli.rs`, `mod.rs`. Phase 4 review flagged it as borderline-but-below-threshold. Phase 9 review noted it's lossy (the original `u64` value is gone) but didn't escalate. It survived the simplify pass deliberately. Recorded as an open follow-up in the implementation notes: if a Plan 5+ caller exposes intent_ids from an untrusted source, replace with a dedicated `StateError::InvalidIntentId` variant carrying the actual value.

## Coverage

90% target hit by `src/state/**` aggregate (90.03%). `cli.rs` came in at 89.85% individually — fractionally under, but the aggregate cleared the bar. The Phase 8 agent drafted two tests for `InvalidStateValue` decoder branches (`query_list_surfaces_invalid_state_value_from_corrupted_row` and the show-row sibling) and removed them after discovering the schema's `CHECK (state IN (...))` constraint blocked the corruption seeding from any direction. The branches stay as defense-in-depth, deliberately uncovered, with rationale recorded.

The `cargo tarpaulin` invocation (`--all-features --out Stdout --exclude-files 'tests/*' --packages commission-runner --skip-clean -- --test-threads=1`) was lifted from plan 1's notes. `--skip-clean` and `--test-threads=1` were both load-bearing for getting a stable read on the bundled SQLite C compile.

## Concurrency test shape

The `concurrent_holder_and_observe_resolves_via_busy_timeout` test (Phase 8) uses a `std::thread`-spawned holder that opens its own rusqlite Connection (rusqlite is sync), sets the same 5-second `busy_timeout` the service uses, BEGIN IMMEDIATE + INSERT to acquire the WAL write lock, signals via `std::sync::Barrier`, holds 200 ms, then commits. Main task awaits the barrier through `spawn_blocking`, then calls `mgr.observe()` bounded by `tokio::time::timeout(3s, ...)`. The plan asked for `tokio::sync::Barrier`; the implementer used `std::sync::Barrier` because the holder is a `std::thread`. Equivalent timing semantics; no `sleep` for synchronization.

## Simplify pass

Three small surgical extractions, three files unchanged. The cleanup agent reported "already minimal" for `mod.rs`, `intents.rs`, and `main.rs` — the StateManager facade methods are deliberately near-duplicates (each is one lock + one delegate), the `mod.rs` four-pragma block has type-specific read-back comparisons that resist collapsing, and `main.rs` is too short for helper extraction to pay. The cleanup catches were:

- `apply_pending_against` had three near-identical `if let Err(e) = ... { return Err(MigrationError::MigrationFailed { version, source: e }) }` blocks. Collapsed into a per-iteration closure `to_failed = |source| ...` applied via `.map_err(to_failed)?` to the three rusqlite calls.
- `state_table.rs` and `cli.rs` both had inline `match DateTime::parse_from_rfc3339(...)` blocks for required timestamps and a sibling `parse_optional_ts`. Extracted `parse_required_ts` as the sibling helper; `parse_optional_ts` now delegates.

The hard-rule list given to the cleanup agent (20 items: `#[non_exhaustive]` enums, the `IntegralValueOutOfRange` payload, `StatementChangedRows` discipline + comments, defensive decoder branches, the `error_columns_for_terminal` panic, `Stale { observed }` struct variant, `MarkFailed` without `--force`, `--config` as `Option<PathBuf>`, manual `Debug` on `StateDb`, the `row_to_intent` decoder pattern, `apply_pending_against` as `pub(crate)`, `&mut Connection` on transitions, the timestamp format, `write_or_pipe`/`write_block_or_pipe`, `backend_error_code_str` co-location, etc.) was the full set of "this looks like duplication but it's deliberate" markers accumulated across 9 phases of review. The cleanup agent respected every one.

## Plan-5 dependencies

Four success criteria from the spec have DB-side primitives complete here but require Plan 5 (orchestration) or Plan 3 (response writer) to fully exercise: criterion 4 (three-transaction durability + recovery sweep wiring), criterion 8 (post-clear re-dispatch trigger), criterion 10 (operator-clear during dispatch — DB returns `OperatorClear`; backend cancellation, sidecar drop, and response-file suppression are Plan 5/3), criterion 14 (renamed-file delete+create event handling). Recorded explicitly in the notes' Plan-5 dependencies section so the next plan's orchestrator knows which seams to wire.

## Audit follow-up still open

The audit recommended a CI step asserting the bundled SQLite version is `>= 3.50.2` because `cargo audit` cannot detect C-library CVEs hidden inside a Rust crate. Not a Plan 2 blocker; logged for a future audit pass or as a CI-hardening item attached to Plan 5. The `rusqlite = "0.37"` caret-pin in `Cargo.toml` is the floor; `cargo audit` covers the Rust-side advisory database.

## Numbers

- Total commits: one (the wrap-up). Branch master, pushed `9a28cc0..b4a7d71`.
- Implementation phase agent dispatches: 8 (one per phase 1-7 plus Phase 8 audit/coverage).
- Review redispatches: 5 total (Phase 2 fixes, Phase 3 rename, Phase 7 fixes batch, Phase 9 silent-failure fixes, Phase 9 simplify cleanup).
- Code-reviewer dispatches: 8 (one per implementation phase plus the simplify review).
- Specialized reviewers: lore-development:plan-reviewer (Phase 9), pr-review-toolkit:silent-failure-hunter (Phase 9).
- Total tests at session end: 169 unit + 5 integration. Coverage: 90.03% aggregate on `src/state/**`.
