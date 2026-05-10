---
title: "Simplification notes: commission-runner-service"
date: 2026-05-09
status: complete
tags: [simplify, cleanup, code-quality, runner]
modules: [commission-runner]
---

# Simplification Notes: commission-runner-service

Simplifying the runner module + peripheral changes from plan-5 implementation. Source: `.lore/work/notes/commission-runner-service.md`.

## Files Processed

Production code:
- `src/runner/cancel.rs`
- `src/runner/watch.rs`
- `src/runner/enqueue.rs`
- `src/runner/dispatch.rs`
- `src/runner/worker.rs`
- `src/runner/recovery.rs`
- `src/runner/hot_reload.rs`
- `src/runner/shutdown.rs`
- `src/runner/mod.rs`
- `src/log.rs`
- `src/main.rs`
- `src/backend/mod.rs`

Integration tests:
- `tests/golden_path.rs`
- `tests/multi_dir.rs`
- `tests/crash_recovery.rs`
- `tests/hot_reload.rs`
- `tests/per_intent_overrides.rs`
- `tests/integration_common/mod.rs`
- `tests/integration_common/fixtures.rs`
- `tests/integration_common/runner_harness.rs`
- `tests/integration_common/scripted_backend.rs`

## Cleanup Agents Run

- code-simplifier:code-simplifier (sharded across 3 parallel dispatches)

## Results

### Simplification

- Agent: code-simplifier:code-simplifier (shard 1: dispatch + watch + cancel)
  Changes:
  - `dispatch.rs`: extracted `elapsed_ms(started, ended)` (3 sites collapsed) and `delete_sidecar_or_warn(intent_id, dir_name, path, context)` (3 sites collapsed). Folded `synthesize_drain_failure`'s three arms into two via `append_err.or(close_err)` factoring with a local `internal` closure for repeated `BackendError::new` shape.
  - `panic_message`: parameter from `&Box<dyn Any+Send>` to `&(dyn Any+Send)` so the `clippy::borrowed_box` allow goes away; updated 4 call sites to `&*payload`.
  - `watch.rs` and `cancel.rs`: already tight, no extractions warranted.
- Agent: code-simplifier:code-simplifier (shard 2: worker + recovery + hot_reload)
  Changes:
  - `worker.rs`: extracted `log_failed_to_start` closure and a `LoopState::dispatch_ctx()` method so the `select!` arm reads as one line instead of a 12-line struct literal.
  - `recovery.rs`: extracted `recovery_common(row, intent_path, backend, hash) -> FrontmatterCommon` so the in-progress and orphan-pending sites share one shape.
  - `hot_reload.rs`: extracted `is_empty_diff(&ConfigDiff) -> bool` (`const fn`) for the no-op early return.
- Agent: code-simplifier:code-simplifier (shard 3: mod + enqueue + small files + tests)
  Changes:
  - Test fixture consolidation in `tests/integration_common/`: added shared `EchoBackend`, `LoopingDelayedBackend`, `shared_factory`, `register_factory` to `scripted_backend.rs`; extracted `render_config_toml` + `RenderedDir` to `fixtures.rs` so `ConfigBuilder::build` and the test-side `build_toml` route through one TOML shape.
  - `tests/multi_dir.rs` and `tests/hot_reload.rs`: dropped inline `Backend` impls and ad-hoc registry plumbing; now read as scenario scripts.
  - Drive-by: `src/runner/worker.rs` had a closure parameter `display: &dyn fmt::Display` shadowing `tracing::field::display` inside an `error!` macro. Renamed to `reason`.
  - `serve_with_shutdown`, `drain_all_workers`, `run_event_loop`, `shutdown.rs`, `log.rs`, `main.rs`, `backend/mod.rs`, `enqueue.rs`: explicitly preserved per the contract.

### Testing

- Command: `cargo fmt --all -- --check && cargo clippy --all-targets --all-features -- -D warnings && cargo test --all-features --locked`
  Result: Pass
  Detail: 410+ unit tests + 5 integration tests pass; 1 pre-existing `#[ignore]` (`hot_reload_adding_dir_processes_intent`, v2 30s-scan-interval enhancement). No behavior regressions across the three parallel cleanup agents.

### Review

- Agent: pr-review-toolkit:code-reviewer
  Result: Approved — no must-fix non-conformances
  Findings:
  - Behavior preservation verified across all three shards. `synthesize_drain_failure`'s phase classification is logged as a tracing field at the call site (not in the synthesized BackendError message), so the two-arm fold does not lose info. `delete_sidecar_or_warn` preserves per-site context strings. `recovery_common` genuinely matches both call sites; the empty-string hash on the orphan-pending path is intentional and documented.
  - Contract invariants intact: state.complete BEFORE finalize.rename, three-pass startup recovery order, hot-reload diff order, all `biased; tokio::select!` markers preserved.
  - Test fixture consolidation sound: per-dir `LoopingDelayedBackend` factories preserve the cross-dir parallelism timing model.
  - Public API stable: all extracted helpers are module-private.
  - Style/lints clean.
  - Nice-to-have notes (not blocking): the `display` rename in `worker.rs` is clarity-only, not a real-bug fix; "4 call sites" for `panic_message` is 1 prod + 3 test (minor bookkeeping nit).

## Failures

(empty if no failures)
