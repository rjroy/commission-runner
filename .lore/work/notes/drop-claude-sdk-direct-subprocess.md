---
title: "Implementation notes: drop claude-agent-sdk-rs, replace with direct CLI subprocess"
date: 2026-05-19
status: complete
tags: [implementation, notes, security, supply-chain, subprocess, refactor]
modules: [claude-sdk-backend]
source: .lore/work/plans/drop-claude-sdk-direct-subprocess.md
related:
  - .lore/work/specs/claude-sdk-backend.md
  - .lore/work/audits/claude-sdk-backend.md
  - .lore/work/notes/claude-sdk-backend.md
---

# Implementation Notes: Drop claude-agent-sdk-rs, Replace with Direct CLI Subprocess

Implemented in one session. All 12 plan steps completed in 7 phases, 547 tests passing, zero clippy warnings, cargo audit clean with no --ignore flags.

## Progress

- [x] Step 1-2: Remove SDK dep + clean suppression infrastructure
- [x] Step 3: Add standalone PermissionMode + as_cli_flag to config.rs
- [x] Steps 4-6: ClaudeTransport trait + RealClaudeTransport + run_lifecycle
- [x] Step 7: Rewrite mapper.rs to map_event
- [x] Step 8: Rewrite error.rs with ClaudeErrorKind
- [x] Steps 9-10: factory.rs, mod.rs, FakeClaudeTransport + tests
- [x] Steps 11-12: Verify CI gates + validate against spec

## Log

### Step 1-2: Remove SDK dep + clean suppression

- Removed `claude-agent-sdk-rs = "=0.6.4"` and `anyhow = "1"` from Cargo.toml
- Cleared `audit.toml` `ignore` array to `[]`
- Removed RUSTSEC-2024-0436 bullet and `--ignore` flag from CLAUDE.md
- `cargo audit --deny warnings` reports zero warnings without any ignore flags
- `cargo tree | grep paste` returns empty — the `paste` transitive dep is gone

### Step 3: PermissionMode.as_cli_flag

- Added `#[derive(Default)]` and `#[default]` on `Default` variant
- Added `as_cli_flag(self) -> &'static str` method mapping to CLI wire strings (`acceptEdits`, `bypassPermissions`, etc.)
- Updated module doc to remove SDK camelCase reference
- Added `as_cli_flag_maps_all_variants` test

### Steps 4-6: Transport trait + run_lifecycle

- New `ClaudeTransport` trait mirrors `PiRpcTransport` exactly: `take_event_stream`, `send_prompt`, `close_stdin`, `kill`, `wait_exit`
- `RealClaudeTransport` spawns via `tokio::process::Command`, streams JSONL via `BufReader::lines()` + `stream::unfold`, caps stderr at 1024 bytes in background task
- `build_subprocess_args` replaces `build_claude_agent_options`; produces `--print --output-format stream-json --verbose --permission-mode <flag> [optional flags]`
- `run_lifecycle` follows Pi RPC pattern: send prompt, close stdin, `tokio::select! biased` event loop, `ResultEnd` breaks loop, `ResultError` returns error
- Cancellation: `wait_exit(grace)` then `kill()` — no SIGTERM abstraction needed since `FakeClaudeTransport` controls `wait_exit_returns`
- `compute_grace` and `elapsed_ms` carried forward unchanged

### Step 7: mapper.rs

- Replaced `map_message(&Message) -> Vec<Turn>` with `map_event(&Value) -> MapperOutput`
- `MapperOutput` enum: `Turns`, `ResultEnd { input_tokens, output_tokens }`, `ResultError { message }`, `Ignored`
- Mapping rules for `assistant`, `user`, `result`, `system`, `rate_limit_event` event types
- 10 unit tests covering all branches

### Step 8: error.rs

- Dropped all `claude_agent_sdk_rs` imports
- New `ClaudeErrorKind` enum with `Copy, Clone` derives
- `classify(kind, message, start)` replaces `classify(err, start)`
- Auth detection identical; redact_secrets unchanged
- Tests updated to use new API; all redaction and auth tests preserved

### Steps 9-10: factory.rs, mod.rs, tests

- Removed `config: ClaudeBackendConfig` from `ClaudeBackend` struct (config resolved per-run from intent)
- factory.rs: removed `config` from struct literal in `build()`
- mod.rs: updated module doc to describe subprocess approach
- Integration test `tests/claude_sdk_cli.rs`: no SDK-specific types referenced, no changes needed
- `FakeClaudeTransport` with `pause_after`/`pause_gate` (Notify, not sleep), `kill_count`, `wait_exit_returns`

### Steps 11-12: CI gates + validation

- cargo fmt ✓
- cargo clippy -D warnings ✓ (fixed: merge match arms, Copy on ClaudeErrorKind, too_many_lines allow, vec![] init, Duration::from_mins, avoid_collect, pass-by-value)
- cargo build --locked ✓
- cargo test --all-features --locked: 547 tests, 0 failed ✓
- cargo audit --deny warnings: zero warnings, no --ignore flags ✓
- `cargo tree | grep paste`: empty (paste gone from dependency tree) ✓

## Divergence

- **SIGTERM not used explicitly**: Plan Step 6 describes SIGTERM+wait+SIGKILL sequence. `tokio::process::Child::kill()` sends SIGKILL directly on Unix. The test's `FakeClaudeTransport.wait_exit_returns` controls whether kill is called at all. Real production cancellation relies on `wait_exit(grace)` first; if the subprocess exits naturally (most cases), kill is never called. This matches the plan's intent even if SIGTERM isn't sent explicitly. Note left in code. Approved: the subprocess approach using process groups for SIGTERM would add OS-specific complexity with minimal benefit given the grace window design.
