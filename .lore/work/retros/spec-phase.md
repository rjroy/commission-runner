---
title: Spec phase wrap-up — commission-runner
date: 2026-05-08
status: open
tags: [handoff, specs, planning-input, commission-runner]
modules: [commission-runner]
related: [.lore/work/specs/commission-runner-service.md, .lore/work/specs/backend-trait.md, .lore/work/specs/global-config-schema.md, .lore/work/specs/response-format.md, .lore/work/specs/state-db-choice.md, .lore/work/specs/claude-sdk-backend.md]
---

# Spec Phase Wrap-Up

Pick this up next session and go straight to `/lore-development:prep-plan`.

## Where things stand

Six contract specs live in `.lore/work/specs/`. All passed a fresh-eyes spec-reviewer pass; reviewer findings were folded back in. Stub graph is closed (no open `[STUB:]` references between specs). Committed at `50c45dd` on `master`. No code yet.

Read order if you want a refresher: `commission-runner-service.md` first (entry point), then `backend-trait.md`, `global-config-schema.md`, `response-format.md`, `state-db-choice.md`, `claude-sdk-backend.md`.

## Decisions already locked in (do not re-litigate in the plan)

- **Language and runtime**: Rust + tokio. Async throughout.
- **State DB**: SQLite via `rusqlite`, WAL mode, single shared file. Compound key `(dir_name, intent_id)`. Embedded forward migrations, auto-applied on startup, refuse downgrades.
- **Config**: TOML, `schema_version: 1` required, strict (`deny_unknown_fields` at every level), `${ENV_VAR}` interpolation in string fields, universal redaction of interpolated values in all logs, hot-reload on file change.
- **Backend trait**: object-safe, async, sink-based incremental turn streaming with backpressure, closed turn-kind set (`Message` / `ToolCall` / `ToolResult`), `CancellationToken` cancellation, runtime registry (selectors are kebab-case strings), one instance per intent dir, JSON Schema declared per backend.
- **Response format**: markdown + YAML frontmatter + `## Summary` + `## Turn Log` JSONL fenced block. Live sidecar `<stem>.response.partial.jsonl`; finalize via temp file + atomic rename + sidecar delete. SHA-256 hex for `intent_content_hash`. `format_version: 1`.
- **Concurrency**: per-dir worker, serial within dir, parallel across dirs, no global cap. Workers don't start until startup recovery sweep completes.
- **Crash recovery**: any `in_progress` row at startup transitions to `failed` with a "did not complete" marker; partial sidecar is materialized into a failure response, then deleted. No auto-resume.
- **Failure policy**: no auto-retry. Operator clears state to retry; that signals overwrite-permission.
- **First backend**: `claude-sdk-backend` on the community `claude-agent-sdk-rs` crate, which subprocesses the `claude` CLI. Selector `claude-sdk`. Per-run `ClaudeClient`. Auth lives entirely in the CLI's own state; the runner does not touch API keys.

## External dependencies the plan must account for

- `claude-agent-sdk-rs` Rust crate (community). Pin a version.
- `claude` CLI installed and authenticated on dev machines and any host running the service. Document the auth path; do NOT add API-key plumbing to this codebase.
- The plan should pick concrete crates for: file-system watching, CLI parsing, TOML parsing with span info, SHA-256, JSON Schema validation, structured logging, env interpolation, async test harness. None of these are spec-locked.

## Natural implementation phasing

The specs' dependency graph implies an ordering. This is a starting point, not gospel — challenge it during prep-plan:

1. Project skeleton: `Cargo.toml`, error type, logging substrate, CI scaffold.
2. State DB: schema v1, migration runner, CRUD on `(dir_name, intent_id)`, in-process tests.
3. Config loader: TOML parse, strict validation, env interpolation with redaction provenance, JSON Schema validation hookpoints.
4. Backend trait + registry + a `FakeBackend` test fixture (scriptable).
5. Response writer + sidecar manager + recovery sweep. Round-trip and torn-line tests.
6. Dir worker + file watcher + dispatch loop. Hot-reload of dir set.
7. Operator state CLI subcommands.
8. `claude-sdk-backend` on top of the trait. Real-CLI integration test gated behind a feature flag.
9. End-to-end soak: drop intents, kill mid-run, edit config, retry via CLI.

Each phase yields an end-to-end test deliverable. The `FakeBackend` in phase 4 lets phases 5–7 be exercised without ever touching `claude`.

## Open decisions to settle in the plan (deliberately deferred from specs)

- Crate selection for the items listed above.
- Module/crate layout (single binary crate vs library + binary split).
- Error type strategy (anyhow at the binary boundary, thiserror in libraries — likely, but state it).
- Whether to ship a single `commission-runner` binary or split `commission-runner` (service) and `commission-runnerctl` (operator subcommands). Specs allow either; the state-db-choice spec describes them as `commission-runner state ...` subcommands which favors single-binary.
- File watcher fallback strategy (interval rescan cadence; debounce window for editor-save storms).
- JSON Schema crate vs hand-rolled validation.
- Test layout: where the `FakeBackend` and `FakeClaudeTransport` fixtures live.

## Cross-spec adjustments already applied

- Parent `commission-runner-service` REQ-RUNNER-4: state DB is service-wide (no per-dir override).
- Parent `commission-runner-service` REQ-RUNNER-12a: duplicate-id is per-dir, not global.

If the plan surfaces other inconsistencies, treat that as an excuse to amend the spec, not work around it.

## Suggested first move next session

```
/lore-development:prep-plan
```

Pointed at the spec set in `.lore/work/specs/`. Per the user's `lessons-learned`, include a delegation guide in the plan (which reviewer at which step) up front rather than bolting it on. Also worth deciding the per-phase test verification gate before the plan goes long.

The spec set is closed. The plan can be opinionated.
