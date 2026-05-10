---
title: "Simplification notes: global-config-schema"
date: 2026-05-09
status: complete
tags: [simplify, cleanup, code-quality, config]
modules: [config, log, state, backend]
---

# Simplification Notes: global-config-schema

## Files Processed

- src/config/mod.rs
- src/config/parse.rs
- src/config/error.rs
- src/config/interpolate.rs
- src/config/validate.rs
- src/config/reload.rs
- src/lib.rs
- src/error.rs
- src/log.rs
- src/state/cli.rs
- src/backend/registry.rs
- tests/config_integration.rs
- tests/config_redaction_audit.rs
- Cargo.toml

## Cleanup Agents Run

- code-simplifier:code-simplifier

## Hard constraints (from research — DO NOT violate)

- `ConfigError` is `Serialize`-only, NOT `Deserialize` (mirrors `BackendError`).
- `parse` / `RawConfig` / `RawGlobals` / `RawIntentDir` stay `pub(crate)`.
- Pipeline order parse → interpolate → validate is load-bearing; do not fold interpolation into typed deserialization.
- Diagnostic stable sort lives in `mod.rs::load` only; do not re-sort downstream.
- `is_redacted_ancestor_of` uses segment-aware matching (next char `.` or `[`); do NOT collapse back to bare `starts_with`.
- `ResolvedIntentDir::Debug` defensively redacts `backend_config` ONLY; do not broaden to `name`/`backend` (regression test pins this).
- Redaction marker `<redacted>` here is intentionally distinct from `[redacted]` in `src/response/redact.rs`; do not merge without a decision.
- `init_from` swallows `try_init` second-call error by contract; the new `INIT_ONCE`/`INIT_FAILED` mechanism is the only correct path.
- `default_with_backends()` empty stub with `TODO(plan-6)` is intentional scope discipline; do not tidy.
- Leave `// deliberately uncovered — <reason>` annotations in place.
- `sanitize_toml_message` strips secrets from serde echoes; do NOT remove or weaken the helper.
- `EnvVarMalformed.reason` is `&'static str` from a CLOSED set; do NOT widen to `String` or accept dynamic input.

## Cheap-wins to look for (from prior simplify retros)

- Repeated `if let Err(e) = ... { return Err(Wrap { source: e, .. }) }` → closure + `.map_err(...)?`.
- Parallel `match` arms → single `require_*` / `as_*` helper.
- Redundant `let mut x = x;` parameter rebinds.
- `&'static str` constants over `String` for stable wire spellings.
- Tolerate-NotFound file removal helpers.
- Duplicate small helpers across modules (we already de-duped `toml_to_json`, but watch for others).

## Results

### Simplification

- Agent: code-simplifier:code-simplifier
  Changes: -12 LOC across `mod.rs`, `error.rs`, `reload.rs`. Collapsed `redact_json_value` + `redact_all_strings_in` into a shared `redact_json_walk(value, path, &predicate)`; trimmed `interp_toml` String branch; unified two `writeln!` arms in `format_diagnostic_line` via a pre-formatted path prefix; dropped `bool_to_some` helper in favor of `(prior != new).then_some(new)` at call sites.
  Considered + rejected: `build_globals` `.map_or` style (clippy pedantic forces uglier `map_or_else`); `LogLevel`/`LogFormat` parser helper (would obscure the closed-set structure); merging `Severity` rank + display strings (different consumers want different strings); converting interp_toml Array/Table branches to iterator chains (manual for-loop preserves error-path readability); promoting `push_canonical` 4-tuple to a struct (not on the hot path, would touch fixture); collapsing test helpers in `validate.rs` (intentional TOML round-trip per the comment).

### Testing

- Command: `cargo test --all-features --locked` (plus the other four CI gates)
- Result: Pass (336 lib + 14 integration; counts unchanged from pre-cleanup, no test files modified)

### Review

- Agent: pr-review-toolkit:code-reviewer
- Result: no issues
- Findings: All four claimed simplifications verified as behavior-preserving. `redact_json_walk` correctly preserves both predicates (`|p| view.is_field_redacted(p)` for the standard path; `|_| true` for the bare-Debug defensive path). `format_diagnostic_line` unification preserves output bytes in both empty-path and present-path cases. `then_some` is semantically equivalent to the dropped `bool_to_some`. All hard constraints respected (segment-aware predicate kept, bare `ResolvedIntentDir::Debug` still redacts only `backend_config`, `init_from` machinery untouched, `sanitize_toml_message` intact, diagnostic sort still in `mod.rs::load`).

## Failures

(populated only if test or review failures occur)
