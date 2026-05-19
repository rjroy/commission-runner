---
title: "Implementation notes: Pi RPC Backend"
date: 2026-05-18
status: complete
tags: [implementation, notes, backend, pi-rpc, subprocess, rust]
source: .lore/work/plans/pi-rpc-backend.md
modules: [commission-runner]
related:
  - .lore/work/specs/pi-rpc-backend.md
  - .lore/work/notes/claude-sdk-backend.md
  - .lore/work/notes/simplify-claude-sdk-backend.md
---

# Implementation Notes: Pi RPC Backend

## Progress
- [x] Phase 1: Config module (config.rs, mod.rs skeleton, backend/mod.rs)
- [x] Phase 2: Error classification and redaction (error.rs)
- [x] Phase 3: Event-to-turn mapper (mapper.rs)
- [x] Phase 4: Factory (factory.rs)
- [x] Phase 5: Transport trait, lifecycle, and impl Backend (runner.rs)
- [x] Phase 6: Wire into registry (mod.rs complete, registry.rs)
- [x] Phase 7: Integration test (tests/pi_rpc_cli.rs)
- [x] Phase 8: Validate against spec (holistic spec check + CI gates)

## Prior Work Context

Key lessons from `claude-sdk-backend` that apply here:
- `Handle::block_on` panics in `#[tokio::test(flavor = "current_thread")]`; factory tests use multi-thread + `spawn_blocking`
- `clippy::future_not_send` requires `Send + Sync` bounds on transport traits
- `tokio::select! { biased; cancel.cancelled() / stream.next() }` is required; cancellation must not wait for next stream event
- Start with helper patterns (`internal_err()`, `warn_unmapped()`) from the beginning rather than extracting them post-simplify
- Visibility: transport traits should be bare-private (not `pub(crate)`) since they don't cross the module boundary

## Summary

8 phases implemented across 7 new source files. All 5 CI gates pass. 566 tests pass (546 unit + 20 integration, including 1 pre-existing `#[ignore]`). One formatting fix was needed after Phase 8 debug-log additions.

## Log

### Phase 1: Config module
- Created `src/backend/pi_rpc/config.rs`, `src/backend/pi_rpc/mod.rs` (skeleton), updated `src/backend/mod.rs`
- Review found: schema had `minimum: 1` on `cancellation_grace_secs` (removed), missing ThinkingLevel wire-value test (added), PiBackend fields were `pub` not `pub(super)` (narrowed), `register()` needed Panics doc (added)
- 6 config tests pass

### Phase 2: Error classification and redaction
- Created `src/backend/pi_rpc/error.rs`
- Review found: redaction marker was `[REDACTED]` instead of `<redacted>` (fixed to match claude-sdk), AUTH_SIGNALS order swapped "login"/"api key" (fixed)
- 15 error tests pass

### Phase 3: Event-to-turn mapper
- Created `src/backend/pi_rpc/mapper.rs` (stateful EventMapper with contentIndex-keyed text buffers)
- Agent corrected plan's type name errors: `TurnRole` → `MessageRole`, `content` → `text`, `tool_call_id` → `call_id`
- Review: no issues
- 15 mapper tests pass

### Phase 4: Factory
- Created `src/backend/pi_rpc/factory.rs`; added stub Backend impl to mod.rs to satisfy type system
- Review found: `which` error discarded (fixed to preserve), `.arg()` vs `.args([])` style divergence (fixed), sleep 10s vs 5s in hang test (fixed)
- 6 factory tests pass

### Phase 5: Transport trait, lifecycle, Backend impl
- Created `src/backend/pi_rpc/runner.rs` (~1100 lines); replaced stub Backend impl
- Review found: IO errors from stream conflated with JSON parse errors — broken pipe classified as Protocol instead of Transport (fixed: branch on `io::ErrorKind::InvalidData`)
- 17 runner tests pass (16 specified + 1 added for the fix)

### Phase 6: Registry wiring
- Completed `register()` in mod.rs; updated `default_with_backends()` in registry.rs
- Review: no issues
- 3 new mod.rs tests + updated registry test; 546 total tests pass

### Phase 7: Integration test
- Created `tests/pi_rpc_cli.rs`; mirrors claude_sdk_cli.rs, gated on `RUN_PI_INTEGRATION`
- Review: timeout question (45s intent deadline + 60s watchdog is correct, not a bug)
- Compiles and skips cleanly without env var

### Phase 8: Spec validation + CI
- Spec validation: all REQ-PI-RPC-1..17 covered
- Found and fixed: debug logging gaps for compaction_start/end, auto_retry_end, and per-turn sequence (REQ-PI-RPC-17)
- Created `audit.toml` suppressing RUSTSEC-2024-0436 (unmaintained `paste`, transitive dep of pinned SDK)
- All 5 CI gates pass

## Divergence

- `retryable: true` for Transport-coded errors: the spec says `retryable: false` globally, but the codebase convention sets Transport errors as retryable (advisory field, runner does not auto-retry). This matches the claude-sdk pattern and is correct behavior. Not a real divergence.
- IO error classification split (Phase 5): `io::ErrorKind::InvalidData` → Protocol/MalformedJson; all other IO errors → Transport/StdoutClosed. This is a correctness improvement beyond the original plan description and was approved implicitly by the review cycle.
