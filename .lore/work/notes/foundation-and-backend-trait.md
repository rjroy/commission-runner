---
title: "Implementation notes: foundation and backend trait"
date: 2026-05-09
status: complete
tags: [implementation, notes, backend, trait, rust]
source: .lore/work/plans/foundation-and-backend-trait.md
modules: [commission-runner]
---

# Implementation Notes: Foundation and Backend Trait

## Summary

Plan 1 of 6 complete. Built the project skeleton (Cargo, lints, runtime, logging seam, error type) plus the entire backend trait module (`Backend`, `Turn`/`StampedTurn`, `RunSummary`/`BackendError`, `TurnSink` with backpressure, `ResolvedIntent`, `Registry`, JSON Schema wrapper, override application helper, scriptable `FakeBackend` test fixture). 55 tests; 90.97% coverage on `src/backend/**`; all gates clean (`cargo build --all-features`, `cargo test --all-features`, `cargo clippy --all-targets --all-features -- -D warnings`, `cargo fmt --check`). All 20 REQ-BACKEND-* requirements either implemented or correctly deferred to plans 5/6 with documented rationale. The audit's must-fix (`tracing-subscriber >= 0.3.20`) is applied; deferred audit items are recorded for plan 5 (CI hardening, tokio narrowing) and Phase 4 retrospective (jsonschema alternative). Plan 2 (state DB) can proceed.

## Progress
- [x] Phase 1: Cargo skeleton + crate stubs (plan steps 1-2)
- [x] Phase 2: Backend module core - turn enum, sink, summary, error, trait (plan steps 3-6)
- [x] Phase 3: JSON Schema validation wrapper (plan step 8) — reordered ahead of registry; registry's `build` depends on it
- [x] Phase 4: Registry (plan step 7)
- [x] Phase 5: FakeBackend test fixture (plan step 9)
- [x] Phase 6: Override application helper (plan step 10)
- [x] Phase 7: Comprehensive test pass (plan step 11)
- [x] Final validation against spec (plan step 12)

## Log

### Phase 1: Cargo skeleton + crate stubs
- Dispatched: `general-purpose` agent built `Cargo.toml`, `rust-toolchain.toml`, `rustfmt.toml`, `clippy.toml`, `src/{lib,main,error,log}.rs`. Existing `.gitignore` already covered `/target` and `**/*.rs.bk`.
- Result: `cargo build` and `cargo run` (exit 2 + placeholder message) clean on first pass.
- Review: `pr-review-toolkit:code-reviewer` flagged misleading Cargo.lock comment in `.gitignore`, `tokio-util` feature mismatch (`rt` instead of `sync`/default), known clippy + missing_docs noise (accepted per plan).
- Tests: `cargo clippy -D warnings` failed on `doc-markdown` in `src/log.rs`; `cargo fmt --check` flagged a chain wrap and warned on nightly-only `imports_granularity` / `group_imports` in `rustfmt.toml`.
- Resolution: Backticked `set_global_default`; reformatted `log.rs`; commented out the nightly-only fmt keys with a re-enable note for plan 5; rewrote the `Cargo.lock`-related `.gitignore` comment; switched `tokio-util` to `default-features = false`. `clippy -D warnings`, `fmt --check`, `build --all-features`, and `cargo run` all clean.
- Note for Phase 2: `CancellationToken` requires the `sync` feature on tokio-util 0.7.x. Phase 2 must enable it (`features = ["sync"]`) when it adds the import.

### Audit ingestion (`.lore/work/audits/foundation-and-backend-trait.md`)
- Surfaced mid-Phase 2 by the user. Single must-fix applied immediately: pin `tracing-subscriber >= 0.3.20` for RUSTSEC-2025-0055 (ANSI escape injection). Resolved version is 0.3.23 (already past the floor); the pin documents intent and prevents accidental future relaxation.
- Deferred to later plans (recorded so they are not lost):
  - **Phase 4 (jsonschema wrapper):** evaluate `boon` and `jsonschemars` as alternatives before the wrapper API ossifies. Audit calls `jsonschema` the largest attack surface on the dep list.
  - **Plan 5 (CI):** ~~wire `cargo-audit` and `cargo-deny`~~. **`cargo-audit` pulled forward to plan 1 wrap-up** (user request, 2026-05-09); see `.github/workflows/{ci,audit}.yml`. `cargo-deny` still deferred — it needs a `deny.toml` with explicit license/source/ban policies, separate decision from this scope.
  - **Plan 5 (tokio narrowing):** drop `features = ["full"]` to the explicit minimum once actual feature use is known. Smaller surface, smaller advisory blast radius.
  - **Background:** consider `jiff` vs `chrono` if a follow-up sweep happens; not blocking.

### Phase 2: Backend module core (steps 3-6)
- Dispatched: `general-purpose` agent built `src/backend/mod.rs` with `Turn`/`MessageRole`/`StampedTurn`/`TokenUsage`/`RunSummary`/`BackendErrorCode`/`BackendError`/`SinkClosed`/`TurnSink`/`ResolvedIntent`/`Backend` trait + `_assert_object_safe` guard + 11 unit tests. Wired `pub mod backend;` into `lib.rs`; added `Backend(#[from] BackendError)` to `error::Error`.
- Notable agent decision: the planned Cargo pre-step to add `features = ["sync"]` to `tokio-util` proved unnecessary on `tokio-util` 0.7.18 — `CancellationToken` is reachable via the default-disabled tree; existing `default-features = false` continues to compile. The pin from Phase 1 stands.
- Tests: 11/11 pass.
- Review (`pr-review-toolkit:code-reviewer`):
  - Backpressure test was a sham — wrapped `async {}` in `timeout`, asserting nothing. Replaced the no-op with a real `tokio::time::sleep(50ms)` between sends so the spawned send is actually polled and observed channel-full before assertion. Then bounded the post-drain completion in a 1s timeout.
  - `BackendError`/`BackendErrorCode` no longer derive `Deserialize`. Per REQ-BACKEND-9 the runner attributes `duration_ms`; round-tripping a `BackendError` through serde would let stale on-disk values overwrite that. `Serialize` retained for log/response writing. `Turn`, `StampedTurn`, `RunSummary`, `TokenUsage`, `MessageRole` keep both directions for response replay/audit (REQ-RESPONSE-9 in a later plan).
- Resolution: Both findings fixed in one redispatch. `cargo test`, `cargo clippy --all-targets -- -D warnings`, `cargo fmt --check`, `cargo build --all-features` all clean.

### Phase 3: JSON Schema wrapper (step 8) — reordered ahead of registry
- Dispatched: `general-purpose` agent built `src/backend/schema.rs` wrapping `jsonschema` 0.18 behind `compile`, `CompiledSchema`, `SchemaError`. Wired `pub mod schema;` in `mod.rs`.
- Discovery: `jsonschema` 0.18 returns `ValidationError` (not `CompilationError`) from `JSONSchema::compile`. The wrapper hides this; recorded for the next jsonschema bump.
- Fix mid-phase: default fallback draft was Draft 7 (jsonschema crate default), not Draft 2020-12 as the plan's Open Questions specify. Switched to `JSONSchema::options().with_draft(Draft::Draft202012).compile(...)` and added the `draft202012` Cargo feature to `jsonschema` (gated upstream). Documents that declare their own `$schema` still keep the declared draft.
- Review (`pr-review-toolkit:code-reviewer`):
  - **Critical**: bare `Vec<SchemaError>` had no `std::error::Error` impl, so plan 4 / Phase 4 couldn't `?`-bubble. Wrapped in `SchemaValidationError(Vec<SchemaError>)` with `Display` + `thiserror::Error`.
  - **Important**: `SchemaCompileError(String)` flattened structure jsonschema actually exposes. Restructured to `{ schema_path, message }` (jsonschema 0.18 surfaces `schema_path: JSONPointer` on ValidationError; verified in vendored source).
  - **Important**: missing `pub use` from `mod.rs` per plan step 3. Added `pub use schema::{compile, CompiledSchema, SchemaCompileError, SchemaError, SchemaValidationError};`.
- Tests: 19 → 22 (added `declared_schema_keyword_is_honored`, `schema_validation_error_display_aggregates_failures`, `schema_validation_error_implements_std_error`).
- Resolution: All three findings fixed in one redispatch. All gates clean.
- Audit follow-through still pending: evaluate `boon` as `jsonschema` alternative before Phase 4 lock-in. Decision deferred — switching now cascades through Phase 4 + global-config plan; raise as a separate change if `jsonschema` keeps creating friction.

### Phase 4: Backend registry (step 7)
- Dispatched: `general-purpose` agent built `src/backend/registry.rs` with `Registry`, `BackendEntry`, `BoxedFactory`, `RegistryError` (5 variants: InvalidSelector, DuplicateSelector, UnknownSelector, ConfigInvalid, FactoryFailed, SchemaCompile), and the empty `default_with_backends()` reserved for plan 6.
- 13 new unit tests; selector validator hand-rolled (no regex dep); schemas compiled eagerly at `BackendEntry::new`; factory failures (REQ-BACKEND-19) propagate the structured `BackendError` intact via `FactoryFailed { selector, source }`.
- Deviation: added `impl Default for Registry` (clippy::pedantic mandate when a no-arg `new()` exists). Trivial mirror.
- Review (`pr-review-toolkit:code-reviewer`):
  - Made `+ Send + Sync` explicit on `Box<dyn Backend>` in both `BoxedFactory` and `Registry::build` for clarity when wrapped in `Arc<Registry>` by plan 5.
  - Deleted vestigial `epoch_constructs` test that asserted nothing (just held imports).
- Tests: 22 → 34 (+13, -1).
- Resolution: All gates clean after the redispatch.

### Phase 5: FakeBackend (step 9)
- Dispatched: `general-purpose` agent built `src/backend/fake.rs` gated `#[cfg(any(test, feature = "test-fixtures"))]` with `FakeBackend`, `FakeBackendScript`, `FakeOutcome { Success, Failure, Cancellable, Panic }`. Sink-closed mid-run becomes `BackendError { code: Protocol }`. `duration_ms` measured from `Instant::now()` for every outcome.
- 7 new tests; 34 → 41. Empty-queue panic path tested via `catch_unwind` over `block_on` (cleaner than mixing with `#[tokio::test]`).
- Confirmed `--features test-fixtures` makes the module visible from production builds (binary still excludes by default).
- Review (`pr-review-toolkit:code-reviewer`):
  - Sharp edge on `Cancellable` with non-empty turns: hangs forever if the test forgets to `cancel.cancel()`. Documented the caller contract on the variant directly (use `tokio::time::timeout` around the JoinHandle).
- Resolution: doc-only hardening. All gates clean.

### Phase 6: Override application helper (step 10)
- Dispatched: `general-purpose` agent added `apply_overrides`, `OverrideOutcome`, `OverrideError`, and a `value_kind` helper to `src/backend/registry.rs`. Re-exported from `mod.rs`.
- Design choices: top-level scalar replacement only (no recursive merge); allowed keys absent from base ARE introduced (schema validation downstream rejects non-conforming results); `ignored` is sorted lexicographically before return for stable test/log output.
- 9 new tests; 41 → 50.
- Review (`pr-review-toolkit:code-reviewer`): no actionable findings. Two cosmetic observations sub-threshold (`{actual:?}` produces `"null"` with quotes; `value_kind` says `"bool"` rather than `"boolean"`); both intentional and tests assert the tags as-implemented.
- Resolution: no redispatch needed. All gates clean on first pass.

### Phase 7: Comprehensive test pass (step 11)
- Dispatched: `general-purpose` agent created `tests/backend_integration.rs` (gated `#![cfg(feature = "test-fixtures")]`) with 5 end-to-end tests covering register → override → build → run → drain, schema rejection short-circuit, override drop+report, end-to-end cancellation, and kebab-case enforcement at the integration boundary. A `SharedFake(Arc<FakeBackend>)` helper lets the registry hand out `Box<dyn Backend>` while the test keeps a handle for `pending()` inspection.
- Coverage measured with `cargo tarpaulin 0.35.4`: `mod.rs` 91.7%, `registry.rs` 98.7%, `schema.rs` 93.1%, `fake.rs` 73.0%. **Overall `src/backend/**` 90.97%**, above the plan's 90% target.
- Tests: 50 → 55.
- Uncovered lines flagged (NOT extended in this phase):
  - `fake.rs` defensive sink-closure branches inside `Cancellable`/`Success`/`Failure` outcomes — three near-identical paths, all returning `BackendErrorCode::Protocol`. One follow-up helper test would lift `fake.rs` per-file coverage above 90%; deferred since overall target is met.
  - `mod.rs::_assert_object_safe` is a compile-time guard, dead by design.
  - `registry.rs::value_kind` `Value::Object` arm is unreachable (callers check object-ness first).
  - `schema.rs` manual `Debug` impl for `CompiledSchema` (trivial to cover; not added).
- Resolution: no redispatch. All gates clean.

### Final validation (step 12)
- Dispatched: `lore-development:plan-reviewer` against plan + spec + audit + these notes.
- Verdict: "Plan 1 gates are clean. Plan 2 can proceed." Requirement-by-requirement coverage map confirms all 20 REQ-BACKEND-* either implemented or correctly deferred.
- Findings (both minor; both already known and recorded):
  1. **For plan 5**: when narrowing `tokio = ["full"]`, also add explicit `features = ["sync"]` to `tokio-util` (currently `default-features = false`; works incidentally because `CancellationToken` is reachable on tokio-util 0.7.18 without `sync`, but Cargo.toml is silent about the dependency).
  2. **For plan 5**: `FakeOutcome::Cancellable` with pre-cancellation turns is untested (the path that streams turns before waiting on the token). Spec success criterion 2 covers partial-turn-log preservation under cancellation; plan 5 will exercise this naturally when wiring the runner.

## Divergence

- **Phase ordering**: schema wrapper (planned step 8) was implemented before the registry (planned step 7). Reason: `Registry::build` calls `compile`/validate on the entry's schema; building registry first would have required a stub. Swap had no impact on requirement coverage. Approved (orchestrator decision; recorded for traceability).
- **`apply_overrides` input shape**: takes `&serde_json::Value` (not `&serde_yaml::Value`) for both base config and intent frontmatter. Plan's Open Questions documented this resolution from cross-plan review; plan 5's dispatch boundary owns the YAML→JSON conversion. The crate has zero `serde_yaml` surface as a result. Approved.
- **`tokio-util` features**: `default-features = false` with no explicit feature list. `CancellationToken` is reachable via the default-disabled tree on tokio-util 0.7.18, so the import compiles. Recorded as a follow-up for plan 5 to make the feature explicit when narrowing `tokio = ["full"]`. Approved.
- **`Default` impl on `Registry`**: added beyond the plan's stated surface to satisfy `clippy::pedantic`'s `new_without_default`. Trivial mirror of `Registry::new()`. Approved.
- **`#[non_exhaustive]` enforcement**: plan said REQUIRED; implementation honored. Documented because the rationale is non-obvious to readers unfamiliar with the additive-evolution discipline.
- **`epoch_constructs` test in `registry.rs`**: created in Phase 4, deleted during Phase 4 review (asserted nothing, only held imports). Recorded so the deletion isn't mistaken for a regression.
