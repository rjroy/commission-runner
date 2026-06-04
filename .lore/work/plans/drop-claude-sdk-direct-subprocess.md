---
title: "Implementation plan: drop claude-agent-sdk-rs, replace with direct CLI subprocess"
date: 2026-05-19
status: approved
tags: [plan, security, supply-chain, claude, subprocess, refactor]
modules: [claude-sdk-backend]
related:
  - .lore/work/specs/claude-sdk-backend.md
  - .lore/work/audits/claude-sdk-backend.md
  - .lore/work/notes/claude-sdk-backend.md
  - .lore/work/specs/pi-rpc-backend.md
---

# Plan: Drop claude-agent-sdk-rs, Replace with Direct CLI Subprocess

## Goal

Remove the `claude-agent-sdk-rs` third-party dependency from `Cargo.toml` and replace the
`src/backend/claude_sdk/` implementation with direct `tokio::process::Command` subprocess
management. The replacement must satisfy all existing REQ-CLAUDE-* requirements. The supply-chain
advisory RUSTSEC-2024-0436 (`paste`, unmaintained, transitive dep of the SDK) must disappear
completely without a `--ignore` flag or `audit.toml` suppression.

The REQ-CLAUDE-* spec does not change. Only the implementation layer underneath changes.

## Protocol and Wire Format (Pre-Research)

These facts were verified before writing this plan and must inform implementation directly.

**CLI invocation:**
```
<cli_path> \
  --print \
  --output-format stream-json \
  --verbose \
  [--system-prompt "<text>"]     # REQ-CLAUDE-5, if set
  [--model <name>]               # REQ-CLAUDE-6, if set
  [--max-turns <n>]              # REQ-CLAUDE-9, if set
  [--permission-mode <mode>]     # REQ-CLAUDE-8: default|acceptEdits|plan|bypassPermissions
  [--allowed-tools <csv>]        # REQ-CLAUDE-7, if set
```
Working directory is set via `Command::current_dir(workspace_dir)` — not a CLI flag.
Prompt is written to stdin as plain text; stdin is closed after writing.
`--verbose` is required when using `--output-format stream-json` (CLI rejects without it).

**JSONL event stream (stdout, one JSON object per line):**

| `type` field      | Action                                              |
|-------------------|-----------------------------------------------------|
| `system`          | Ignore                                              |
| `rate_limit_event`| Ignore                                              |
| `assistant`       | Parse `message.content[]` blocks → emit Turns       |
| `user`            | Parse content blocks for `tool_result` → emit Turns |
| `result`          | Extract usage; signal end (success or error)        |

Content block mapping within `assistant` message:
- `{"type":"text","text":"..."}` → `Turn::Message`
- `{"type":"tool_use","id":"...","name":"...","input":{...}}` → `Turn::ToolCall`
- `{"type":"thinking",...}` → ignored (warn)
- `{"type":"image",...}` → ignored (warn)

Content block mapping within `user` message:
- `{"type":"tool_result","tool_use_id":"...","content":"...","is_error":bool}` → `Turn::ToolResult`

Token usage from `result` event:
```json
{
  "type": "result",
  "is_error": false,
  "usage": { "input_tokens": N, "output_tokens": N, ... }
}
```
Use `result.usage.input_tokens` and `result.usage.output_tokens` directly as `u64`.

**Cancellation (REQ-CLAUDE-14):**
1. When `CancellationToken` fires, stop pulling from the stdout stream.
2. Send `SIGTERM` to the subprocess (Unix; Windows: `TerminateProcess`).
3. Wait `grace` seconds for it to exit cleanly.
4. If still running after grace, send `SIGKILL`.
5. Return `BackendError { code: Cancelled, ... }`.

`SIGTERM` replaces the SDK's `client.interrupt()`. The subprocess handles it as a graceful stop.

## Codebase Context

**Pattern to follow:** `src/backend/pi_rpc/` is the direct blueprint. It already uses
`tokio::process::Command`, a `PiRpcTransport` trait for testability, `tokio::select! biased`
cancellation, and the same error/redaction pattern. Read it before implementing.

**Files that change:**
- `Cargo.toml` — remove `claude-agent-sdk-rs`; remove `anyhow` from `[dev-dependencies]`
- `Cargo.lock` — updated automatically; verify `paste` is gone
- `audit.toml` — remove the RUSTSEC-2024-0436 suppression block
- `CLAUDE.md` — remove the suppression documentation bullet
- `src/backend/claude_sdk/config.rs` — remove SDK imports; add standalone `PermissionMode` enum
- `src/backend/claude_sdk/error.rs` — replace `classify(err: &ClaudeError, ...)` with
  `classify(kind: ClaudeErrorKind, message: &str, ...)` based on subprocess outcome
- `src/backend/claude_sdk/factory.rs` — remove `build_claude_agent_options()`; factory probe
  barely changes (already uses `tokio::process::Command` for `--version`)
- `src/backend/claude_sdk/runner.rs` — major rewrite: replace `ClaudeRunner` trait (SDK-typed)
  with `ClaudeTransport` trait (Value-stream + stdin + kill/wait, mirrors `PiRpcTransport`)
- `src/backend/claude_sdk/mapper.rs` — major rewrite: replace `map_message(&Message)` with
  `map_event(&serde_json::Value)`
- `src/backend/claude_sdk/mod.rs` — update imports and module doc
- `tests/claude_sdk_cli.rs` — update integration test to remove SDK-specific assertions

**Files that do NOT change:**
- `src/backend/mod.rs`, `src/backend/registry.rs` — backend trait and registration unchanged
- All other backends — no cross-module impact

## Implementation Steps

### Step 1: Remove the SDK dependency from Cargo.toml

**Files:** `Cargo.toml`
**Expertise:** none

Remove the `claude-agent-sdk-rs = "=0.6.4"` line. Remove `anyhow = "1"` from
`[dev-dependencies]` (it was only there to construct `ClaudeError::Other(anyhow::Error)` values
in tests). Run `cargo build` — it will fail at SDK import sites, which is expected. That failure
list drives Steps 3-8.

Do not run `cargo test` yet. The build must compile first.

### Step 2: Clean up the warning suppression infrastructure

**Files:** `audit.toml`, `CLAUDE.md`
**Expertise:** none

In `audit.toml`, remove the entire `"RUSTSEC-2024-0436"` entry and its comment block. If the
`[advisories]` section becomes empty (`ignore = []`), leave the section header in place so the
structure is clear for future use.

In `CLAUDE.md`, remove the bullet documenting the suppression (`- RUSTSEC-2024-0436 ...`).
Update the `cargo audit` gate comment if it references the `--ignore` flag for this advisory.

Run `cargo audit` at the end of this step. It must report zero warnings.

### Step 3: Add standalone PermissionMode to config.rs

**Files:** `src/backend/claude_sdk/config.rs`
**Addresses:** REQ-CLAUDE-8
**Expertise:** none

The SDK supplied its own `PermissionMode` enum (camelCase variants: `Default`, `AcceptEdits`,
`Plan`, `BypassPermissions`). Replace it with a local enum using the same snake_case wire format
already in use in `ClaudeBackendConfig`:

```rust
#[derive(Debug, Clone, Copy, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub(super) enum PermissionMode {
    #[default]
    Default,
    AcceptEdits,
    Plan,
    BypassPermissions,
}
```

Add a `fn as_cli_flag(self) -> &'static str` method that maps variants to the CLI's expected
strings (`"default"`, `"acceptEdits"`, `"plan"`, `"bypassPermissions"`).

Remove all SDK imports (`use claude_agent_sdk_rs::...`) from this file. The `schema()` function
and `ClaudeBackendConfig` struct do not change.

### Step 4: Define ClaudeTransport trait and RealClaudeTransport in runner.rs

**Files:** `src/backend/claude_sdk/runner.rs`
**Addresses:** REQ-CLAUDE-11, REQ-CLAUDE-14, testability seam
**Expertise:** none

Replace the `ClaudeRunner` trait (which used SDK types) with a `ClaudeTransport` trait modelled
directly on `PiRpcTransport`:

```rust
#[async_trait]
trait ClaudeTransport: Send {
    fn take_event_stream(&mut self) -> BoxStream<'static, Result<serde_json::Value, io::Error>>;
    async fn send_prompt(&mut self, prompt: &str) -> Result<(), io::Error>;
    async fn close_stdin(&mut self);
    async fn kill(&mut self);
    async fn wait_exit(&mut self, timeout: Duration) -> bool;
}
```

`take_event_stream()` is called once and returns an `'static` stream (same trick as Pi RPC, breaks
the borrow-checker issue with mutable `self` in the event loop).

`RealClaudeTransport` spawns the subprocess in `new(config, cli_path)`:
- `tokio::process::Command::new(&cli_path).args(build_subprocess_args(&config))...`
- `.current_dir(&config.workspace_dir).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?`
- Stderr is collected in a background task (capped at 1024 bytes, same as Pi RPC) for diagnostics.
- Stdout is wrapped into a JSONL stream: `BufReader::new(stdout)` + `lines()` + `stream::unfold`
  parsing each non-empty line via `serde_json::from_str`.

`send_prompt()` writes the prompt string followed by `\n` to stdin, then returns. Stdin is not
closed here — `close_stdin()` is called explicitly after the prompt is delivered, matching how
the CLI expects EOF to know input is complete.

`kill()` is a pure hard kill — it sends SIGKILL only and returns immediately. It is the last
resort, called only after `wait_exit(grace)` has timed out. Do NOT build a SIGTERM+sleep sequence
inside `kill()`. The SIGTERM + wait + SIGKILL three-step sequence belongs in `run_lifecycle`'s
cancel arm (Step 6), not here.

`wait_exit(timeout)` calls `tokio::time::timeout(timeout, child.wait())` and returns `true` if
the child exited in time.

### Step 5: Rewrite build_subprocess_args

**Files:** `src/backend/claude_sdk/runner.rs` (or `factory.rs` — wherever it logically fits)
**Addresses:** REQ-CLAUDE-4, REQ-CLAUDE-5, REQ-CLAUDE-6, REQ-CLAUDE-7, REQ-CLAUDE-8, REQ-CLAUDE-9
**Expertise:** none

Replace `build_claude_agent_options()` with `build_subprocess_args(config: &ResolvedClaudeConfig)
-> Vec<OsString>` that produces the argument list for the subprocess spawn:

Always present:
- `--print`
- `--output-format`, `stream-json`
- `--verbose`
- `--permission-mode`, `config.permission_mode.as_cli_flag()`

Conditionally present (when `Some` or non-empty):
- `--system-prompt`, `<text>` — REQ-CLAUDE-5
- `--model`, `<name>` — REQ-CLAUDE-6
- `--allowed-tools`, `<comma-joined>` — REQ-CLAUDE-7 (skip if empty)
- `--max-turns`, `<n>` — REQ-CLAUDE-9 (skip if None)

`mcp_servers` from config: now returns `BackendError::Internal` as before (the CLI flag
`--mcp-config` exists but adding MCP server support is a separate feature, not part of this
plan). Document this clearly in the code.

### Step 6: Rewrite run_lifecycle in runner.rs

**Files:** `src/backend/claude_sdk/runner.rs`
**Addresses:** REQ-CLAUDE-10, REQ-CLAUDE-12, REQ-CLAUDE-13, REQ-CLAUDE-14
**Expertise:** none

Replace the existing `run_lifecycle` with a version modelled on Pi RPC's:

```
1. spawn RealClaudeTransport (or accept FakeClaudeTransport in tests)
2. send_prompt(intent.body)
3. close_stdin()
4. take_event_stream() → owned BoxStream
5. event loop with `tokio::select! biased`:
   - cancel arm:
       a. drop stream (stop reading events)
       b. send SIGTERM to subprocess (cooperative stop)
       c. wait_exit(grace) — if subprocess exits cleanly, done
       d. if still running after grace, call kill() (SIGKILL)
       e. drop sink, return Cancelled error
   - stream arm: receive next event, call mapper.map_event(), send turns to sink
6. on MapperOutput::ResultEnd { usage } → break loop
7. post-loop: drop sink, wait_exit(5s), kill if still running, return Ok(RunSummary)
```

REQ-CLAUDE-10 maps to the subprocess lifecycle as follows: "connect" = spawn subprocess
(Step 1); "query" = send_prompt + close_stdin (Steps 2-3); "receive_response" = take_event_stream
(Step 4); "disconnect" = wait_exit + optional kill (Step 7). No explicit disconnect call to the
subprocess is needed; stdout EOF signals completion.

The `tokio::select! biased` pattern must cancel before pulling the next event (prevents one extra
message from being read after cancellation fires). This is the lesson from the original
implementation notes.

`compute_grace()` and `elapsed_ms()` carry over unchanged.

### Step 7: Rewrite mapper.rs

**Files:** `src/backend/claude_sdk/mapper.rs`
**Addresses:** REQ-CLAUDE-12, REQ-CLAUDE-13
**Expertise:** none

Replace `map_message(msg: &Message) -> Vec<Turn>` with `map_event(event: &Value) -> MapperOutput`
where `MapperOutput` is an enum:

```rust
enum MapperOutput {
    Turns(Vec<Turn>),
    ResultEnd { input_tokens: Option<u64>, output_tokens: Option<u64> },
    ResultError { message: String },
    Ignored,
}
```

Mapping rules (match on `event["type"].as_str()`):

`"assistant"`:
- Iterate `event["message"]["content"]` array
- `"text"` block → `Turn::Message { text: block["text"] }`
- `"tool_use"` block → `Turn::ToolCall { id, name, input }`
- `"thinking"` → warn and ignore
- `"image"` → warn and ignore
- Preserve block order (REQ-CLAUDE-12)

`"user"`:
- Iterate `event["message"]["content"]` array (same nesting as assistant — verified against live
  CLI output; the field is NOT `event["content"]`)
- `"tool_result"` block → `Turn::ToolResult { tool_use_id, content, is_error }`
- Others → ignore

`"result"`:
- `is_error: true` → `MapperOutput::ResultError { message: event["result"].as_str().unwrap_or("unknown error").to_owned() }`
  (The CLI may omit the `result` field on error; always provide a fallback string.)
- `is_error: false` → extract `usage.input_tokens` / `usage.output_tokens` as `u64`,
  return `MapperOutput::ResultEnd { ... }`

`"system"`, `"rate_limit_event"`, `"stream_event"` → `Ignored`

Unknown types → warn and return `Ignored` (same pattern as current `warn_unmapped()`).

Token extraction: `event["usage"]["input_tokens"].as_u64()` / `["output_tokens"].as_u64()`.
No nesting or custom deserialization needed — the field names are direct.

### Step 8: Rewrite error classification in error.rs

**Files:** `src/backend/claude_sdk/error.rs`
**Addresses:** REQ-CLAUDE-15, REQ-CLAUDE-16
**Expertise:** none

Replace `classify(err: &ClaudeError, start: Instant) -> BackendError` with a set of narrower
constructors that match what `run_lifecycle` actually produces:

```rust
pub(super) enum ClaudeErrorKind {
    SpawnFailed,           // tokio::process::Command::spawn() returned Err
    StdinWriteFailed,      // send_prompt returned Err
    StdoutClosedEarly,     // stream ended before ResultEnd
    MalformedJson,         // serde_json::from_str failed on a line
    ResultError,           // type:result with is_error:true
    SinkClosed,            // TurnSink::send returned Err
}

pub(super) fn classify(kind: ClaudeErrorKind, message: &str, start: Instant) -> BackendError
```

Auth detection still runs first (substring match against the existing `AUTH_SIGNALS` set). If an
auth signal is found, override to `BackendErrorCode::Auth`.

Classification table (when no auth signal):
- `SpawnFailed` → `Internal`, not retryable
- `StdinWriteFailed` → `Transport`, retryable
- `StdoutClosedEarly` → `Transport`, retryable
- `MalformedJson` → `Protocol`, not retryable
- `ResultError` → `Internal`, not retryable (or `Auth` if signal detected)
- `SinkClosed` → `Protocol`, not retryable

`redact_secrets()` carries over completely unchanged. The two-pass regex redaction is correct and
has tests; do not touch it.

### Step 9: Update factory.rs and mod.rs

**Files:** `src/backend/claude_sdk/factory.rs`, `src/backend/claude_sdk/mod.rs`
**Expertise:** none

**factory.rs:**
- Remove `build_claude_agent_options()` — args are now built in runner.rs.
- The version probe already uses `tokio::process::Command` directly — it does not change.
- The workspace writability check does not change.
- Remove all SDK imports.

**mod.rs:**
- Remove all `use claude_agent_sdk_rs::...` import lines.
- Update module doc comment: remove the "wraps claude-agent-sdk-rs" wording, replace with
  "spawns the claude CLI directly via tokio::process::Command".
- The REQ-CLAUDE-14a orphan-subprocess caveat remains valid — keep it.

### Step 10: Add FakeClaudeTransport and rewrite tests

**Files:** `src/backend/claude_sdk/runner.rs`, `tests/claude_sdk_cli.rs`
**Addresses:** all unit test coverage, REQ-CLAUDE-15 redaction tests
**Expertise:** none

`FakeClaudeTransport` (behind `test-fixtures` feature, same as before):
- Stores a `Vec<Result<Value, io::Error>>` of scripted events.
- `take_event_stream()` drains the vec into a `stream::iter`.
- `send_prompt()` records the prompt string for assertion.
- `close_stdin()`, `kill()`, `wait_exit()` are no-ops that record call counts.
- `with_pause_after(n)` uses a `tokio::sync::Notify` gate (not a sleep) to pause the stream
  mid-delivery. The test calls `notify_one()` after the cancel token fires to release the stream.
  This is the same mechanism as the existing `FakeClaudeRunner` and the Pi RPC fake — use a
  Notify, not a sleep.

Unit tests the fake must cover:
- Normal message → turns mapping (assert prompt recorded, assert close_stdin called)
- ToolCall / ToolResult block ordering (REQ-CLAUDE-12): scripted assistant event with
  text+tool_use blocks in order; assert turns arrive in same order
- Override-application (spec AI Validation): resolved config with `system_prompt=OVERRIDE` →
  assert `build_subprocess_args()` contains `--system-prompt OVERRIDE`; next run with no override
  → assert base value restored
- Tool-call round-trip (spec AI Validation): scripted `tool_use` block with `input: {...}` →
  assert `Turn::ToolCall.input` is byte-identical to the input JSON
- Token usage extraction from `result` event (REQ-CLAUDE-13)
- Cancellation mid-stream (REQ-CLAUDE-14): pause after N events via Notify gate, fire cancel
  token, release Notify, assert `Cancelled` error, assert `kill()` call count = 1
- `StdoutClosedEarly` → `Transport` error (stream ends without `result` event)
- `MalformedJson` → `Protocol` error (inject `Err(io::Error::from(io::ErrorKind::InvalidData))`)
- Auth signal in error text → `Auth` error (assert retryable=false)
- Secret redaction on error messages (REQ-CLAUDE-16): assert known secret patterns do not appear
  in `BackendError.message`

`SpawnFailed` cannot be injected through `FakeClaudeTransport` because it happens before the
transport exists. Test it via `Backend::run()` with an invalid CLI path (the existing
`run_returns_internal_when_resolved_config_is_invalid` test pattern). Do not add
`SpawnFailed` to the fake's scripted event set.

`tests/claude_sdk_cli.rs` (integration test):
- Remove any assertions that referenced SDK-specific types (`ClaudeError`, `Message`).
- The overall structure (gated on `RUN_CLAUDE_INTEGRATION`, early-exit if no `claude` binary)
  does not change.

### Step 11: Verify and clean up

**Files:** all modified files
**Expertise:** none

Run the full CI gate:
```bash
cargo fmt --all -- --check
cargo clippy --all-targets --all-features -- -D warnings
cargo build --all-features --locked
cargo test --all-features --locked
cargo audit --deny warnings
```

Verify that `cargo audit` reports zero warnings (no `--ignore` flag needed).

Verify that `paste` no longer appears in `cargo tree`:
```bash
cargo tree | grep paste
```
Expected: no output.

### Step 12: Validate against spec

Launch a sub-agent that reads `.lore/work/specs/claude-sdk-backend.md` and the modified source
files in `src/backend/claude_sdk/`, then flags any REQ-CLAUDE-* requirement not met by the new
implementation. Pay special attention to REQ-CLAUDE-12 (block ordering), REQ-CLAUDE-14
(cancellation grace window), and REQ-CLAUDE-16 (secret redaction). This step is not optional.

## Delegation Guide

Steps requiring specialized expertise: none. This is a mechanical substitution guided by a known
wire protocol and an existing pattern (Pi RPC).

Points where sub-agents help:
- **Step 4 + 6 together** (transport trait + lifecycle) are the largest single chunk. Delegate to
  one implementation agent with the Pi RPC runner as reference material.
- **Step 7** (mapper) is independent of Steps 4-6 once the `MapperOutput` enum is defined. Can be
  parallelized if needed.
- **Step 12** (validation) must run after all code is in place. Use `plan-reviewer` or a
  fresh-context agent with the spec.

## Open Questions

- **REQ-CLAUDE-15 `timeout` code:** The spec names a `timeout` error code. The SDK implementation
  never produced it (no `Timeout` variant in `ClaudeError`), and this plan also does not produce
  it. The subprocess approach would be the right place to add it (wrap the event loop in
  `tokio::time::timeout`), but that is a follow-on. Implementers should add a `// TODO: timeout
  code not yet produced` comment near `ClaudeErrorKind` so the gap is findable.

- **MCP servers via `--mcp-config`:** The CLI now supports `--mcp-config <json-or-path>`.
  Lifting the current `BackendError::Internal` for `mcp_servers` into actual support is a
  follow-on feature, not part of this plan. Note in code so it is findable.

- **Windows cancellation:** `kill()` in Step 4 uses SIGTERM/SIGKILL (Unix). If Windows support
  is ever needed, the transport layer isolates this to one place. Not a concern for current
  deployment targets.

- **`--no-session-persistence`:** The Pi RPC backend uses `--no-session` to prevent subprocess
  sessions from being saved. The equivalent for claude is `--no-session-persistence`. Consider
  adding this flag to avoid accumulating session files in the workspace dir. Non-blocking for
  this plan but worth noting.
