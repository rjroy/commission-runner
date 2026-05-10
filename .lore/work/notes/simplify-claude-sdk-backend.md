---
title: "Simplification notes: claude-sdk-backend"
date: 2026-05-10
status: complete
tags: [simplify, cleanup, code-quality, backend, claude-sdk]
modules: [commission-runner]
---

# Simplification Notes: claude-sdk-backend

Simplifying the new `src/backend/claude_sdk/` module produced by plan 6. Source: `.lore/work/notes/claude-sdk-backend.md`.

## Files Processed

Production code:
- `src/backend/claude_sdk/mod.rs`
- `src/backend/claude_sdk/config.rs`
- `src/backend/claude_sdk/factory.rs`
- `src/backend/claude_sdk/runner.rs`
- `src/backend/claude_sdk/mapper.rs`
- `src/backend/claude_sdk/error.rs`

Integration test:
- `tests/claude_sdk_cli.rs`

(Excluded: `Cargo.toml` and `src/backend/registry.rs` — only minimal hookup edits there, not candidates for simplification.)

## Cleanup Agents Run

- code-simplifier:code-simplifier

## Results

### Simplification

- Agent: code-simplifier:code-simplifier
  Changes: Extracted `internal_err()` helper in factory.rs (~50 lines collapsed); `log_classified_error()` helper in runner.rs (4 call sites); `warn_unmapped()` helper in mapper.rs (5 call sites); `cfg_with_workspace`/`grace_cfg` test defaults builders; folded redundant `system_prompt` override tests into one closure-driven check; dropped stale `_start: Instant` parameter on `cancel_path`; trimmed phase-language documentation that referenced "this phase / next phase / phase 4". 504 passing tests preserved.

### Testing

- Command: `cargo fmt --all -- --check` + `cargo clippy --all-targets --all-features -- -D warnings` + `cargo build --all-features --locked` + `cargo test --all-features --locked`
  Result: Pass
  Notes: 504 tests pass, 1 pre-existing `#[ignore]` (`hot_reload_adding_dir_processes_intent`) unchanged. No test count change vs. pre-simplify.

### Review

- Agent: pr-review-toolkit:code-reviewer
  Result: 3 minor findings, all addressed
  Findings (and fixes):
    - `log_classified_error` doc said "Three lifecycle sites" but enumerated four → reworded to "Every lifecycle classification site (connect failure, query failure, mid-stream error, sink-closed)…"
    - `cancel_path` doc said "REQ-CLAUDE-14 steps 2-4 minus close-sink" but only does step 2 → reworded to "REQ-CLAUDE-14 step 2 only; steps 3-4 are handled by the caller's shared cleanup tail."
    - `ClaudeRunner` trait and `RealClaudeRunner` struct were `pub(crate)` despite being module-private in practice → dropped to bare-private visibility.
  Behavior preservation: confirmed (REQ-CLAUDE-10 lifecycle order, REQ-CLAUDE-12 cardinal block-order, REQ-CLAUDE-14 cancel path, REQ-CLAUDE-16 redaction, mcp_servers run-time rejection, auth-signal-first override, forensic disconnect logging — all unchanged).

## Failures

(populated only if test or review failures occur)
