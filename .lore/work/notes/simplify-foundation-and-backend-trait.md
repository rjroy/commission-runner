---
title: "Simplification notes: foundation-and-backend-trait"
date: 2026-05-09
status: complete
tags: [simplify, cleanup, code-quality, rust]
modules: [commission-runner]
---

# Simplification Notes: foundation-and-backend-trait

## Files Processed

- src/lib.rs
- src/main.rs
- src/error.rs
- src/log.rs
- src/backend/mod.rs
- src/backend/schema.rs
- src/backend/registry.rs
- src/backend/fake.rs
- tests/backend_integration.rs

## Cleanup Agents Run

- code-simplifier:code-simplifier

## Results

### Simplification

- Agent: code-simplifier:code-simplifier
  Changes:
  - `src/backend/registry.rs`: replaced `value_kind` + parallel `as_object()` calls with a single `require_object` helper; eliminated the unreachable `Value::Object` arm.
  - `src/backend/fake.rs`: extracted `sink_closed_error(started)` to dedupe three identical Protocol/"sink closed" constructions across `Cancellable`/`Success`/`Failure` outcomes; extracted `lock_scripts(&self)` to centralize the poison-panic message across `enqueue`, `pending`, `run`.
  - `tests/backend_integration.rs`: extracted `shared_fake_factory(Arc<FakeBackend>) -> BoxedFactory` to remove duplicated boxed-factory-closure code (~10 lines) shared by `registry_with_fake` and `register_rejects_non_kebab_case_selector`. Reordered so `SharedFake` is defined before first use.
  - `src/{lib,main,error,log}.rs`, `src/backend/{mod,schema}.rs`: no change (already minimal).
  - Public API surface unchanged. Doc comments preserved.

### Testing

- Command: `cargo build --all-features && cargo test --all-features && cargo clippy --all-targets --all-features -- -D warnings && cargo fmt --check`
  Result: Pass
  Tests: 55 passing (50 lib + 5 integration); zero compiler warnings, zero clippy diagnostics, zero fmt diffs. Independent verification dispatched after cleanup; verifier ran a fresh `cargo clean -p commission-runner` before re-running clippy and build to ensure gates pass on fresh artifacts (not cached).

### Review

- Agent: pr-review-toolkit:code-reviewer
  Result: no issues
  Findings: behavior preserved per helper. `require_object` returns identical `&'static str` tags as the prior `value_kind` (`"null"`, `"bool"`, `"number"`, `"string"`, `"array"`); `Value::Object` correctly returns `Ok(&Map)` instead of being dead-coded out, making the helper total. `sink_closed_error` produces an identical `BackendError` to the three inlined sites; per-run `Instant` preserved via the `started` parameter. `lock_scripts` retains the `"script mutex poisoned"` panic message and the guard drops before any `.await` (no `await_holding_lock` regression). `shared_fake_factory` is functionally equivalent to the prior inline factories. All four helpers are private; public API and re-exports untouched. 55 tests still pass.

## Failures

(empty until something requires user intervention)
