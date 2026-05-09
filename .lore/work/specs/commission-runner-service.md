---
title: Commission Runner Service
date: 2026-05-08
status: approved
tags: [service, file-watcher, agent-runner, rust, daemon]
modules: [commission-runner]
req-prefix: RUNNER
---

# Spec: Commission Runner Service

## Overview

A long-running Rust service that watches one or more configured intent directories. When a new intent file appears in a watched directory, the service routes it to a configured backend agent for processing and writes a response file referencing the original intent. Multiple intent directories can be monitored concurrently, each with independent configuration and independent processing pipelines.

The service is the substrate. Concrete agent backends (Claude Agent SDK, CLI subprocesses, HTTP, etc.) are pluggable via a backend trait and specified per intent directory.

## Entry Points

- Operator launches the service binary pointing at a global config file.
- Operator drops a new intent file into a watched intent directory.
- Operator edits the global config file (hot-reload triggers re-evaluation of the watched dir set).
- On startup, the service scans every watched directory for unprocessed intents (state DB authoritative) and enqueues them.

## Requirements

### Service lifecycle

- REQ-RUNNER-1: The service runs as a foreground process that watches configured directories until terminated by signal (SIGINT/SIGTERM) and shuts down each per-directory worker cleanly, finishing any in-flight intent before exit.
- REQ-RUNNER-2: On startup, the service loads the global config file from a CLI-provided path. If the config is missing or invalid, the service exits with a non-zero status and a clear error message.
- REQ-RUNNER-3: The service watches the global config file for changes and hot-reloads on modification. New intent dirs are picked up; removed intent dirs have their workers drained (current intent finishes) and stopped; modified per-dir settings are applied to subsequent intents only. If a reload fails (file unreadable, parse error, validation error), the service logs the error, retains the last valid config, and continues running unchanged. A subsequent successful change re-triggers reload.

### Configuration

- REQ-RUNNER-4: A global config file declares zero or more intent directories. Each entry specifies: a unique name, intent dir path, response dir path, backend selector (which trait implementation), and backend-specific settings. The state DB path is a service-wide global, not a per-dir field (see global-config-schema spec REQ-CONFIG-12).
- REQ-RUNNER-5: Individual intent files MAY override a defined subset of config fields (e.g., backend-specific parameters such as model, system prompt, tool list) via their frontmatter. Fields not in the override-allowed set are ignored with a warning. The override-allowed set is defined per backend.
- REQ-RUNNER-6: A configuration error in one intent directory MUST NOT prevent other intent directories from operating. Failed dirs are reported and skipped; the rest run normally.

### Intent file detection

- REQ-RUNNER-7: The service detects new intent files in each watched directory using filesystem notifications and processes them in arrival order within that directory. Only files with a `.md` extension whose basename does not start with `.` are considered intent files; all other directory entries (dotfiles, non-.md files, subdirectories) are silently ignored at the event level and never produce state DB rows.
- REQ-RUNNER-8: An intent file is a markdown file (`.md` extension) that begins with a YAML frontmatter block delimited by `---` lines. The delimiters are required; the block between them MAY be empty (no fields). When fields are present, they are interpreted per the per-backend override-allowed set (REQ-RUNNER-5). The body following the closing delimiter is the prompt or instruction payload. Files that are missing the opening delimiter, are missing the closing delimiter, or contain unparseable YAML between them are recorded as `malformed` in the state DB and not processed.
- REQ-RUNNER-9: Intent files are not modified, moved, or deleted by the service. The intent directory is read-only from the service's perspective.

### State tracking

- REQ-RUNNER-10: The service maintains a state record for each intent identifying its lifecycle stage: `pending`, `in_progress`, `succeeded`, `failed`, `malformed`. State persists across restarts.
- REQ-RUNNER-11: On startup or directory rescan, the service skips any intent whose state record indicates a terminal status (`succeeded`, `failed`, `malformed`). Operator clears or deletes the state entry to trigger reprocessing.
- REQ-RUNNER-11a: On startup, any state record left in `in_progress` (from a prior crash or unclean shutdown) is transitioned to `failed` with an error noting that the prior run did not complete. The corresponding response file (if any partial was written) is overwritten with a failure response. Operator-driven retry is the recovery path, consistent with REQ-RUNNER-22 and REQ-RUNNER-23.
- REQ-RUNNER-12b: When the worker dequeues a `pending` record and is about to transition it to `in_progress`, it first looks up the intent's natural key `(dir_name, filename)` from the intents table by `intent_id` and verifies the intent file exists at `{dir_path}/{filename}` (where `dir_path` is the configured intent dir for `dir_name`). If the file is absent (deleted between detection and dispatch), the worker transitions the record directly to `failed` with `error_code: internal` and `error_message: "intent file no longer present"`, writes a corresponding failure response file per REQ-RUNNER-18, and continues with the next intent. The startup recovery sweep (REQ-RUNNER-11a) and any periodic dir scan apply the same check to all `pending` rows so an orphaned `pending` record cannot persist indefinitely.
- REQ-RUNNER-12: An intent's id is a scalar `intent_id`, a generated integer allocated by the state DB when the runner first observes an intent file. The natural key behind `intent_id` is the pair `(dir_name, filename)`: `dir_name` is the unique name of the intent directory from global config (REQ-RUNNER-4); `filename` is the basename of the `.md` file within that directory. The natural key is recorded in the state DB at the moment `intent_id` is generated and is unique across the DB (state-db-choice spec REQ-STATE-5). Cross-directory filename reuse is permitted; it produces a distinct natural key and therefore a distinct `intent_id`. State records and any other DB rows that pertain to a specific intent reference it by `intent_id`; the natural key is looked up via the intents table only when the runner needs the actual filesystem path. The content hash of the intent file is recorded as an audit field alongside the state record (so the response can identify which version of the intent body produced the output) but is not part of identity. Editing a pending intent's body keeps the same `intent_id` (same natural key); renaming the file changes the natural key, which causes the next observation to allocate a new `intent_id` and therefore a new state record, leaving the prior `intent_id` orphaned.

### Backend dispatch

- REQ-RUNNER-13: Backends implement a trait with a single async entry point that accepts an intent (frontmatter + body + resolved config) and returns a structured agent run record (sequence of turns + final result + status). The trait contract and registry are defined in the backend-trait spec.
- REQ-RUNNER-14: At least one backend implementation is required for the service to be useful, but the trait and dispatch mechanism are independent of any specific implementation. Concrete backends are specified separately; the first such backend is defined in the claude-sdk-backend spec.
- REQ-RUNNER-15: A backend invocation that panics or returns an error MUST be caught and converted to a `failed` state with the error captured in the response file. The service MUST continue processing subsequent intents.

### Response output

- REQ-RUNNER-16: For each processed intent, the service writes a single response file to that directory's configured response dir. The response filename derives from the intent stem with a `.response.md` (or analogous) suffix so the correlation is obvious from the filename alone.
- REQ-RUNNER-17: A response file contains: frontmatter referencing the intent's `intent_id` (scalar, per REQ-RUNNER-12), descriptive snapshots of `dir_name` and `filename` at processing time, path, content hash, timestamps, backend, final status, and duration; followed by a structured log of agent turns (each turn timestamped with role and content); followed by the final result block. The exact frontmatter fields and turn-log schema are defined in the response-format spec.
- REQ-RUNNER-18: A response is also written for `failed` and `malformed` outcomes, with status set accordingly and the body containing the error context (and any partial agent log captured before failure). Exception: the pre-existing response collision verdict (response-format spec REQ-RESPONSE-3) preserves the prior response file and writes nothing new; the state DB carries the alarm.

### Concurrency

- REQ-RUNNER-19: Each watched intent directory has its own worker that processes intents serially (one at a time) in arrival order within that directory.
- REQ-RUNNER-20: All directory workers run concurrently with no inter-directory coordination. The service does not impose a global concurrency cap; per-directory parallelism is one.
- REQ-RUNNER-21: Concurrent writes to the shared state DB MUST be safe. The state DB is the single source of truth for "has this been processed" decisions across workers.

### Failure handling

- REQ-RUNNER-22: A failure during backend execution marks the intent `failed` in the state DB and writes a failure response. No automatic retry is performed.
- REQ-RUNNER-23: Operator-driven retry: deleting (or clearing) a state entry causes the next scan/event cycle to reprocess that intent. The prior response file is overwritten.
- REQ-RUNNER-24: Failures of the service itself (config reload error, state DB unavailable) are logged at error level. The service exits only when continued operation is impossible (e.g., state DB unrecoverable); transient errors back off and continue.

### Observability

- REQ-RUNNER-25: The service emits structured logs for: startup, config (re)load, dir start/stop, intent enqueue, intent start, intent complete (status + duration), and errors. Log format and level are configurable via the global config.

## Exit Points

| Exit | Triggers When | Target |
|------|---------------|--------|
| Successful response written | Backend returns a result for an intent | Response file in the intent's response dir |
| Failed response written | Backend errors or panics | Response file in the intent's response dir, status=failed |
| Malformed intent recorded | Intent file lacks valid frontmatter | State DB entry; response file with status=malformed |
| Backend invocation | Service dispatches an intent for processing | Backend trait entry point (see backend-trait spec) |
| Clean shutdown | Service receives SIGINT/SIGTERM | Process exits 0 after draining workers |

## Success Criteria

- [ ] Service starts from a valid global config and idles when no intents are present.
- [ ] Dropping a well-formed intent file into a watched dir produces a correlated response file in that dir's response dir, observed before a bounded test timeout (using the deterministic fake backend defined in AI Validation).
- [ ] Multiple intent dirs configured with different backends each process intents independently and in parallel.
- [ ] Two intent files dropped into the same dir back-to-back are processed in arrival order, one at a time.
- [ ] Restarting the service mid-run does not re-process intents whose state is terminal. Any intent left in `in_progress` is transitioned to `failed` on startup with a "did not complete" error and a corresponding failure response file (per REQ-RUNNER-11a).
- [ ] A backend that errors produces a `failed` response file and does not block subsequent intents.
- [ ] A malformed intent (missing either delimiter, or unparseable YAML between them) is recorded as malformed and does not crash the worker.
- [ ] An intent file deleted after detection but before dispatch causes the corresponding `pending` record to transition to `failed` with the "intent file no longer present" message, both at runtime (next dispatch attempt or scan) and at startup (recovery sweep covers all `pending` rows).
- [ ] Editing the global config to add a new dir results in the new dir being watched without restart; removing a dir drains its worker cleanly.
- [ ] Per-intent frontmatter overrides for allowed fields take effect for that intent only.
- [ ] State DB survives a service crash; on restart, no work is lost or duplicated.

## AI Validation

**Defaults** (apply unless overridden):
- Unit tests with mocked time, filesystem events, and backend trait (no real LLM calls).
- 90%+ coverage on new code.
- Code review by fresh-context sub-agent.

**Custom**:
- Integration tests use a deterministic fake backend (implements the trait, returns scripted turns) and a temp-dir scratch state DB. Each test must clean up its temp dirs and DB even on failure.
- A multi-dir concurrency test asserts ordering within a dir and parallelism across dirs.
- A crash-recovery test interrupts the service mid-intent (worker holds an `in_progress` record) and asserts that on restart the record is transitioned to `failed` with a "did not complete" marker and a failure response file is written.
- Hot-reload test: edit a temp config file at runtime and assert dir set converges within a bounded window.

## Constraints

- Rust. Async runtime (tokio assumed) since backends will likely be I/O-bound.
- The service is single-process, single-host. No distributed coordination.
- The state DB technology and schema are defined in the state-db-choice spec; it must support concurrent writes across worker tasks.
- File watching uses an OS-native notification crate; service must also tolerate notification loss with periodic directory scans.
- The natural key behind `intent_id` (REQ-RUNNER-12) is byte-exact and case-sensitive on `(dir_name, filename)`. Operators on case-insensitive or Unicode-normalizing filesystems (e.g., macOS APFS defaults: case-insensitive, NFD normalization on disk) must ensure their intent file basenames remain unique under the filesystem's equivalence rules. The service does not normalize the natural key before storing it; deploying on a filesystem with weaker uniqueness than byte-exact may produce surprising natural-key collisions or misses (the same `intent_id` row could be returned for two filenames the filesystem considers equivalent).
- This spec defines the runner. The backend trait, the first concrete backend (Claude SDK), the global config schema, the response file schema, and the state DB schema are specified separately (see Context for the full list).

## Context

This spec is the entry-point document for the project. The five stubs it originally spawned have all been resolved by sibling specs:

- `backend-trait.md` (req-prefix BACKEND) — async trait, registry, and agent-run record type. Resolves the backend-trait stub at REQ-RUNNER-13 and the Exit Points "Backend invocation" row.
- `claude-sdk-backend.md` (req-prefix CLAUDE) — first concrete backend, its config block, override-allowed fields, and Claude Agent SDK event mapping. Resolves the claude-sdk-backend stub at REQ-RUNNER-14.
- `response-format.md` (req-prefix RESPONSE) — frontmatter fields, turn-log schema, and the pre-existing-response collision verdict referenced by REQ-RUNNER-18. Resolves the response-format stub at REQ-RUNNER-17.
- `state-db-choice.md` (req-prefix STATE) — state DB technology, schema, and the natural-key uniqueness guarantee referenced by REQ-RUNNER-12. Resolves the state-db-choice stub in Constraints.
- `global-config-schema.md` (req-prefix CONFIG) — full schema for the global config file, including the service-wide state DB path referenced by REQ-RUNNER-4. Resolves the global-config-schema stub at REQ-RUNNER-4.

No new stubs were introduced by the resolving specs; all cross-references between siblings stay within the five names above.
