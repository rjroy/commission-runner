---
title: Response File Format
date: 2026-05-08
status: approved
tags: [format, response, jsonl, markdown, crash-safety, schema]
modules: [commission-runner]
related: [.lore/work/specs/commission-runner-service.md, .lore/work/specs/backend-trait.md]
req-prefix: RESPONSE
---

# Spec: Response File Format

## Overview

The response file is the canonical artifact the commission-runner produces for every processed intent. It carries the metadata needed to correlate back to the original intent, the structured log of agent turns produced by the backend, and a final summary derived from the run. The format is a single markdown file per intent with YAML frontmatter and a JSONL turn log embedded in a fenced code block. During a run, turns are streamed to a separate sidecar log; the final response file is materialized atomically once the run terminates.

This spec defines the response file's shape, the sidecar log's shape, the lifecycle relationship between the two, and the recovery semantics when the runner crashes mid-run.

## Entry Points

- For every processed intent (success, failure, or malformed), the runner writes exactly one final response file under that dir's configured `response_dir` (parent spec REQ-RUNNER-16).
- During a backend run, turns flow through the trait sink (backend-trait spec REQ-BACKEND-4) and the runner appends them to the sidecar log.
- On crash recovery, the runner finds orphan sidecar logs and uses them to materialize failure response files for intents transitioned to `failed` per parent spec REQ-RUNNER-11a.

## Requirements

### File layout in the response directory

- REQ-RESPONSE-1: For an intent file `<stem>.md`, the runner produces:
  - A live sidecar log at `<stem>.response.partial.jsonl` while the run is in progress.
  - A final response file at `<stem>.response.md` once the run terminates.
- REQ-RESPONSE-2: After a successful or backend-reported-failure finalize, the sidecar is deleted. The final response file is the only durable artifact in the steady state.
- REQ-RESPONSE-3: First-processing protection: when the runner is about to dispatch an intent and the state DB record for that intent id is not in a terminal state (i.e., the record is `pending` or `in_progress`, or no prior terminal completion is on file), and a `<stem>.response.md` already exists in the response dir, the runner does NOT overwrite it. The intent is marked `failed` in the state DB with `error_code: internal` and `error_message` describing the pre-existing response collision (e.g., "response file already exists at <path> with no terminal state record on file; refusing to overwrite"). The pre-existing response file is preserved as-is; no new response file is written for this verdict (an explicit exception to parent spec REQ-RUNNER-18, which otherwise requires a response file for `failed` outcomes). The state DB record is the sole alarm. Operator resolves by removing the stray file or clearing the state record; either action causes the next scan to re-dispatch the intent normally.
- REQ-RESPONSE-3a: Operator-driven retry overwrite: when the state DB shows a prior terminal record for this intent id and the operator clears or marks it for retry (parent spec REQ-RUNNER-23), the runner DOES overwrite the prior `<stem>.response.md` atomically as part of the normal finalize flow (REQ-RESPONSE-19). The signal for "overwrite is permitted" is the state DB record being in retry/cleared state at dispatch time, not a callsite flag.

### Final response file format

- REQ-RESPONSE-4: The final response file is UTF-8 markdown beginning with a YAML frontmatter block delimited by `---` lines. The frontmatter contains the fields specified in REQ-RESPONSE-6; no other top-level frontmatter fields are permitted in `format_version: 1`.
- REQ-RESPONSE-5: After the frontmatter, the body has exactly two sections in this order:
  1. A `## Summary` section: human-readable summary derived from the run (status, last assistant text if any, key metadata).
  2. A `## Turn Log` section: a single fenced code block with `jsonl` info string containing the turn log (one JSON object per line). Empty body permitted (zero turns) but the section header and fenced block MUST still be present (the block is empty between the fences).
- REQ-RESPONSE-6: Required frontmatter fields:
  - `format_version` (integer, current value: `1`)
  - `intent_id` (integer, the canonical scalar identifier of the intent per parent spec REQ-RUNNER-12; assigned by the state DB at first observation. This is the only identity-bearing field; the `dir_name`, `filename`, and `intent_path` fields below are descriptive snapshots of the natural key at processing time.)
  - `dir_name` (string, the per-dir `name` from the global config; descriptive snapshot)
  - `filename` (string, the basename of the `.md` intent file within its intent dir at processing time; descriptive snapshot)
  - `intent_path` (string, path to the intent file relative to the runner's view at processing time; descriptive snapshot)
  - `intent_content_hash` (string, hash of the intent file body at the moment processing started; algorithm pinned in REQ-RESPONSE-12)
  - `backend` (string, registry selector that processed this intent)
  - `started_at` (RFC 3339 timestamp, runner clock at run start)
  - `ended_at` (RFC 3339 timestamp, runner clock at run end)
  - `status` (string, one of `succeeded` | `failed` | `malformed`)
  - `turn_count` (integer, number of turns recorded in the turn log)
- REQ-RESPONSE-7: Conditional frontmatter fields:
  - `duration_ms` (integer, backend-sourced; present when `status: succeeded` (from `RunSummary.duration_ms` per backend-trait spec REQ-BACKEND-8) or `status: failed` (from `BackendError.duration_ms` per REQ-BACKEND-9); absent when `status: malformed` (no backend run); also absent for failure responses materialized by the startup recovery path (REQ-RESPONSE-21), where no live `BackendError` exists)
  - `error_code` (string, present when `status: failed`; one of the BackendError codes per backend-trait spec REQ-BACKEND-9)
  - `error_message` (string, present when `status: failed` or `status: malformed`; human-readable description, redacted if it would leak a secret per global-config-schema spec REQ-CONFIG-19)
  - `token_usage` (table with `input`, `output`, `total` integers, present when `status: succeeded` and the backend reported them; absent when not reported. Reported zero is distinct from not reported: an absent key means the backend did not measure; a present key with zero values means the backend measured and reported zero)
  - `last_assistant_text` (string, present when `status: succeeded` and the turn log contains at least one assistant Message turn; runner-derived from the last such turn per backend-trait spec REQ-BACKEND-8; absent otherwise)
- REQ-RESPONSE-8: This requirement governs runner-emitted content only: the frontmatter (REQ-RESPONSE-6/7) and the Summary section (REQ-RESPONSE-13). No field in either section may carry a value that originated from `${ENV_VAR}` interpolation; such values are replaced with the redaction marker per global-config-schema spec REQ-CONFIG-19. The turn log section is out of scope for this requirement: turns are recorded verbatim from backends (REQ-RESPONSE-9), and not echoing secrets in turn content is the backend's responsibility (see Constraints).

### Turn log format (JSONL inside the response and in the sidecar)

- REQ-RESPONSE-9: The turn log is a sequence of JSON objects, one per line, in arrival order. Each object has a `kind` discriminator and the kind-specific fields below. The closed turn-kind set is fixed by backend-trait spec REQ-BACKEND-6; this spec defines the on-disk shape:
  - `Message`: `{ "kind": "message", "seq": <int>, "ts": "<rfc3339>", "role": "assistant" | "user" | "system", "text": "<string>" }`
  - `ToolCall`: `{ "kind": "tool_call", "seq": <int>, "ts": "<rfc3339>", "id": "<string>", "name": "<string>", "arguments": <json value> }`
  - `ToolResult`: `{ "kind": "tool_result", "seq": <int>, "ts": "<rfc3339>", "call_id": "<string>", "result": <json value>, "is_error": <bool> }`
- REQ-RESPONSE-10: The `seq` field is the runner-attributed monotonic sequence number from backend-trait spec REQ-BACKEND-7; it begins at 1 for the first turn of each run and increases by 1 per turn. The `ts` field is the backend-attributed timestamp from the same requirement.
- REQ-RESPONSE-11: Lines MUST be valid UTF-8 JSON terminated by a single `\n`. Lines MUST NOT contain unescaped newlines inside string values (standard JSON escaping). Empty lines and trailing whitespace are not permitted.
- REQ-RESPONSE-12: `intent_content_hash` and any other hash field in the format use SHA-256, encoded as lowercase hex. The hash covers the intent file's raw bytes (frontmatter + body), not just the body.

### Summary section format

- REQ-RESPONSE-13: The `## Summary` section's body is a small markdown rendering for human readers, generated by the runner from the same data that populates the frontmatter. Required content:
  - A status line ("Status: succeeded" / "Status: failed: <error_code>" / "Status: malformed").
  - The duration in a human-friendly form when `duration_ms` is present in frontmatter; omitted when absent (per REQ-RESPONSE-7, that means `malformed` or recovery-materialized failures).
  - On `succeeded`: the `last_assistant_text` rendered as a markdown blockquote (or "No assistant message produced." if absent).
  - On `failed`: the redacted `error_message`.
  - On `malformed`: the redacted `error_message` describing the malformed condition (e.g., "Missing opening frontmatter delimiter," "Missing closing frontmatter delimiter," or "Unparseable YAML in frontmatter block").
- REQ-RESPONSE-14: The Summary section is a courtesy view; tooling MUST NOT parse it for canonical data. The frontmatter and turn log are the single source of truth.

### Sidecar log format

- REQ-RESPONSE-15: The sidecar log file at `<stem>.response.partial.jsonl` contains the same JSONL records defined in REQ-RESPONSE-9, no frontmatter, no markdown wrapping. Each record is appended atomically (single `write` call producing one full line including the trailing `\n`).
- REQ-RESPONSE-16: The runner flushes (and on supported platforms fsyncs) the sidecar after each appended turn so a crash leaves a coherent JSONL prefix. A torn final line is treated by the recovery path as the partial-write boundary and discarded.
- REQ-RESPONSE-17: The sidecar carries no metadata header; the correlation back to the intent is positional (filename stem) only. Recovery uses the intent file and the state DB record together with the sidecar to build the final response.

### Write lifecycle and atomicity

- REQ-RESPONSE-18: At run start, the runner creates the sidecar log file (overwriting any prior `<stem>.response.partial.jsonl` from an aborted prior run for this same intent id) and updates the state DB record to `in_progress` before the first turn is appended.
- REQ-RESPONSE-19: At run end (success or backend-reported failure), the runner:
  1. Closes the sidecar (final flush).
  2. Reads the sidecar contents into memory.
  3. Composes the final response file in memory.
  4. Writes the final response to `<stem>.response.md.tmp` in the response dir.
  5. Atomically renames `<stem>.response.md.tmp` over `<stem>.response.md`.
  6. Deletes the sidecar.
  Steps 4 and 5 together provide atomicity: a reader either sees the prior `<stem>.response.md` (if any) or the new one, never a partially-written file.
- REQ-RESPONSE-19a: Observable invariant for concurrent readers: once `<stem>.response.md` exists with frontmatter `intent_content_hash` matching the current intent, it is canonical. The sidecar `<stem>.response.partial.jsonl` is advisory only; readers (operators or downstream tooling) MUST treat its presence as not-meaningful when a matching response file exists. The brief window between REQ-RESPONSE-19 step 5 (rename) and step 6 (sidecar delete) is a permitted transient state, not an error condition.
- REQ-RESPONSE-20: For `malformed` outcomes (no backend run, no sidecar), the runner skips steps 1-2 and synthesizes a response in memory with an empty turn log, then proceeds with steps 3-5.
- REQ-RESPONSE-21: Crash mid-run: state DB has `in_progress`, sidecar exists, no final response file. On startup recovery (parent spec REQ-RUNNER-11a), the runner: marks the state record `failed` with error_code `internal`, message "service did not complete this run"; reads the orphan sidecar; materializes a failure response embedding the partial turn log; deletes the sidecar. The materialized response omits `duration_ms` (no live `BackendError` exists; the runner does not synthesize a duration from sidecar timestamps because the gap between the crash and the next startup is unbounded and would misrepresent the run).
- REQ-RESPONSE-21a: Recovery sequencing: the startup recovery pass (REQ-RESPONSE-21 + REQ-RESPONSE-22) MUST complete for all `in_progress` state records before any per-dir worker begins accepting new dispatch. This ensures REQ-RESPONSE-18's sidecar overwrite-on-start cannot race with REQ-RESPONSE-21's recovery read for the same intent id. Operationally: the runner's startup ordering is (a) load config, (b) open state DB (including any pending migrations per state-db-choice spec REQ-STATE-16), (c) run recovery sweep across all dirs (REQ-RESPONSE-21), (d) run stale-terminal pass across all dirs (REQ-RESPONSE-22a), (e) start workers. Steps (c) and (d) are independent and MAY run in parallel across dirs, but both MUST complete before (e).
- REQ-RESPONSE-22: Crash during finalize (after step 5 rename, before step 6 sidecar delete): the runner detects an existing `<stem>.response.md` whose frontmatter `intent_content_hash` matches the current intent and a stale sidecar still on disk. The runner deletes the orphan sidecar; the response file is already canonical. This detection requires reading and parsing the existing response file's frontmatter, so the recovery path includes a minimal frontmatter-reader (it does not need to parse the full markdown body or turn log).
- REQ-RESPONSE-22a: Stale terminal pass at startup: after the recovery sweep (REQ-RESPONSE-21) and before any per-dir worker begins accepting dispatch (REQ-RESPONSE-21a), the runner performs a separate pass over every state DB record in a terminal status (`succeeded`, `failed`, or `malformed`). For each such record, the runner looks up the natural key `(dir_name, filename)` from the `intents` table by `intent_id` (state-db-choice spec REQ-STATE-7) and checks whether the intent file at `{dir_path}/{filename}` is present and readable. If so, the runner computes its current SHA-256 hash and compares it to the record's stored `content_hash`. On mismatch (the intent was edited since the response was produced), the runner logs a warning at `warn` level naming the `dir_name`, `intent_id`, `filename`, the stored hash, and the current hash. The runner does NOT modify the state DB record, does NOT touch the existing `<stem>.response.md`, and does NOT auto-dispatch. Resolution is operator-driven: clear the state record (parent spec REQ-RUNNER-23) to trigger reprocessing, or leave it alone if the edit is informational only. Terminal records whose intent file is absent or unreadable are skipped without warning (they are not stale; they are gone or temporarily inaccessible). This pass is the only context in which the runner checks hashes for terminal records; runtime watcher events on modifications to existing intent files are out of scope (parent spec REQ-RUNNER-7 covers new files only).

### Format versioning

- REQ-RESPONSE-23: `format_version` follows the same evolution rules as the global config schema (global-config-schema spec REQ-CONFIG-5): adding optional frontmatter fields is additive within a version; renaming, removing, or changing semantics requires a version bump.
- REQ-RESPONSE-24: The closed turn-kind set is locked in `format_version: 1` per backend-trait spec REQ-BACKEND-6 and REQ-BACKEND-20. Adding a turn kind requires a coordinated bump of `format_version`, the trait version, and any concrete backend that emits the new kind.

## Exit Points

| Exit | Triggers When | Target |
|------|---------------|--------|
| Sidecar created | Run starts (state transitions to `in_progress`) | `<stem>.response.partial.jsonl` in response dir |
| Sidecar appended | Backend emits a turn through the sink | One JSONL line written and flushed |
| Final response written | Run terminates (success or backend failure) | `<stem>.response.md` via temp+rename; sidecar deleted |
| Malformed response written | Intent fails frontmatter validation | `<stem>.response.md` with `status: malformed`, empty turn log |
| Recovery response written | Service restart finds orphan sidecar | `<stem>.response.md` with `status: failed`, partial turn log embedded; sidecar deleted |

## Success Criteria

- [ ] A successful run produces a `<stem>.response.md` whose frontmatter contains all required fields (REQ-RESPONSE-6), `status: succeeded`, and a turn log with `turn_count` JSONL records numbered 1..N in order.
- [ ] A backend-reported failure produces a `<stem>.response.md` with `status: failed`, `error_code` from the BackendError code set, and a (possibly empty) turn log of turns emitted before the failure.
- [ ] A malformed intent (missing either frontmatter delimiter, or unparseable YAML between them, per parent spec REQ-RUNNER-8) produces a `<stem>.response.md` with `status: malformed`, an empty turn log section (header + empty fenced block), and an `error_message` describing the malformed condition.
- [ ] The final response file is written atomically: a reader observing the response dir during finalize never sees a partially-written `<stem>.response.md`.
- [ ] A crash between sidecar appends preserves a coherent JSONL prefix; after recovery, the failure response embeds exactly that prefix and no torn final line.
- [ ] A response written from a recovery path has `status: failed`, `error_code: internal`, and includes whatever turns were captured before the crash.
- [ ] The summary section accurately reflects the frontmatter and is regenerable from the frontmatter + turn log alone (REQ-RESPONSE-14).
- [ ] No frontmatter field of any response file contains a value that originated from `${ENV_VAR}` interpolation; redaction is verified by a deterministic test fixture.
- [ ] Token usage is present in frontmatter when reported by the backend and absent (rather than zero) when not reported.
- [ ] An intent processed via operator-driven retry (parent spec REQ-RUNNER-23) overwrites the prior response file atomically; the prior content is not preserved.
- [ ] A pre-existing `<stem>.response.md` collision (REQ-RESPONSE-3) leaves the prior response file untouched, writes no new response file, and produces a state DB record with `state: failed` and `error_code: internal`. After the operator deletes the stray response file (or clears the state record), the next scan re-dispatches the intent normally.
- [ ] An intent file edited after a prior terminal run, with no operator action, produces a `warn`-level log at the next service startup (stale-terminal pass per REQ-RESPONSE-22a) naming the `dir_name`, `intent_id`, `filename`, stored hash, and current hash. The state record and the prior response file are left unchanged. Workers start only after this pass completes.

## AI Validation

**Defaults** (apply unless overridden):
- Unit tests with mocked filesystem operations and clock. No real disk fsync in unit tests; integration tests exercise real fs.
- 90%+ coverage on the writer, sidecar manager, recovery path, and summary renderer.
- Code review by fresh-context sub-agent.

**Custom**:
- A round-trip test: given a synthetic run (frontmatter values + sequence of turns + summary), the writer produces a response file that re-parses into the same canonical structure. Exercises every turn kind and both error and success paths.
- A torn-line recovery test: write N turns to the sidecar, simulate a crash mid-line (truncate the file at a non-newline boundary), invoke the recovery path, assert the materialized failure response embeds N-1 turns (the last partial line is discarded), `status: failed`, `error_code: internal`.
- An atomic-rename test: a watcher polling the response dir at high frequency during finalize never observes a partially-written `<stem>.response.md`.
- A redaction test: configure a backend whose config carries `${SECRET}`, run an intent, assert the value never appears in the final response file (frontmatter, summary, or turn log emitted by the runner; backend-emitted turns are the backend's responsibility).
- A schema-version test: a synthetic response file with a future `format_version` is detected as such by parsing tools (the runner does not consume its own response files in v1, but the schema version is operator-facing).
- A token-usage absent-vs-zero test: configure a fake backend that does NOT report token usage; assert the produced response file's frontmatter has no `token_usage` key (rather than `token_usage: { input: 0, output: 0, total: 0 }`). Configure another fake backend that reports zeros; assert the key is present with zero values. Distinguishing these two cases is the whole point of REQ-RESPONSE-7.

## Constraints

- Markdown + YAML frontmatter + JSONL inside a fenced code block. No HTML, no XML, no proprietary binary blobs.
- UTF-8 only.
- Hashes are SHA-256 lowercase hex.
- Timestamps are RFC 3339 with timezone offset (typically `Z`); precision is implementation-dependent but at least seconds.
- Atomic writes use temp-file + `rename` (POSIX-style atomicity within the same filesystem). Operators are responsible for keeping the response dir on the same mount as the temp file.
- The sidecar lives in the response dir, not the intent dir, so the intent dir remains read-only from the service's perspective (parent spec REQ-RUNNER-9).
- This spec does not constrain the JSON shape of `arguments` or `result` inside ToolCall/ToolResult turns beyond "valid JSON value." Backends are responsible for serializing their own structures sensibly.

## Context

Resolves the [STUB: response-format] referenced by parent specs commission-runner-service (REQ-RUNNER-17) and backend-trait (referenced from REQ-BACKEND-8 for the runner-derived last-assistant-text and from REQ-BACKEND-6 for the closed turn-kind set).

This spec depends on:
- backend-trait spec REQ-BACKEND-6 (turn kinds), REQ-BACKEND-7 (sequence + timestamp attribution), REQ-BACKEND-8 (RunSummary fields), REQ-BACKEND-9 (BackendError codes).
- commission-runner-service spec REQ-RUNNER-11a (in-flight crash recovery), REQ-RUNNER-12 (intent identity), REQ-RUNNER-16 (filename mapping), REQ-RUNNER-17/18 (response file requirements).
- global-config-schema spec REQ-CONFIG-19 (redaction of interpolated values).

Stubs spawned by this spec:
- None new. The remaining open stubs across the spec set are: [STUB: claude-sdk-backend], [STUB: state-db-choice].
