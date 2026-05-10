---
title: "Implementation notes: global config schema"
date: 2026-05-09
status: complete
tags: [implementation, notes, config, toml, hot-reload, env-interpolation, redaction]
source: .lore/work/plans/global-config-schema.md
modules: [commission-runner]
---

# Implementation Notes: Global Config Schema

## Progress

- [x] Phase 1: Cargo deps, module skeleton, path resolution, two-pass schema_version, strongly-typed deserialization (plan steps 1-5)
- [x] Phase 2: Env interpolation state machine + property tests (plan step 6)
- [x] Phase 3: Cross-field validation + per-backend JSON Schema validation (plan steps 7-8)
- [x] Phase 4: ResolvedConfig/View, reload diff, diagnostic formatting, startup summary; replaced `load_stub_config` shim in `state/cli.rs` (plan steps 9-12)
- [x] Phase 5: Reload-diff fixtures + integration tests + redaction grep test (plan step 13 + audit recs)
- [x] Phase 6: Fresh-eyes review + spec validation + final cleanup (plan step 14 + plan-reviewer)

## Carry-forward context (from research)

- Plan 4 must replace `load_stub_config` JSON shim at `src/state/cli.rs:186`. Preserve `StateError::ConfigPathRequired` and `StateError::ConfigLoad { path, message }` shapes — those are tested.
- Per-backend JSON Schema must go through `src/backend/schema.rs::compile` + `CompiledSchema::validate`, NOT raw jsonschema.
- Convention: `ConfigError` is `Serialize`-only (mirror `BackendError`); `#[non_exhaustive]` on every public enum; named variants over catch-alls.
- Module layout mirrors `src/state/` and `src/response/`: `mod.rs` is the public facade with `pub use` re-exports.
- Crate-wide lints: `#![warn(clippy::pedantic, clippy::nursery, missing_docs)]` must stay clean.
- Audit guidance: redaction must extend to every place a resolved value can appear (Debug, Display, error chains, panic messages). Add a `hunter2`-style grep test.
- Existing redaction marker `[redacted]` lives in `src/response/redact.rs::REDACTION_MARKER`. Plan calls for `<redacted>`. Decision pending whether to share or fork.
- CI gates: fmt, clippy `-D warnings --all-features`, build, test, audit. Run all locally before completing each phase.

## Log

### Phase 1: Parsing foundation (plan steps 1-5)

- Files: `Cargo.toml` (3 new deps), `src/config/{mod.rs, parse.rs, error.rs, interpolate.rs, validate.rs, reload.rs}`, `src/lib.rs` (`pub mod config`), `src/error.rs` (`Error::Config`).
- Stub modules created for Phases 2-4 with TODO markers so subsequent work drops into a known place.
- `ResolvedConfig` and `ReloadOutcome` are placeholders; Phase 4 fills them out.
- Approved deviation: `--config` CLI arg stays `Option<PathBuf>` (clap 4 forbids `global=true + required=true`); the existing `state/cli.rs` pattern surfaces the missing-config error in dispatch. Plan text was out of date on this point.
- `parse` is `pub(crate)`; `RawConfig` etc. are `pub(crate)` to satisfy `private-in-public`.
- `TextLocation` field stays `None` — `toml::de::Error::span()` returns a byte range that needs the source text to convert to (line, column). Acceptable per REQ-CONFIG-7 ("if available"). Marked `TODO(phase-4)`.
- `sanitize_toml_message` strips offending values from "invalid type" messages (audit recommendation: serde echoes secrets in error strings).
- Review caught three test gaps: (1) no test for unknown fields inside `[[intent_dirs]]`, (2) no coverage of TOML syntax error path, (3) tautological sanitization assertion. All three fixed in correction round.
- Tests: 19 in `src/config/parse.rs::tests`. Sanitizer-removal experiment confirmed the new leak test actually catches a regression.
- All five CI gates pass.

### Phase 2: Env interpolation (plan step 6)

- Files: `Cargo.toml` (proptest dev-dep), `src/config/error.rs` (+EnvVarMissing, +EnvVarMalformed), `src/config/interpolate.rs` (full implementation + tests).
- Implementation pivoted from a `String` accumulator to `Vec<u8>` accumulator + final `String::from_utf8` to avoid the `b as char` UTF-8 corruption bug for multibyte continuation bytes.
- `$${VAR}` escape implemented as a hand-copy of the `{...}` body (NOT a fall-through to the literal branch) so a `$` inside the escaped body is also copied literally instead of restarting `DollarSeen`. The plan-flagged "most error-prone" case has a dedicated unit test (`dollar_dollar_brace_escape_with_nested_pattern_emits_verbatim`) that asserts `$${OUTER${INNER}}` emits its body verbatim under a panicking lookup.
- `EnvVarMalformed.reason` is `&'static str` from a closed three-string set ("empty variable name" / "unterminated ${...} expression" / "invalid character in variable name") so the diagnostic cannot accidentally splice user-controlled text from the offending input.
- Empty resolved env value (`ENV=""`) still records a zero-length range and flips `is_redacted()`. Operators may use `""` to suppress a feature; the source remains sensitive.
- Tests: 23 unit + 3 property = 26 in `src/config/interpolate.rs::tests`. Property tests use `proptest` (1.x); the lookup closure panics in any test where it should not be invoked, so structural regressions are caught even if the value comparison happens to coincide.
- All five CI gates pass.
- Tester flagged four optional edge-case tests (multibyte prefix range, end-of-input range, bare `${OUTER${INNER}}` malformed, `${$$}` malformed). The malformed-name branch is already exercised by `${VA-R}` and `${1VAR}` tests; ranges are indexed in bytes so multibyte prefixes are structurally safe. Skipped without follow-up unless Phase 6 review requests them.

### Phase 3: Cross-field validation + per-backend JSON Schema (plan steps 7-8)

- Files: `src/backend/registry.rs` (+`BackendEntry::validate_config`), `src/config/error.rs` (+`Severity`, +`ConfigDiagnostic`, +`Validation` variant), `src/config/validate.rs` (full impl), `src/config/mod.rs` (`load` wires parse → validate → sorted diagnostics, plus E2E tests).
- `BackendEntry::validate_config` added so Phase 3 can validate against the schema without invoking the factory (plan step 8 explicitly forbids running the factory; that's plan 5's job). `Registry::build` already runs validation+factory together; the new accessor splits them.
- `ConfigDiagnostic` defined in `error.rs` now (with `severity`, `field_path`, `message`, `location: Option<TextLocation>`) so Phase 4's diagnostic formatting reuses it without restructuring.
- Diagnostic stable sort lives in `mod.rs::load` (severity desc → field path asc). Phase 4 step 11 must NOT re-sort.
- Path canonicalization skips intent_dir paths that already failed existence check; response_dir paths run after `create_dir_all` + write probe.
- Phase 3 reads RAW values (no interpolation yet). Path-existence check works with literal paths in tests; Phase 4 will need to either re-validate post-interpolation or re-order parse → interpolate → validate. Flagged for Phase 4 to decide.
- Review caught: dead `UnknownBackend` variant (deleted; selectors are reported via `Validation` diagnostics), missing `load` end-to-end tests (added 4: success, duplicate-name validation error, garbage TOML, missing-path I/O), missing sort-stability test (added 1), missing `toml_to_json` non-trivial coverage (added 3: datetime → RFC 3339, nested table, float).
- Tests: 13 in `validate.rs` + 5 in `mod.rs::tests` + 3 new helper tests. Suite size 303 lib + 5 integration.
- All five CI gates pass.

### Phase 4: Resolved config + reload diff + diagnostic formatting (plan steps 9-12)

- Files: `src/config/{mod.rs, error.rs, reload.rs}` (full rewrites of mod.rs and reload.rs; error.rs gained `REDACTION_MARKER`, `redacted` flag on `ConfigDiagnostic`, `StateDbPathChanged`, manual `Display`/`Error` impls), `src/log.rs` (+`init_from`), `src/state/cli.rs` (swapped `load_stub_config` JSON shim for `crate::config::load`).
- Pipeline ordering decision: parse → interpolate → validate (plan calls for this; audit recommended it). The validator now reads post-interpolation values, so path-existence checks see the resolved `${BASE}/intents` form. Fold-into-deserialization was rejected: serde would lose the field-path tracking the redacted set needs.
- Custom `Display for ConfigError` (multi-line for `Validation`) required dropping `derive(thiserror::Error)`. Manual `impl std::error::Error` is trivial because no variant carries a `source`.
- `ConfigDiagnostic` gained a `redacted: bool` flag. The current `format_diagnostic_line` substitutes the entire message with `<redacted>` when the flag is set; this is conservative but safe. A future Phase 5 refinement could introduce structured "this is the value substring" hints; the seam is in place.
- `ResolvedConfig` and `ResolvedIntentDir` have hand-rolled `Debug` impls. `ResolvedConfig::fmt` walks `intent_dirs` through `redact_json_value` so interpolated string leaves print as `<redacted>`. The bare `ResolvedIntentDir::fmt` (called without a parent in scope) defensively redacts EVERY string leaf in `backend_config`; tests should inspect the field directly.
- New public types: `LogLevel`, `LogFormat`, `ResolvedGlobals`, `ResolvedIntentDir`, `ResolvedConfig`, `ResolvedConfigView`, `ConfigDiff`, `DirModification`, `ModKind`, `GlobalsChange`, `REDACTION_MARKER`. New `ConfigError::StateDbPathChanged { from, to }` variant.
- `ModKind` kept as `Rebuild | NonRebuild` per plan note that name-rename folds into add/remove. No `RebuildAfterRename` variant.
- `state/cli.rs` test changes: `fixture_config` now writes TOML; the old "JSON parse failed" assertion was replaced with a check for "config error" prefix in the new multi-line message.
- `init_from(globals)` in `log.rs` mirrors `init_default`'s best-effort contract: `try_init` swallows the second-call error so tests calling it across multiple `LogLevel`/`LogFormat` combos do not panic.
- Tests added: 23 new (lib went 303 → 326). Coverage: `LogLevel`/`LogFormat` parse + reject (4), `cancellation_deadline_secs` valid+zero (2), `ResolvedConfigView` predicate + render_for_log (1), Debug-no-leak grep (1), `startup_summary_line` format (1), `per_dir_summary_lines` redaction (1), env-interpolation marks redacted (1), `ReloadOutcome` accepted+rejected (2), full `diff` algorithm (8), `init_from` no-panic (1), and minor reshuffles of the Phase 3 tests.
- Review caught two CRITICAL issues plus three test gaps:
  - Bare `starts_with` for redaction taint was unsound: `globals.log_level_extra` would inherit `globals.log_level`'s redaction. Replaced with a path-segment-aware `is_redacted_ancestor_of` helper that requires the next char after the prefix to be `.` or `[`. Bug-catch verified by reverting the fix and watching the new test fail.
  - `redact_message` had been wholesale-discarding messages on `redacted: true`; combined with the over-broad prefix match, this could eat useful schema-error text. Now a no-op pass-through with an `AUDIT NOTE` documenting the forward-compat seam (any future variant inlining values must do per-value substitution explicitly).
  - Defensive contract for `ResolvedIntentDir::Debug` was over-broad (redacted name + backend); narrowed to `backend_config` only with a doc comment pinning the contract, plus a regression test.
  - Added `ConfigError::Display` redaction probe (2 tests in `error.rs`), explicit response_dir/backend rebuild diff cases (2 tests in `reload.rs`), and tightened a `state/cli.rs` test to assert `ConfigLoad.path` is populated.
  - Suite size: 326 → 333 lib tests.
- All five CI gates pass.

### Phase 5: Fixtures + integration tests + redaction grep (plan step 13 + audit recs)

- Files added: `tests/config_integration.rs` (5 integration tests including the hot-reload re-resolution case), `tests/config_redaction_audit.rs` (4 audit-driven leak-grep tests), `tests/config/fixtures/reload_diff/{added_dir, removed_dir, modified_backend_config, name_change, globals_only_change, state_db_path_rejected}/{before.toml, after.toml, expected.json}` (6 fixture scenarios).
- One small production-code addition: `pub fn reload_with_lookup` in `src/config/mod.rs`, symmetric to `load_with_lookup`. Needed so the hot-reload re-resolution test could inject deterministic env values on both loads without mutating real OS env.
- Followed the project's existing single-file-per-test-crate pattern (`tests/backend_integration.rs` is the precedent), not `tests/config/mod.rs` + sub-files.
- Fixture loop discovers scenarios via `read_dir` and sorts; new fixtures don't require code edits. A separate sanity loop asserts the six documented names exist.
- `expected.json` schema is stable across scenarios: `{outcome: "accepted"|"rejected", diff: ..., rejection: ...}`. Single shared loader; descriptive panic messages name the file on parse failure.
- Redaction grep test uses the marker `hunter2-leak-marker`; checks Debug, Display, `render_for_log`, `startup_summary_line`, `per_dir_summary_lines`, every reachable `ConfigError` variant, plus a deeply-nested `tokens[2]` array case. Each `assert_no_leak` carries a labeled failure message identifying the surface.
- Integration test count: 5 → 14 (5 backend + 5 config_integration + 4 config_redaction_audit).
- Reviewer flagged "scope creep" outside `reload_with_lookup`; misread — those production files (`src/log.rs`, `src/error.rs`, `src/state/cli.rs`, `Cargo.toml`, `src/config/`) were added in Phases 1-4 and just appear uncommitted in the working tree. Dismissed.
- Reviewer suggested `#[must_use]` on `reload_with_lookup`; redundant because std already marks `Result` `#[must_use]`. Dismissed.
- All five CI gates pass.

### Phase 6: Fresh-eyes review + spec validation (plan step 14)

- Three reviewers ran in succession: `silent-failure-hunter` on `interpolate.rs`/`validate.rs` plus the rendering surfaces; `type-design-analyzer` on `ResolvedConfig`/`ResolvedConfigView`/`ConfigDiagnostic`/redaction predicates; then `lore-development:plan-reviewer` for spec conformance after corrections landed.
- Silent-failure-hunter caught three real HIGH bugs:
  - `push_canonical` silent skip on canonicalize failure (REQ-CONFIG-15 overlap detection silently incomplete) — fixed by emitting a `Severity::Warning` with the io::Error.
  - `init_from`/`init_default` swallowed BOTH "second call" and "first call genuinely failed" — fixed via `std::sync::Once` + `AtomicBool` flag, so a real install failure now warns to stderr while duplicate calls stay silent.
  - `<unrenderable>` fallback in `per_dir_summary_lines` discarded the serde error — fixed by logging via `tracing::warn!` before substituting.
- Type-design-analyzer caught real footguns:
  - Two redaction predicates with different semantics (`ResolvedConfigView::is_field_redacted` was exact-match while `is_redacted_ancestor_of` was segment-aware). Unified — view now uses segment-aware predicate so callers can't pick the wrong one.
  - `ConfigDiagnostic.redacted: bool` flag was a "remember to set this" footgun. Dropped the field; redaction is computed at render time from `(field_path, redacted_fields)`. `redact_message` deleted (was a no-op pass-through).
  - `ModKind::NonRebuild` was unreachable. Kept the enum with single variant `Rebuild` plus `#[non_exhaustive]` (avoids breaking the `expected.json` fixture format).
  - `InterpolatedRange { start, end }` reinvented `std::ops::Range<usize>`; replaced with the std type.
  - `cancellation_deadline_secs: u32` admitted zero; lifted to `NonZeroU32` so the constraint lives in the type.
  - Dead `_warnings` parameter on `build_globals` removed.
  - `#[non_exhaustive]` discipline tightened on `ResolvedGlobals`, `ResolvedIntentDir`, `ConfigDiff`, `GlobalsChange`, `DirModification`, `ConfigDiagnostic`. Closed sets (`Severity`, `LogLevel`, `LogFormat`, `ModKind`) intentionally kept exhaustive.
- Type-design-analyzer's biggest recommendation (private fields on `ResolvedConfig` + builder) was deferred — invasive and the public-fields shape is contained behind a stable predicate.
- Plan-reviewer then validated all 24 REQ-CONFIG-* requirements plus the spec's AI Validation items. Came back clean. Three minor non-blockers noted: REQ-CONFIG-18 lacked an explicit pinning test (added), REQ-CONFIG-2 `serve` subcommand surfaces missing-config in plan 5 (correct boundary), REQ-CONFIG-24 startup_summary_line includes `log_format` (superset, intentional and pinned by test).
- Final cleanup: added the REQ-CONFIG-18 pinning test (`interpolation_marker_in_integer_field_is_rejected_at_deserialize_not_resolve`); de-duplicated `toml_to_json` (deleted the `mod.rs` copy, routed through `validate::toml_to_json` — 22 LOC removed).
- Final test count: 336 lib + 14 integration = 350 tests.
- All five CI gates pass.

## Summary

Plan 4 of 6 (global config schema) is complete. The implementation introduces `src/config/` with a strict TOML parser, env-var interpolation with redaction tracking, schema-version handling, cross-field validation, per-backend JSON Schema dispatch, hot-reload diff, and structured operator-facing diagnostics. Six phases over the cycle: parsing foundation → interpolation → validation → resolved types/diff/diagnostics + state/cli.rs shim swap → fixtures + integration + redaction grep test → fresh-eyes review + spec validation. Dependencies on plan 1 (registry + JSON Schema) consumed via `BackendEntry::validate_config`; plan 5 will own the filesystem watcher trigger and the diff application order.

