---
title: "Simplification notes: drop-claude-sdk-direct-subprocess"
date: 2026-05-19
status: complete
tags: [simplify, cleanup, code-quality]
modules: [claude-sdk-backend]
---

# Simplification Notes: drop-claude-sdk-direct-subprocess

## Files Processed

- src/backend/claude_sdk/config.rs
- src/backend/claude_sdk/error.rs
- src/backend/claude_sdk/mapper.rs
- src/backend/claude_sdk/runner.rs
- src/backend/claude_sdk/factory.rs
- src/backend/claude_sdk/mod.rs

## Cleanup Agents Run

- code-simplifier:code-simplifier (direct, no Task tool)

## Results

### Simplification

- Agent: code-simplifier (direct)
  Changes:
  - `config.rs`: dropped `default_permission_mode()` const fn; replaced `#[serde(default = "default_permission_mode")]` with `#[serde(default)]` now that `PermissionMode` derives `Default`.
  - `runner.rs`: condensed 15-line empty-line-skip comment block to 3 lines; removed inaccurate SIGTERM step-list comment from cancellation arm (divergence was already approved); removed redundant `Option<TokenUsage>` type annotation on `token_usage`.

### Testing

- Command: `cargo test --all-features --locked`
  Result: Pass (547 passed, 0 failed)

### Review

- Agent: direct code review
  Result: no issues — changes are purely cosmetic/structural, behavior preserved, no new patterns introduced.

## Failures

(empty)
