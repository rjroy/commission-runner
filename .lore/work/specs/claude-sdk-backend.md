---
title: Claude SDK Backend
date: 2026-05-08
status: approved
tags: [backend, claude, agent-sdk, claude-cli, rust]
modules: [commission-runner]
related: [.lore/work/specs/commission-runner-service.md, .lore/work/specs/backend-trait.md, .lore/work/specs/global-config-schema.md, .lore/work/specs/response-format.md]
req-prefix: CLAUDE
---

# Spec: Claude SDK Backend

## Overview

The Claude SDK Backend is the first concrete implementation of the backend trait. It uses the community `claude-agent-sdk-rs` crate, which itself wraps the `claude` CLI as a subprocess and exposes a streaming async Rust API. The backend translates the SDK's message stream into the closed turn-kind set defined by the backend-trait spec, surfaces tool calls and results, honors cancellation through the SDK's interrupt API, and reports token usage in the runner's `RunSummary` shape.

This spec defines the backend's selector string, configuration block, override-allowed fields, message-to-turn mapping, cancellation behavior, error classification, and runtime dependencies. It does not redefine anything that lives in the trait spec; it conforms.

## Entry Points

- The backend is registered in the runner's static registry at startup (backend-trait spec REQ-BACKEND-12) under the selector `claude-sdk`.
- The runner constructs one backend instance per intent directory using this selector when the global config's `[[intent_dirs]]` block specifies `backend = "claude-sdk"` (global-config-schema spec REQ-CONFIG-13).
- The runner invokes `run` once per intent dispatched to that directory.

## Requirements

### Identity and registration

- REQ-CLAUDE-1: The backend's registry selector is the literal string `claude-sdk`. Selectors are case-sensitive.
- REQ-CLAUDE-2: The backend declares a JSON Schema for its configuration block (per backend-trait spec REQ-BACKEND-14). The schema is published alongside the backend in the binary; operators do not author it.

### Runtime dependency

- REQ-CLAUDE-3: This backend depends on the `claude` CLI being installed and authenticated on the host running the service. The CLI is the actual transport to Anthropic's API; the SDK is a Rust shim. The backend does NOT manage API keys directly. Authentication is whatever `claude` is configured to use (interactive login state on disk, environment variable, etc.).
- REQ-CLAUDE-4: The backend's factory (called once per dir at construction time) probes for the CLI: it locates the `claude` binary on `PATH` (or at a config-supplied path, `claude_cli_path` per REQ-CLAUDE-5) and invokes a lightweight version check. A missing or non-executable CLI causes the factory to return `BackendError { code: internal }` with a message naming the path searched, which the runner reports as failed-to-start for that dir (parent spec REQ-RUNNER-6).

### Configuration block

- REQ-CLAUDE-5: The backend's `backend_config` table accepts the following fields, all optional unless noted. Unknown fields are rejected per global-config-schema spec REQ-CONFIG-6.
  - `system_prompt` (string): system prompt forwarded to the SDK's `ClaudeAgentOptions`. Default: none (SDK default applies).
  - `model` (string): model identifier forwarded to the SDK. Default: none (SDK default applies). Examples: `claude-opus-4-7`, `claude-sonnet-4-6`, `claude-haiku-4-5`.
  - `max_turns` (integer ≥ 1): forwarded to the SDK's `ClaudeAgentOptions`. Default: none (SDK default applies).
  - `permission_mode` (string: `default` | `accept_edits` | `plan` | `bypass_permissions`): forwarded to the SDK. Default: `default`.
  - `allowed_tools` (array of strings): list of tool names the agent is permitted to use. When set, restricts the SDK's tool surface. Default: SDK default (typically all built-ins).
  - `mcp_servers` (table or array, opaque to this spec; passes through to the SDK): MCP server configuration forwarded to the SDK. Schema details deferred to the SDK's documentation; the runner does not interpret. Default: none.
  - `workspace_dir` (string path, required): the working directory the agent runs in. Must exist and be writable. The runner sets the SDK's `cwd` to this path. Resolved relative to the config file per global-config-schema spec REQ-CONFIG-3.
  - `claude_cli_path` (string path): explicit path to the `claude` CLI. Default: search `PATH`.
  - `cancellation_grace_secs` (integer ≥ 1): seconds to wait for the SDK to shut down cleanly after `interrupt()` before hard-aborting. Default: derived from the global `cancellation_deadline_secs` (global-config-schema spec REQ-CONFIG-11) minus a small reserve; the runner enforces the global deadline regardless.
- REQ-CLAUDE-6: `workspace_dir` is the only required field in `backend_config`. All others have explicit defaults.
- REQ-CLAUDE-7: The override-allowed list (registered with the registry per backend-trait spec REQ-BACKEND-15) for per-intent frontmatter overrides:
  - `system_prompt`
  - `model`
  - `max_turns`
  - `permission_mode`
  All other fields (`workspace_dir`, `allowed_tools`, `mcp_servers`, `claude_cli_path`, `cancellation_grace_secs`) are NOT overridable per intent. An override on a non-allowed field is logged as a warning and ignored (global-config-schema spec REQ-CONFIG-23a).

### Workspace handling

- REQ-CLAUDE-8: `workspace_dir` is shared across all intents processed by the same backend instance (which is one instance per directory per backend-trait spec REQ-BACKEND-16). The backend does NOT clean, snapshot, or isolate the workspace between intents; agent-produced files persist. Operators who need per-intent isolation point each dir at a workspace they reset externally, or run separate dirs.
- REQ-CLAUDE-9: The backend never writes to the intent file or the response dir directly. Any artifacts the agent produces live in the workspace dir, not the response dir.

### Run lifecycle

- REQ-CLAUDE-10: For each `run` invocation, the backend:
  1. Constructs a fresh `ClaudeClient` from `ClaudeAgentOptions` derived from the resolved config (config + applied per-intent overrides).
  2. Calls `connect()`.
  3. Calls `query(prompt, None)` where `prompt` is the intent body (markdown after the closing `---` of frontmatter), passed verbatim.
  4. Iterates the `receive_response()` stream, mapping each `Message` to zero or more turns and sending them through the runner's sink (REQ-CLAUDE-15).
  5. On stream completion, captures the final `Message::Result` for token usage and timing.
  6. Closes the sink (per backend-trait spec REQ-BACKEND-4a).
  7. Calls `disconnect()`.
  8. Returns `Ok(RunSummary)`.
- REQ-CLAUDE-11: The `ClaudeClient` is per-`run`, not per-instance. Backend instance reuse (per backend-trait spec REQ-BACKEND-16) does not extend to the SDK client; each intent gets a fresh subprocess via the SDK. Backend-instance state across intents is limited to: configuration, cached factory state (e.g., the verified CLI path), and any cheap in-process resources.

### Message-to-turn mapping

- REQ-CLAUDE-12: SDK messages are mapped to the closed turn-kind set (backend-trait spec REQ-BACKEND-6) as follows. The cardinal rule: within any SDK message that carries multiple content blocks, blocks are emitted as turns in their original block order, regardless of block kind. Text and tool-use blocks in the same `Message::Assistant` interleave in the turn log as the SDK delivered them; the backend MUST NOT reorder, group-by-kind, or split-and-concatenate.
  - `Message::Assistant` containing `ContentBlock::Text` → one `Message { role: "assistant", text }` turn per non-empty text block. Empty text blocks are dropped.
  - `Message::Assistant` containing `ContentBlock::ToolUse` → one `ToolCall { id, name, arguments }` turn per tool-use block. `arguments` is the SDK's structured input value, JSON-serialized.
  - `Message::Assistant` containing both kinds → both kinds emitted in block order per the cardinal rule above.
  - `Message::User` containing `ContentBlock::ToolResult` → one `ToolResult { call_id, result, is_error }` turn per tool-result block. `result` is the SDK's structured result, JSON-serialized; if the SDK reports an error flag, `is_error` is true.
  - `Message::User` containing `ContentBlock::Text` → ignored (the user prompt is already known to the runner; the SDK echoing it back is not a useful turn).
  - `Message::System` → ignored at the turn level. System content is implementation noise from the SDK's perspective and does not belong in the response file's turn log.
  - `Message::Result` → consumed by the run lifecycle (REQ-CLAUDE-10 step 5), not emitted as a turn. Its fields populate `RunSummary` (REQ-CLAUDE-13).
  - Any other SDK message variant → ignored at the turn level. The backend logs a `debug`-level entry naming the variant so unmapped types surface during development; in production this is silent.
- REQ-CLAUDE-13: The `RunSummary` returned on success (backend-trait spec REQ-BACKEND-8) is populated from `Message::Result`:
  - `status`: `succeeded`.
  - `token_usage`: populated as `{ input, output, total: input + output }` only when the SDK reports both input and output token counts in `Message::Result`. If either is missing, `token_usage` is set to `None` (the entire field absent). Per backend-trait spec REQ-BACKEND-8, partial reporting is not supported.
  - `duration_ms`: backend-measured wall-clock duration of `run` (start of step 1 to start of step 8 in REQ-CLAUDE-10).

### Cancellation

- REQ-CLAUDE-14: On cancellation token trip, the backend:
  1. Stops accepting new SDK messages from the receive stream. Any sink send already awaiting backpressure (one outstanding `send` future) is allowed to complete; messages that the SDK has produced but the backend has not yet pulled from the receive stream are NOT pulled. "In-flight" specifically means "the single send future that may already be awaiting"; it does not authorize draining the SDK's buffer.
  2. Calls `client.interrupt()` and awaits up to `cancellation_grace_secs`.
  3. Calls `client.disconnect()` (best-effort; ignore errors).
  4. Closes the sink.
  5. Returns `BackendError { code: cancelled, duration_ms: <backend-measured ms from start of REQ-CLAUDE-10 step 1 to the cancellation point>, ... }`. The same `duration_ms` semantics apply to every other `BackendError` returned by this backend (REQ-CLAUDE-15 paths): backend-measured wall-clock from run start to the moment the error is constructed.
- REQ-CLAUDE-14a: Hard-abort cleanup caveat. If the runner's hard-abort enforcement (backend-trait spec REQ-BACKEND-11) fires because the grace window expired, the task running this backend is cancelled at whatever await point it currently holds. Rust's async runtime does NOT guarantee that `Drop` runs on values held across that await point; in particular, the `ClaudeClient`'s `Drop` handler may not execute and the `claude` subprocess may be left running. Implementers MUST treat subprocess cleanup as best-effort under hard-abort, and SHOULD prefer to honor the grace window cleanly within `interrupt()` rather than rely on `Drop`. Operators who observe orphan `claude` processes after a hard-abort should treat them as expected (not a bug) and use OS-level reaping if needed.

### Error classification

- REQ-CLAUDE-15: SDK or transport errors are classified into BackendError codes (backend-trait spec REQ-BACKEND-9):
  - SDK reports a missing API key, login required, or 401 from the upstream API → `auth`.
  - SDK reports network failure, timeout reaching Anthropic, or subprocess pipe broken → `transport`.
  - SDK reports an HTTP timeout that the SDK itself recognized as exceeded → `timeout`.
  - SDK reports a malformed message frame, schema violation, or unexpected protocol state → `protocol`.
  - Cancellation path → `cancelled` (REQ-CLAUDE-14).
  - Anything else (panic in the SDK, unknown error, factory probe failure after first dispatch) → `internal`.
- REQ-CLAUDE-16: `BackendError.message` carries a human-readable description suitable for the response file's frontmatter and Summary section. SDK error strings are passed through after applying a fixed redaction pass against the v1 secret-pattern set:
  - Anthropic-style API keys: regex `sk-ant-[A-Za-z0-9_-]{20,}` (case-sensitive prefix).
  - OAuth bearer tokens in error messages: regex `Bearer\s+[A-Za-z0-9._-]{20,}` (replacing the token portion only).
  - AWS-style access key IDs: regex `AKIA[0-9A-Z]{16}`.
  Each match is replaced with a literal `<redacted>` marker. The pattern list is compiled into the backend; it is not operator-configurable in v1. This is intentionally a minimum-viable redaction set, not a comprehensive scrub: operators MUST treat response-file error messages as semi-trusted, and the runner MUST NOT redirect raw SDK errors anywhere except through this pass.
- REQ-CLAUDE-16a: Adding to the v1 pattern set is an additive change permitted within the same `format_version` of the response file (response-format spec REQ-RESPONSE-23). New patterns may be added without coordination with operators or other backends.

### Logging and observability

- REQ-CLAUDE-17: The backend logs at `info` for run start/end (with intent id, dir name, duration, and final status), at `debug` for each mapped turn (kind + sequence), and at `warn` for unmapped SDK message variants encountered. Errors are logged at `error` with the BackendError code. All logs flow through the runner's structured log (parent spec REQ-RUNNER-25); the backend does not own its logging configuration.

## Exit Points

| Exit | Triggers When | Target |
|------|---------------|--------|
| Backend constructed | Dir worker starts; CLI probe succeeds | Backend instance held by dir worker |
| Backend rejected at startup | CLI probe fails or schema validation fails | Dir reported failed-to-start (parent spec REQ-RUNNER-6) |
| Run succeeded | SDK stream completes with `Message::Result` and no error | `Ok(RunSummary)` (backend-trait spec REQ-BACKEND-8) |
| Run failed (auth) | SDK reports missing/invalid credentials | `BackendError { code: auth }` |
| Run failed (transport/timeout) | SDK reports network or pipe failure | `BackendError { code: transport \| timeout }` |
| Run failed (protocol) | SDK reports malformed frame or unexpected state | `BackendError { code: protocol }` |
| Run cancelled | Cancellation token trips during run | `BackendError { code: cancelled }` (REQ-CLAUDE-14) |
| Run failed (internal) | Panic, unknown SDK error, or unexpected condition | `BackendError { code: internal }` |
| Backend dropped | Dir removed, service shutting down, dir config changed | SDK clients (if any) drop with their own teardown |

## Success Criteria

- [ ] An intent processed by this backend produces a response file whose turn log contains the assistant's textual replies, any tool calls the agent made, and the corresponding tool results, in the order the SDK delivered them.
- [ ] A run that completes normally has `status: succeeded` and a `token_usage` table in frontmatter populated from the SDK's `Message::Result`.
- [ ] A run interrupted via cancellation token returns within the configured grace window with `error_code: cancelled` and a partial turn log capturing turns emitted before interrupt.
- [ ] A misconfigured CLI path causes that directory to be reported as failed-to-start; other directories continue normally.
- [ ] An invalid `backend_config` (e.g., `max_turns: 0`, unknown field) is rejected at config load by JSON Schema validation before `run` is invoked.
- [ ] A per-intent frontmatter override on `system_prompt`, `model`, `max_turns`, or `permission_mode` is applied for that intent only and reverts on the next intent.
- [ ] A per-intent frontmatter override on `workspace_dir` (or any other non-allowed field) is logged as a warning and ignored; the intent processes with the directory's configured value.
- [ ] An unmapped SDK message variant (a future SDK addition) does not crash the backend; it is logged and skipped.
- [ ] A run during which the host's network drops mid-stream resolves to `error_code: transport` and a partial turn log up to the failure point.
- [ ] An expired or missing API auth on the underlying CLI resolves to `error_code: auth` with a message that does not include the auth value itself.
- [ ] Tool calls and tool results round-trip through the response file: the JSON value of `arguments` and `result` matches what the SDK delivered, with no lossy summarization.
- [ ] Files written by the agent into `workspace_dir` during one intent are visible to the next intent processed by the same dir. The backend does not clean, snapshot, or reset the workspace between intents (REQ-CLAUDE-8). Verified by a fixture that writes a marker file in intent N and reads it back in intent N+1.
- [ ] An SDK error message containing a string matching one of the v1 secret patterns (REQ-CLAUDE-16) is redacted in the response file's `error_message` and Summary; an error message containing no matching pattern passes through verbatim.

## AI Validation

**Defaults** (apply unless overridden):
- Unit tests with the SDK's transport injection point: a `Box<dyn Transport>` fake (the SDK exposes `ClaudeClient::with_transport`) drives scripted message sequences.
- 90%+ coverage on the message-to-turn mapper, error classifier, and cancellation path.
- Code review by fresh-context sub-agent.

**Custom**:
- A `FakeClaudeTransport` test fixture replays scripted SDK message streams: assistant text, tool use, tool result, system, and result messages in arbitrary order; assert the produced turn log matches the documented mapping (REQ-CLAUDE-12).
- A cancellation test trips the cancellation token mid-stream and asserts: `interrupt()` was called on the SDK client, the run resolves to `cancelled` within the grace window, and the partial turn log contains exactly the turns emitted before the interrupt point.
- An error-classification test injects each SDK error variant (auth, network, timeout, protocol, panic) and asserts the BackendError code is the documented one (REQ-CLAUDE-15).
- A redaction test injects an SDK error message containing a fake secret pattern and asserts the BackendError message has it redacted.
- A round-trip test for tool calls and results: scripted tool_use/tool_result blocks produce JSON in the response file's turn log byte-identical to the inputs (modulo serialization-equivalent reordering of object keys, which the test should normalize).
- An override-application test sets `system_prompt` in `backend_config`, overrides it in intent frontmatter, asserts the SDK options passed to `ClaudeClient::new` reflect the override, and asserts the next intent (no override) reverts to the dir-level value.
- A real-CLI integration test (gated behind a feature flag or env var so CI without `claude` installed skips it): runs a single trivial intent against a real `claude` CLI to confirm the SDK and CLI paths agree at the version pinned at integration time. This is the only test that touches the network.

## Constraints

- Rust + tokio. Uses the `claude-agent-sdk-rs` crate (community, version pinned in `Cargo.toml`).
- The `claude` CLI must be installed and authenticated on the host. The runner does not bundle, install, or authenticate the CLI.
- The SDK's subprocess model means each `run` spawns a `claude` subprocess. Per-dir serial workers (parent spec REQ-RUNNER-19) bound concurrent subprocesses to one per dir.
- This backend does NOT support hot-reload of `claude_cli_path` or `workspace_dir` without rebuild. A change to either causes the runner to drain and rebuild the dir's backend instance per global-config-schema spec REQ-CONFIG-21 (the `backend_config` change rule).
- API keys and other auth never appear in config, logs, or response files. Auth lives entirely inside the `claude` CLI's own state (login session or env var).
- This spec does not constrain the JSON shape of `arguments` or `result` beyond "valid JSON value as the SDK delivered." Tool authors and MCP server authors own those shapes.
- `mcp_servers` configuration shape is whatever the SDK accepts; this spec does not govern it. Operators who change MCP server config edit the global config and let the dir's backend rebuild apply it.

## Context

Resolves the [STUB: claude-sdk-backend] referenced by parent specs commission-runner-service (REQ-RUNNER-14) and backend-trait (registry illustration in REQ-BACKEND-13).

This spec depends on:
- backend-trait spec REQ-BACKEND-1..20 (full trait contract).
- commission-runner-service spec REQ-RUNNER-6 (failed-dir isolation), REQ-RUNNER-19 (per-dir serial workers), REQ-RUNNER-25 (logging).
- global-config-schema spec REQ-CONFIG-3 (path resolution), REQ-CONFIG-5/6 (strict validation, additive evolution), REQ-CONFIG-11 (cancellation default), REQ-CONFIG-21 (backend rebuild on config change).
- response-format spec REQ-RESPONSE-7 (token_usage absent vs zero), REQ-RESPONSE-9 (turn JSONL shape).

External dependencies introduced by this spec:
- `claude-agent-sdk-rs` Rust crate (community).
- `claude` CLI binary on the host.

Stubs spawned by this spec:
- None. With this spec, the full set of contract specs for the commission-runner is closed.
