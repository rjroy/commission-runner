---
title: Pi RPC Backend
date: 2026-05-13
status: approved
tags: [backend, pi, pi-agent, rpc, subprocess, rust]
modules: [commission-runner]
related:
  - .lore/work/specs/backend-trait.md
  - .lore/work/specs/commission-runner-service.md
  - .lore/work/specs/global-config-schema.md
  - .lore/work/specs/response-format.md
  - .lore/work/specs/claude-sdk-backend.md
req-prefix: PI-RPC
---

# Spec: Pi RPC Backend

## Overview

The Pi RPC Backend is a concrete backend implementation that dispatches intents to the `pi` coding agent by spawning it as a subprocess in RPC mode (`pi --mode rpc --no-session`). Communication is strictly over the subprocess's stdin and stdout using a JSONL protocol defined by pi. The backend sends a single `prompt` command per intent, streams the resulting events until `agent_end` arrives, maps those events into the runner's closed turn-kind set, extracts token usage from the completed assistant messages, and tears down the subprocess cleanly. Cancellation is cooperative: the backend sends an `abort` command and waits for `agent_end` before reaping the process.

This spec defines the backend's selector string, configuration block, override-allowed fields, event-to-turn mapping, cancellation behavior, error classification, and runtime dependencies. It conforms to the backend-trait spec throughout.

## Entry Points

- The backend is registered in the runner's static registry at startup (backend-trait spec REQ-BACKEND-12) under the selector `pi-rpc`.
- The runner constructs one backend instance per intent directory using this selector when the global config's `[[intent_dirs]]` block specifies `backend = "pi-rpc"` (global-config-schema spec REQ-CONFIG-13).
- The runner invokes `run` once per intent dispatched to that directory.

## Requirements

### Identity and registration

- REQ-PI-RPC-1: The backend's registry selector is the literal string `pi-rpc`. Selectors are case-sensitive.
- REQ-PI-RPC-2: The backend declares a JSON Schema for its configuration block (per backend-trait spec REQ-BACKEND-14). The schema is published alongside the backend in the binary; operators do not author it.

### Runtime dependency

- REQ-PI-RPC-3: This backend depends on the `pi` CLI being installed and configured on the host. The CLI manages its own auth (API keys, OAuth tokens) via `~/.pi/agent/auth.json` or environment variables. The backend does NOT manage API keys directly; auth is whatever `pi` is configured to use.
- REQ-PI-RPC-4: The backend's factory (called once per dir at construction time) probes for the CLI: it locates the `pi` binary on `PATH` (or at a config-supplied path, `pi_cli_path` per REQ-PI-RPC-5) and invokes a lightweight `--version` check. A missing, non-executable, or non-responsive CLI causes the factory to return `BackendError { code: internal }` with a message naming the path and the failure reason, which the runner reports as failed-to-start for that dir (parent spec REQ-RUNNER-6).

### Configuration block

- REQ-PI-RPC-5: The backend's `backend_config` table accepts the following fields, all optional unless noted. Unknown fields are rejected per global-config-schema spec REQ-CONFIG-6.
  - `working_dir` (string path, required): the working directory the subprocess runs in. Must exist and be writable at factory time. The runner sets the subprocess's `cwd` to this path. Resolved relative to the config file per global-config-schema spec REQ-CONFIG-3.
  - `model` (string): forwarded to `pi` as `--model <value>`. Accepts any model pattern `pi` recognizes (e.g. `anthropic/claude-opus-4-5`, `sonnet`). Default: none (`pi` applies its own default).
  - `provider` (string): forwarded to `pi` as `--provider <value>`. Default: none.
  - `system_prompt` (string): forwarded to `pi` as `--system-prompt <value>`. Replaces `pi`'s default coding-assistant system prompt entirely. Default: none (`pi` default applies).
  - `append_system_prompt` (string): forwarded to `pi` as `--append-system-prompt <value>`. Appended to whatever system prompt is active. Mutually usable with `system_prompt`. Default: none.
  - `thinking` (string: `off` | `minimal` | `low` | `medium` | `high` | `xhigh`): forwarded to `pi` as `--thinking <level>`. Default: none (`pi` default applies).
  - `tools` (array of strings): forwarded to `pi` as `--tools <comma-joined list>`. When set, restricts the tools the agent may use to this allowlist. Tool name validity is governed by `pi`'s own tool registry; the runner does not validate names beyond schema type checking. Default: none (`pi` default applies).
  - `no_context_files` (boolean): when `true`, forwarded as `--no-context-files`. Prevents `pi` from discovering and loading `AGENTS.md` or `CLAUDE.md` files from the filesystem. Default: `false`. Operators who want deterministic system-prompt behavior should set this to `true`.
  - `pi_cli_path` (string path): explicit path to the `pi` CLI binary. Default: search `PATH`.
  - `cancellation_grace_secs` (integer ≥ 1): seconds to wait for the subprocess to exit cleanly after sending `abort` before force-killing it. Default: derived from the global `cancellation_deadline_secs` (global-config-schema spec REQ-CONFIG-11) minus a small reserve; the runner enforces the global deadline regardless.
- REQ-PI-RPC-6: `working_dir` is the only required field in `backend_config`. All others have explicit defaults.
- REQ-PI-RPC-7: The override-allowed list (registered with the registry per backend-trait spec REQ-BACKEND-15) for per-intent frontmatter overrides:
  - `system_prompt`
  - `append_system_prompt`
  - `model`
  - `provider`
  - `thinking`
  All other fields are NOT overridable per intent. An override on a non-allowed field is logged as a warning and ignored (global-config-schema spec REQ-CONFIG-23a).

### Working directory handling

- REQ-PI-RPC-8: `working_dir` is the subprocess's working directory for every intent processed by the same backend instance (one instance per directory, per backend-trait spec REQ-BACKEND-16). The backend does NOT clean, snapshot, or isolate the working directory between intents; files the agent writes persist. Operators who need per-intent isolation point each dir at a working directory they reset externally, or run separate intent dirs.
- REQ-PI-RPC-9: The backend never writes to the intent file or the response dir directly. Any artifacts the agent produces live in the working directory.

### Subprocess lifecycle

- REQ-PI-RPC-10: For each `run` invocation, the backend:
  1. Spawns `pi --mode rpc --no-session [options derived from resolved config]` with `cwd` set to `working_dir`. Stdin and stdout of the subprocess are captured; stderr is captured and retained for diagnostic use (REQ-PI-RPC-16). If the spawn itself fails (binary not found at runtime, OS resource exhaustion, etc.), the run resolves immediately to `BackendError { code: internal }` with the spawn error message.
  2. Writes a single `prompt` command to stdin: `{"type":"prompt","message":"<intent body>"}` where the intent body is the full content from the intent file verbatim. A broken-pipe or write error at this step resolves to `BackendError { code: transport }` after force-killing the subprocess.
  3. Reads JSONL events from stdout, processing each event per REQ-PI-RPC-11. A malformed JSON line resolves to `BackendError { code: protocol }` after force-killing the subprocess.
  4. On receiving `agent_end`, captures token usage per REQ-PI-RPC-13, closes stdin, and waits for the subprocess to exit. This wait is bounded: the subprocess is given up to five seconds to exit after `agent_end`; if it has not exited by then, it is force-killed. The five-second window is a local cleanup bound and does not interact with the global cancellation deadline.
  5. Closes the sink (per backend-trait spec REQ-BACKEND-4a).
  6. Returns `Ok(RunSummary)`.
- REQ-PI-RPC-10a: The subprocess is given exactly one prompt per run. Follow-up commands are not sent within a run; each intent is a self-contained single-turn dispatch.
- REQ-PI-RPC-10b: The `--no-session` flag is always passed. Session persistence across runs is not supported in v1. A future config option may enable session continuity.

### Event-to-turn mapping

- REQ-PI-RPC-11: Events arriving on the subprocess's stdout are mapped to the closed turn-kind set (backend-trait spec REQ-BACKEND-6) as follows. The cardinal rule: within a given assistant message, turns are emitted in the order that their originating events arrive; the backend MUST NOT reorder, group-by-kind, or buffer-then-reorder.

  **Assistant text:**
  - `message_update` events with `assistantMessageEvent.type == "text_delta"` carry a `contentIndex` field that identifies which content block the delta belongs to, and a `delta` field with the text chunk. Deltas with the same `contentIndex` are concatenated in arrival order.
  - `message_update` with `assistantMessageEvent.type == "text_end"` signals that the content block at `contentIndex` is complete. If the concatenated text for that block is non-empty (length > 0 after concatenation, without trimming), emit one `Turn::Message { role: assistant, text: <concatenated text> }`. Zero-length completed blocks produce no turn.
  - `message_update` with `assistantMessageEvent.type` equal to `text_start`, `thinking_start`, `thinking_delta`, `thinking_end`, or `toolcall_delta` produces no turn.
  - `message_update` with an unrecognized `assistantMessageEvent.type` (one not listed in this requirement): logged at `warn` and produces no turn, so future `pi` additions inside `message_update` don't crash the backend.

  **Tool calls:**
  - `message_update` with `assistantMessageEvent.type == "toolcall_end"` carries a `toolCall` object with `id`, `name`, and `arguments` fields.
  - Emit one `Turn::ToolCall { id, name, arguments }` where `arguments` is the `toolCall.arguments` value as a JSON value (not a raw string).

  **Tool results:**
  - `tool_execution_end` carries `toolCallId`, `result`, and `isError`. The `result` field is the complete result object from `pi`'s protocol (an object with at minimum a `content` array).
  - Emit one `Turn::ToolResult { call_id: toolCallId, result: <the full result object as a JSON value>, is_error: isError }`.

  **Ignored events (no turn emitted):**
  - `agent_start`, `turn_start`, `turn_end`: lifecycle bookkeeping.
  - `message_start`, `message_end`: lifecycle bookkeeping.
  - `tool_execution_start`, `tool_execution_update`: intermediate state; `tool_execution_end` is authoritative.
  - `queue_update`, `compaction_start`, `compaction_end`: `pi`-internal state; not observable in the turn log.
  - `auto_retry_start`, `auto_retry_end` with `success: true`: `pi` handles its own transient retries transparently. The backend logs these at `debug` level (REQ-PI-RPC-17) and otherwise ignores them.
  - Any unrecognized outer event `type` (the top-level `type` field of the JSONL line): logged at `warn` and skipped so future `pi` additions don't crash the backend.

  **Error events:**
  - `message_update` with `assistantMessageEvent.type == "error"` and `reason == "aborted"`: cancellation from inside `pi`; treated as part of the normal abort path (REQ-PI-RPC-14).
  - `message_update` with `assistantMessageEvent.type == "error"` and `reason == "error"`: the agent itself produced an error result. The error is extracted and the run resolves to a `BackendError` per REQ-PI-RPC-15.
  - `auto_retry_end` with `success: false`: `pi` exhausted its retries. The `finalError` string drives error classification per REQ-PI-RPC-15.
  - `extension_error`: logged at `warn` and skipped; an extension error does not end the run unless the agent itself stops.

- REQ-PI-RPC-12: Ordering invariant. Tool calls and their results must appear in the turn log in the same relative sequence as `pi` delivered them. A `Turn::ToolResult` for call id X always follows the `Turn::ToolCall` for X. The backend does not need to enforce this explicitly; it is maintained naturally by consuming events in arrival order. If events arrive in an order that would violate this invariant (a protocol violation), the backend logs a `warn` and emits the turn in arrival order regardless.

### Token usage

- REQ-PI-RPC-13: Token usage is derived from the `agent_end` event's `messages` array. Assistant messages are those with `role == "assistant"`. Each assistant message whose `usage` object has both `input` and `output` fields present contributes its `input` and `output` to running totals. An assistant message whose `usage` is absent or whose `usage` lacks either `input` or `output` contributes nothing. The `RunSummary.token_usage` field (backend-trait spec REQ-BACKEND-8) is set to `{ input: sum_input, output: sum_output, total: sum_input + sum_output }` if the resulting totals are grounded in at least one complete usage report. If no assistant message contributes (no `messages` array, no assistant messages, or no complete usage), `token_usage` is absent (`None`). This satisfies REQ-BACKEND-8's all-or-nothing rule at the `RunSummary` level: the reported summary either has both `input` and `output` or neither. `cacheRead` and `cacheWrite` fields in usage objects are not currently mapped to `RunSummary`.

### Cancellation

- REQ-PI-RPC-14: On cancellation token trip, the backend:
  1. Stops consuming new events from the subprocess. Any sink send currently awaiting backpressure is allowed to complete; one outstanding send that was already in progress when the token tripped may finish. Events already buffered in the OS pipe but not yet consumed are not read.
  2. Writes `{"type":"abort"}` to the subprocess's stdin. This is best-effort; a broken pipe is accepted without error.
  3. Waits up to `cancellation_grace_secs` for the subprocess to exit. `cancellation_grace_secs` is the total wait budget from the moment the abort command is sent; there is no additional wait beyond it.
  4. If the subprocess has not exited by the end of the grace window, force-kills it.
  5. Closes the sink.
  6. Returns `BackendError { code: cancelled, duration_ms: <backend-measured ms from run start to this point>, retryable: false }`.
- REQ-PI-RPC-14a: Hard-abort cleanup caveat. If the runner's hard-abort enforcement (backend-trait spec REQ-BACKEND-11) fires because the grace window expired, the task running this backend is cancelled at an arbitrary await point. The subprocess may be left running. Operators who observe orphan `pi` processes after a hard-abort should treat this as expected and reap them via OS tools. Backend code must not assume subprocess cleanup is guaranteed under hard-abort.

### Error classification

- REQ-PI-RPC-15: Errors are classified into `BackendError` codes (backend-trait spec REQ-BACKEND-9). Auth signal detection applies first to the rendered error string regardless of the error's source: any error string containing `401`, `unauthorized`, `api key`, `login`, or `authenticate` (case-insensitive substring match) is classified as `auth`. The `timeout` error code is not used by this backend; `pi` handles its own API timeouts internally via the auto-retry path, and the runner's global cancellation deadline is the outer time bound. All `BackendError` instances carry `duration_ms` (backend-measured wall-clock from the start of step 1 of REQ-PI-RPC-10 to the moment the error is constructed) and `retryable: false`.
  - Auth signal detected in any error string → `auth`.
  - `auto_retry_end` with `success: false` and no auth signal → `transport` (pi exhausted its transient-error retries).
  - Agent-level error from `pi` (`message_update.assistantMessageEvent.type == "error"`, `reason == "error"`) with no auth signal → `internal` (the transport succeeded; the agent itself produced an error result).
  - Subprocess stdout closes before `agent_end` arrives → `transport`.
  - Malformed JSON on stdout (unparseable line) → `protocol`.
  - Subprocess spawn failure at run time (after factory construction succeeds) → `internal`.
  - Stdin write failure when sending the `prompt` command → `transport`.
  - Factory probe failure (missing binary, non-executable, `--version` non-zero or timeout) → `internal`.
  - Anything else → `internal`.
- REQ-PI-RPC-16: `BackendError.message` carries a human-readable description. When the error originates from subprocess stderr, a pi event's error field, or `auto_retry_end.finalError`, that string is used as the message after applying a redaction pass. The redaction patterns are identical to REQ-CLAUDE-16's v1 set: Anthropic-style API keys (`sk-ant-[A-Za-z0-9_-]{20,}`), OAuth bearer tokens (`Bearer\s+[A-Za-z0-9._-]{20,}`), and AWS-style access key IDs (`AKIA[0-9A-Z]{16}`). Each match is replaced with `<redacted>`. The pattern list is compiled into the backend; it is not operator-configurable in v1. Subprocess stderr is used as a supplementary error source when the process exits before `agent_end` and the stdout stream alone does not provide a diagnostic message.
- REQ-PI-RPC-16a: Adding to the v1 pattern set is additive and permitted within the same `format_version` (response-format spec REQ-RESPONSE-23), identical to REQ-CLAUDE-16a.

### Logging and observability

- REQ-PI-RPC-17: The backend logs at `info` for run start/end (with intent id, dir name, duration, and final status), at `debug` for each mapped turn (kind + sequence), `auto_retry_start`/`auto_retry_end`, and `compaction_start`/`compaction_end`. Unmapped or unrecognized event type variants are logged at `warn`. Errors are logged at `error` with the BackendError code and message. All logs flow through the runner's structured log (parent spec REQ-RUNNER-25).

## Exit Points

| Exit | Triggers When | Target |
|------|---------------|--------|
| Backend constructed | Dir worker starts; `pi --version` probe succeeds | Backend instance held by dir worker |
| Backend rejected at startup | `pi` binary missing, non-executable, or probe fails; or `working_dir` missing/non-writable | Dir reported failed-to-start (parent spec REQ-RUNNER-6) |
| Run succeeded | `agent_end` arrives and subprocess exits cleanly | `Ok(RunSummary)` (backend-trait spec REQ-BACKEND-8) |
| Run failed (auth) | Error string contains auth signal | `BackendError { code: auth }` |
| Run failed (transport) | Pi exhausted retries, agent error without auth signal, or process exited before `agent_end` | `BackendError { code: transport }` |
| Run failed (protocol) | Malformed JSON on subprocess stdout | `BackendError { code: protocol }` |
| Run cancelled | Cancellation token trips during run | `BackendError { code: cancelled }` (REQ-PI-RPC-14) |
| Run failed (internal) | Factory probe failure, subprocess spawn failure, or unexpected condition | `BackendError { code: internal }` |
| Backend dropped | Dir removed, service shutting down, or dir config changed | No per-instance cleanup required beyond reaping any in-flight subprocess |

## Success Criteria

- [ ] An intent processed by this backend produces a response file whose turn log contains the assistant's textual replies, any tool calls the agent made, and the corresponding tool results, in the order `pi` delivered them.
- [ ] A run that completes normally has `status: succeeded` and a `token_usage` table in frontmatter populated from the summed usage fields of assistant messages in `agent_end`.
- [ ] A run interrupted via cancellation token returns within the configured grace window with `error_code: cancelled` and a partial turn log capturing turns emitted before the abort.
- [ ] A misconfigured `pi` path causes that directory to be reported as failed-to-start; other directories continue normally.
- [ ] An invalid `backend_config` (e.g., unknown field, `thinking` set to an unrecognized level) is rejected at config load by JSON Schema validation before `run` is invoked.
- [ ] A subprocess that exits cleanly after emitting `agent_end` but before the backend's exit wait expires is reaped within the five-second bound without hanging the run.
- [ ] A subprocess that hangs after emitting `agent_end` is force-killed within the five-second exit-wait bound, and the run still resolves to `Ok(RunSummary)` with the data captured before the kill.
- [ ] A per-intent frontmatter override on `system_prompt`, `append_system_prompt`, `model`, `provider`, or `thinking` is applied for that intent only and reverts on the next intent.
- [ ] A per-intent frontmatter override on `working_dir` (or any other non-allowed field) is logged as a warning and ignored.
- [ ] An unrecognized event type from a future `pi` version does not crash the backend; it is logged at `warn` and skipped.
- [ ] `no_context_files: true` in config causes `--no-context-files` to be passed to the subprocess. Verified by confirming the subprocess receives the flag in its argv.
- [ ] `model`, `provider`, `thinking`, and `tools` config values are forwarded as their respective CLI flags. Verified by confirming the subprocess argv contains the correct flags and values.
- [ ] `--no-session` is present in the subprocess argv on every run.
- [ ] A subprocess spawn failure during `run` (after a successful factory probe) resolves to `error_code: internal`, not a hang.
- [ ] Tool calls and tool results round-trip through the response file: the `arguments` and `result` JSON values match what `pi` delivered, with no lossy summarization.
- [ ] Files written by the agent into `working_dir` during one intent are visible to the next intent processed by the same dir (REQ-PI-RPC-8).
- [ ] A `pi` error message containing a string matching one of the v1 secret patterns is redacted in the response file's `error_message` and Summary; an error containing no matching pattern passes through verbatim.
- [ ] A subprocess that exits before emitting `agent_end` resolves to `error_code: transport`, not a hang.
- [ ] When `pi` handles a transient error via its internal auto-retry, the run succeeds from the runner's perspective; the retry events are logged at `debug` and do not produce turns.

## AI Validation

**Defaults** (apply unless overridden):
- Unit tests using a `PiRpcTransport` fake that replays scripted JSONL event sequences over in-memory channels. The fake substitutes for the real subprocess; production code never compiles it.
- 90%+ coverage on the event-to-turn mapper, error classifier, text accumulation logic, and cancellation path.
- Code review by fresh-context sub-agent.

**Custom**:
- A text-accumulation test: script a sequence of `text_start`, multiple `text_delta`, `text_end` events for two content blocks interleaved with a `toolcall_end` event. Assert the produced turn log is exactly one `Turn::Message` for block 0, one `Turn::ToolCall`, and one `Turn::Message` for block 1, in that order.
- A cancellation test: trip the cancellation token mid-stream (while the fake is blocked awaiting a gate). Assert: `abort` command was written to stdin, the run resolves to `cancelled` within the grace window, the partial turn log contains exactly the turns emitted before abort, and `BackendError.duration_ms` is a non-zero value.
- An error-classification test: for each classification path (auth signal in error string, `auto_retry_end.success: false`, agent-level `reason=error`, process-exit-before-`agent_end`, malformed JSON, spawn failure), assert the `BackendError` code is the one documented in REQ-PI-RPC-15, and that `duration_ms` is present on every error.
- A redaction test: inject a pi error event whose `finalError` contains a fake Anthropic API key (`sk-ant-` prefix). Assert the `BackendError.message` contains `<redacted>` and does not contain the key string.
- A token-usage test: script an `agent_end` with two assistant messages both carrying complete usage. Assert `RunSummary.token_usage` equals the sum of both. Script a second variant where one message lacks a `usage` object; assert that message is skipped and the other's usage is summed. Script a third variant where all messages lack usage; assert `token_usage` is `None`.
- A tool-call round-trip test: script `toolcall_end` with a `toolCall.arguments` JSON object and a `tool_execution_end` with a `result` object. Assert `Turn::ToolCall.arguments` equals the `arguments` value and `Turn::ToolResult.result` equals the full `result` object, both byte-equivalent to the inputs (modulo key-order normalization).
- A thinking-events-silenced test: script a sequence of `thinking_start`, `thinking_delta`, `thinking_end` events interleaved with a text block. Assert no `Turn::Message` is emitted for the thinking events; only the text block produces a turn.
- An argv-verification test: configure the backend with `model`, `provider`, `thinking`, `tools`, and `no_context_files: true`. Capture the argv of the spawned subprocess (via the fake transport). Assert each configured field maps to the correct CLI flag in the argv, and that `--no-session` and `--mode rpc` are always present.
- An unrecognized-inner-event test: inject a `message_update` with `assistantMessageEvent.type == "future_unknown_type"`. Assert no turn is emitted, no panic, and a `warn`-level log entry is produced.
- An unrecognized-event test: inject a JSONL line with an unknown `type` field. Assert no turn is emitted, no panic occurs, and a `warn`-level log entry names the unknown type.
- A real-CLI integration test (gated behind env var `RUN_PI_INTEGRATION=1`, not `#[ignore]`): spawns the real `pi --mode rpc --no-session` binary, sends a trivial intent body (e.g., `"ping"`), and asserts either a successful `RunSummary` with at least one assistant turn, or `BackendErrorCode::Auth` on an unauthenticated host. Any other error code is a test failure.

## Constraints

- Rust + tokio. Subprocess communication over captured stdin/stdout using JSONL.
- The `pi` CLI must be installed on the host. The runner does not bundle or install it.
- One subprocess per `run` invocation. Per-dir serial workers (parent spec REQ-RUNNER-19) bound concurrent subprocesses to one per dir.
- Hot-reload of `pi_cli_path` or `working_dir` is not supported without rebuilding the backend instance. A config change to either triggers the runner's dir-rebuild path (global-config-schema spec REQ-CONFIG-21).
- API keys and auth never appear in config, logs, or response files. Auth lives entirely inside `pi`'s own state.
- `mcp_servers` and `extensions` are not configurable through this backend in v1. Operators who need MCP or custom extensions run `pi` through their own configuration outside this backend.
- The `--no-session` flag is fixed in v1. Session continuity across intents is not supported (REQ-PI-RPC-10b).
- This spec does not govern the JSON shape of tool call `arguments` or tool result `result` beyond "valid JSON value as `pi` delivered." Tool schema is `pi`'s concern.

## Context

This spec introduces a second concrete backend implementation alongside [Spec: claude-sdk-backend]. The two backends share the same runner infrastructure but differ in their runtime dependency: the claude-sdk backend wraps the `claude` CLI via a Rust SDK; this backend communicates directly with the `pi` CLI via its published RPC protocol.

The RPC protocol is documented at `~/.pi/agent/docs/rpc.md` (or the installed pi package's `docs/rpc.md`). The spec references pi's `--mode rpc` and `--no-session` flags, `agent_end`, `message_update`, `tool_execution_start`, `tool_execution_end`, and `auto_retry_end` event shapes. Protocol compatibility is bounded by the `pi` version pinned at integration time; the backend is not expected to handle all future protocol additions, only to skip them safely (REQ-PI-RPC-11, unrecognized event handling).

This spec depends on:
- backend-trait spec REQ-BACKEND-1..20 (full trait contract).
- commission-runner-service spec REQ-RUNNER-6, REQ-RUNNER-19, REQ-RUNNER-25.
- global-config-schema spec REQ-CONFIG-3, REQ-CONFIG-5/6, REQ-CONFIG-11, REQ-CONFIG-21, REQ-CONFIG-23a.
- response-format spec REQ-RESPONSE-7, REQ-RESPONSE-9, REQ-RESPONSE-23.
- claude-sdk-backend spec REQ-CLAUDE-16/16a (shared redaction patterns; no code dependency, shared design intent).

External dependencies introduced by this spec:
- `pi` CLI binary on the host (installed separately by the operator).
- No new Rust crates required beyond what subprocess I/O needs; `tokio::process` is already available.
