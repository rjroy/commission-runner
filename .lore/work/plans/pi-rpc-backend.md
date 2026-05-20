---
title: "Implementation plan: Pi RPC Backend"
date: 2026-05-13
status: executed
tags: [plan, backend, pi, rpc, subprocess, rust]
modules: [commission-runner]
related:
  - .lore/work/specs/pi-rpc-backend.md
  - .lore/work/specs/backend-trait.md
  - .lore/work/plans/claude-sdk-backend.md
---

# Plan: Pi RPC Backend

## Spec Reference

**Spec**: `.lore/work/specs/pi-rpc-backend.md`

Requirements addressed:
- REQ-PI-RPC-1..2: Identity, selector, schema → Steps 1, 6
- REQ-PI-RPC-3..4: Runtime dependency, factory probe → Step 4
- REQ-PI-RPC-5..7: Config block, required fields, override-allowed → Step 1
- REQ-PI-RPC-8..9: Working directory handling → Step 4
- REQ-PI-RPC-10..10b: Subprocess lifecycle, single prompt, --no-session → Step 5
- REQ-PI-RPC-11..12: Event-to-turn mapping, ordering invariant → Step 3
- REQ-PI-RPC-13: Token usage extraction from agent_end → Step 5
- REQ-PI-RPC-14..14a: Cancellation, grace window, hard-abort caveat → Step 5
- REQ-PI-RPC-15..16a: Error classification, auth detection, redaction → Step 2
- REQ-PI-RPC-17: Logging → Steps 4, 5

## Codebase Context

**Existing pattern:** `src/backend/claude_sdk/` is the canonical backend implementation. Every convention here mirrors it. Read it before writing any pi-rpc code.

**Registry wiring:** `default_with_backends()` in `src/backend/registry.rs` currently calls `crate::backend::claude_sdk::register(&mut r)`. Step 6 adds the pi-rpc call alongside it.

**No new Rust crate dependencies.** All required crates are already in `Cargo.toml`:
- `tokio` (with `process` feature) — subprocess spawn, stdin/stdout I/O, timeouts
- `which` — CLI path resolution at factory time
- `regex` — redaction patterns
- `async-trait`, `futures`, `serde_json`, `chrono`, `tracing`, `thiserror` — all in use already
- `async-stream` (dev-dep) — fake transport stream scripting

**Test pattern:** The claude-sdk runner uses a `ClaudeRunner` trait to inject a fake. Pi-rpc uses a `PiRpcTransport` trait for the same purpose. The fake lives in the `#[cfg(test)]` block inside `runner.rs`.

**Feature gating:** Production types need no feature gate. Tests that need fake infrastructure live in `#[cfg(test)]` inside the module. The `test-fixtures` feature gate applies only to `FakeBackend` in `src/backend/fake.rs` — not to per-backend fakes, which live in their own `#[cfg(test)]` blocks.

**lib.rs public surface:** `src/lib.rs` declares `pub mod backend;`. The pi-rpc submodule is visible to integration tests through `commission_runner::backend::pi_rpc`. No change to `lib.rs` is needed; add `pub mod pi_rpc;` to `src/backend/mod.rs`.

**Integration test pattern:** `tests/claude_sdk_cli.rs` is the template for `tests/pi_rpc_cli.rs`. The gate is `RUN_PI_INTEGRATION` env var (not `#[ignore]`). `spawn_blocking` wraps the factory's `block_on` call.

## Implementation Steps

### Step 1: Config module

**Files**: `src/backend/pi_rpc/mod.rs` (skeleton), `src/backend/pi_rpc/config.rs`, `src/backend/mod.rs`
**Addresses**: REQ-PI-RPC-1, REQ-PI-RPC-2, REQ-PI-RPC-5, REQ-PI-RPC-6, REQ-PI-RPC-7

Create `src/backend/pi_rpc/` directory with two files.

`config.rs`:
- `PiRpcBackendConfig` struct with all fields from REQ-PI-RPC-5: `working_dir: PathBuf` (required), `model: Option<String>`, `provider: Option<String>`, `system_prompt: Option<String>`, `append_system_prompt: Option<String>`, `thinking: Option<ThinkingLevel>`, `tools: Option<Vec<String>>`, `no_context_files: bool` (default false), `pi_cli_path: Option<PathBuf>`, `cancellation_grace_secs: Option<u32>`.
- `ThinkingLevel` enum: `Off`, `Minimal`, `Low`, `Medium`, `High`, `Xhigh`. Annotate with `#[serde(rename_all = "snake_case")]` so wire values are `"off"`, `"minimal"`, ..., `"xhigh"`.
- `OVERRIDE_ALLOWED: &[&str]` const with `["system_prompt", "append_system_prompt", "model", "provider", "thinking"]`.
- `pub fn schema() -> serde_json::Value` returning the JSON Schema. Match the claude-sdk pattern: `additionalProperties: false`, `required: ["working_dir"]`. `thinking` enum schema lists the six snake_case string values. `tools` is `["array", "null"]` with `items.type == "string"`.
- Unit tests: minimal config deserializes with defaults, schema rejects unknown fields, schema rejects invalid `thinking` value, `OVERRIDE_ALLOWED` matches spec, `no_context_files` defaults to false.

`mod.rs` (Step 1 skeleton — only declares the module that exists after this step):
```rust
pub mod config;
// pub mod error;   // added in Step 2
// pub mod mapper;  // added in Step 3
// pub mod factory; // added in Step 4
// pub mod runner;  // added in Step 5
use std::path::PathBuf;
use crate::backend::{BackendEntry, Registry, RegistryError};
pub use config::{schema as config_schema, PiRpcBackendConfig, OVERRIDE_ALLOWED};
pub struct PiBackend { pub config: PiRpcBackendConfig, pub cli_path: PathBuf, pub cli_version: String }
pub fn register(registry: &mut Registry) -> Result<(), RegistryError> { todo!() }
```
Each subsequent step uncomments its `pub mod` line. This keeps the module compiling at every intermediate checkpoint.

`src/backend/mod.rs`: add `pub mod pi_rpc;` alongside the existing `pub mod claude_sdk;`.

### Step 2: Error classification and redaction

**Files**: `src/backend/pi_rpc/error.rs`
**Addresses**: REQ-PI-RPC-15, REQ-PI-RPC-16, REQ-PI-RPC-16a

Mirror `src/backend/claude_sdk/error.rs` exactly in structure.

- `AUTH_SIGNALS: &[&str]` — same set as REQ-PI-RPC-15: `["401", "unauthorized", "api key", "login", "authenticate"]`. Identical to the claude-sdk set; both specs intend the same signals. Do NOT import from claude_sdk; copy. Two callers is not a reason to centralize; the comment should say "identical to REQ-CLAUDE-16's v1 set per REQ-PI-RPC-16."
- `FULL_MATCH_RE: LazyLock<Regex>` — same patterns: `sk-ant-[A-Za-z0-9_-]{20,}` and `AKIA[0-9A-Z]{16}`.
- `BEARER_RE: LazyLock<Regex>` — same pattern: `(?P<prefix>Bearer\s+)[A-Za-z0-9._-]{20,}`.
- `pub fn redact_secrets(input: &str) -> String` — same two-pass implementation.
- `pub fn classify(error_text: &str, code_hint: PiErrorKind, start: Instant) -> BackendError` — takes the error text and a hint from the caller (since we don't have SDK typed errors; we classify from text). `has_auth_signal` runs first. `PiErrorKind` is `pub(super)` (visible within the `pi_rpc` module; `runner.rs` constructs variants at each classification site): `AgentError`, `RetryExhausted`, `StdoutClosed`, `MalformedJson`, `SpawnFailed`, `StdinWriteFailed`.
- `pub(super) fn elapsed_ms(start: Instant) -> u64` — same clamp as claude-sdk.

Unit tests: mirror claude-sdk's tests for redaction (api key, AWS key, bearer token, multi-match, passthrough, short token not redacted) plus classification tests for each `PiErrorKind` with and without auth signals.

### Step 3: Event-to-turn mapper

**Files**: `src/backend/pi_rpc/mapper.rs`
**Addresses**: REQ-PI-RPC-11, REQ-PI-RPC-12

Unlike the claude-sdk mapper (a pure function), this is a stateful struct because text arrives as deltas.

`pub struct EventMapper` with field `text_buffers: HashMap<u64, String>` (keyed on `contentIndex`).

`pub fn new() -> Self`.

`pub fn process_event(&mut self, event: &serde_json::Value) -> MapperOutput`.

`pub enum MapperOutput`:
- `Turns(Vec<Turn>)` — zero or more turns to emit.
- `AgentEnd { messages: serde_json::Value }` — stream complete; caller extracts token usage.
- `AgentError { message: String }` — agent-level error; caller classifies.
- `RetryFailed { final_error: String }` — `auto_retry_end.success: false`.
- `Ignored` — event consumed, no output.

Event dispatch inside `process_event`:
- Top-level `type` field drives the outer match. Unknown type → `Ignored` + `warn!`.
- `"message_update"`: match `assistantMessageEvent.type`:
  - `"text_delta"`: accumulate `delta` at `contentIndex` key; return `Turns(vec![])`.
  - `"text_end"`: take + remove buffer at `contentIndex`; if non-empty emit `Turn::Message { role: Assistant, text }`. Return `Turns(...)`.
  - `"toolcall_end"`: extract `toolCall.{id, name, arguments}`; return `Turns(vec![Turn::ToolCall{...}])`.
  - `"error"` with `reason == "error"`: return `AgentError { message }`.
  - `"error"` with `reason == "aborted"`: return `Ignored` (cancellation path handles it).
  - `"text_start"`, `"thinking_start"`, `"thinking_delta"`, `"thinking_end"`, `"toolcall_delta"`, `"start"`, `"done"`: explicitly `Ignored`, no log. These are known-intentional no-ops (REQ-PI-RPC-11); do NOT fall through to the warn branch.
  - anything else: `Ignored` + `warn!` with `variant` field. This catches future unknown inner types.
- `"tool_execution_end"`: extract `toolCallId`, `result` (full object), `isError`; return `Turns(vec![Turn::ToolResult{...}])`.
- `"agent_end"`: return `AgentEnd { messages: event["messages"].clone() }`.
- `"auto_retry_end"`: if `success == false`, return `RetryFailed { final_error: event["finalError"].as_str()... }`. If `success == true`, return `Ignored`.
- all others (`agent_start`, `turn_start`, `turn_end`, `message_start`, `message_end`, `tool_execution_start`, `tool_execution_update`, `queue_update`, `compaction_start`, `compaction_end`, `auto_retry_start`, `extension_error`): `Ignored` (with `debug!` for retry events per REQ-PI-RPC-17).

`pub fn extract_token_usage(messages: &serde_json::Value) -> Option<TokenUsage>`: walk the array, sum `usage.input` + `usage.output` from assistant messages with complete usage. Return `None` if nothing contributed.

REQ-PI-RPC-12: the mapper has no ordering-violation detection because it is stateless with respect to call ordering — it maps each event in isolation and returns. The ordering invariant is maintained by the caller consuming events sequentially. The warn-and-continue behavior on protocol ordering violations is therefore the caller's (runner's) responsibility if it chooses to detect them. Step 5 may add a debug-level log on `ToolResult` without a preceding `ToolCall` if desired, but this is not required by the spec.

Unit tests:
- Text delta accumulation: two blocks interleaved with tool call. Assert three turns in order.
- Empty text block dropped.
- `toolcall_end` arguments preserved verbatim.
- `tool_execution_end` result object preserved verbatim (full object, not `.content`).
- Known-silent `message_update` types (`thinking_start`, `thinking_delta`, `thinking_end`, `toolcall_delta`) produce `Ignored` with no warn-level log.
- Unknown inner `assistantMessageEvent.type` produces `Ignored` + warn (use `tracing_test` or a warn counter).
- Unknown outer event type produces `Ignored` + warn.
- Token usage: sum, partial skip, all-none → `None`.
- `auto_retry_end.success: true` → `Ignored`. `success: false` → `RetryFailed`.

### Step 4: Factory

**Files**: `src/backend/pi_rpc/factory.rs`
**Addresses**: REQ-PI-RPC-3, REQ-PI-RPC-4, REQ-PI-RPC-8

Mirror `src/backend/claude_sdk/factory.rs`. The structure is identical; only the binary name and probe flag change.

`pub fn build(config: &serde_json::Value) -> Result<Box<dyn Backend + Send + Sync>, BackendError>`:
1. Deserialize `config` into `PiRpcBackendConfig`. Schema-already-validated; a deserialize error here is `Internal` ("pi-rpc config deserialize bug").
2. Resolve CLI path: `config.pi_cli_path.clone().unwrap_or_else(|| which::which("pi")...)`. Failure → `Internal` with "pi CLI not found on PATH".
3. `verify_cli_executable(&cli_path)` — same Unix executable-bit check as claude factory.
4. `probe_cli_version(&cli_path)` — `Handle::current().block_on(timeout(2s, Command::new(&path).arg("--version").output()))`. Non-zero exit, spawn error, timeout → `Internal`. Returns stdout as trimmed string.
5. `verify_workspace_writable(&config.working_dir)` — same write-probe pattern as claude factory (write `.commission-runner-write-probe-{pid}-{nanos}`, best-effort remove).
6. Return `Ok(Box::new(PiBackend { config, cli_path, cli_version }))`.

Helper functions: `internal_err`, `verify_cli_executable`, `probe_cli_version`, `truncate_stderr`, `verify_workspace_writable` — same logic as claude-sdk equivalents, same constants (`VERSION_PROBE_TIMEOUT = 2s`, `STDERR_CAPTURE_LIMIT = 200`).

Unit tests (gated `#[cfg(unix)]`, use `spawn_blocking` wrapper):
- Success: fake `pi` script that prints version and exits 0 → `Ok`.
- Failure: CLI path missing → `Internal` + "metadata check failed".
- Failure: workspace dir missing → `Internal` + "workspace_dir not accessible".
- Failure: workspace is a file → `Internal` + "not a directory".
- Failure: `--version` exits non-zero with long stderr → `Internal` + "non-zero exit" + truncation.
- Failure: `--version` hangs → `Internal` + "timed out" + elapsed < 4s.

### Step 5: Transport trait, lifecycle, and `impl Backend`

**Files**: `src/backend/pi_rpc/runner.rs`
**Addresses**: REQ-PI-RPC-10, REQ-PI-RPC-10a, REQ-PI-RPC-10b, REQ-PI-RPC-13, REQ-PI-RPC-14, REQ-PI-RPC-14a, REQ-PI-RPC-17

This is the most complex step. Read `src/backend/claude_sdk/runner.rs` in full before starting.

**`PiRpcTransport` trait** (private to the module):

The key design constraint: `take_event_stream` is called once and returns an owned, `'static` stream. This avoids the borrow conflict that arises from `event_stream(&mut self) -> BoxStream<'_, ...>`: an `'_`-lifetime stream would mutably borrow `self` for the loop's duration, making it impossible to also call `send_command`, `kill`, or `wait_exit` on the same transport within the loop.

```rust
#[async_trait]
trait PiRpcTransport: Send {
    /// Consume stdout and return an owned event stream. Called exactly once per run.
    fn take_event_stream(&mut self) -> BoxStream<'static, Result<Value, io::Error>>;
    /// Write a JSONL command to stdin.
    async fn send_command(&mut self, cmd: &Value) -> Result<(), io::Error>;
    /// Close stdin (signals EOF to the subprocess).
    async fn close_stdin(&mut self);
    /// Force-kill the subprocess.
    async fn kill(&mut self);
    /// Wait for the subprocess to exit. Returns true if it exited before the timeout.
    async fn wait_exit(&mut self, timeout: Duration) -> bool;
}
```

**`RealPiRpcTransport`**: holds `child: Child`, `stdin: Option<ChildStdin>`, `stderr_handle: Option<JoinHandle<Vec<u8>>>`. At construction, takes `child.stdout.take()`, wraps it in `BufReader` + `lines()` + `map(|l| serde_json::from_str(&l?))` + `boxed()` to produce the `'static` stream stored in a field `event_stream: Option<BoxStream<'static, ...>>`. `take_event_stream` returns `self.event_stream.take().expect("called once")`. `send_command` writes `serde_json::to_string(cmd)? + "\n"` to `stdin.as_mut()`. `close_stdin` drops `self.stdin`. `kill` calls `child.kill().await`. `wait_exit` calls `tokio::time::timeout(dur, child.wait())`, returns true if resolved.

Stderr: at construction, spawn a `tokio::spawn` task that reads `child.stderr.take().unwrap()` into a `Vec<u8>` capped at 1024 bytes. Store the `JoinHandle` as `stderr_handle`. On the `StdoutClosed` error path in `run_lifecycle`, await the handle with a 200ms timeout to get the captured stderr bytes. Append non-empty stderr (as a lossy UTF-8 string, after redaction) to the error message. On all other error paths, abort the handle.

**`build_subprocess_args(resolved: &PiRpcBackendConfig, factory_cli_path: &Path) -> (PathBuf, Vec<OsString>)`**: constructs the argv. Always includes `["--mode", "rpc", "--no-session"]`. Appends each optional field as its flag. `tools` joins with comma. `no_context_files: true` appends `"--no-context-files"`. Used both in `Backend::run` and for argv verification in tests.

**`compute_grace(resolved: &PiRpcBackendConfig, global_deadline: Duration) -> Duration`**: same logic as claude-sdk (floor 1s, cap at global, default = global - 1s).

**`run_lifecycle(transport: &mut dyn PiRpcTransport, ...)`**: the async workhorse.

```
Inputs: transport, body, cancel, sink, grace, start: Instant
```

1. `transport.send_command(&json!({"type":"prompt","message":body}))`. On `Err`: `transport.kill().await`, drop sink, return `BackendError { code: transport, ... classify(PiErrorKind::StdinWriteFailed) }`.
2. `let mut stream = transport.take_event_stream();`
3. Create `EventMapper::new()`.
4. Loop: `tokio::select! { biased; () = cancel.cancelled() => { ... cancel path ... }, result = stream.next() => { ... event path ... } }`
5. **Event path** — on `None` (stdout closed before `agent_end`):
   - drop stream; await stderr with 200ms timeout; build error message from stderr (redacted) or "subprocess exited before agent_end".
   - drop sink; return `BackendError { code: transport, ... classify(PiErrorKind::StdoutClosed) }`.
6. **Event path** — on `Err(io_err)` (IO or JSON parse error): classify as `PiErrorKind::MalformedJson` → `protocol` error. Drop sink, return.
7. **Event path** — on `Ok(event)`: call `mapper.process_event(&event)`. Match `MapperOutput`:
   - `Turns(turns)`: `sink.send(turn, Utc::now()).await` for each. `SinkClosed` → `PiErrorKind::StdinWriteFailed` → `protocol` error. Drop sink, return. *(Note: use `PiErrorKind::SpawnFailed` is wrong here; the appropriate code is `protocol` / `internal` for sink-closed; keep classify simple: classify the sink-closed error directly without going through `PiErrorKind`, just build `BackendError::new(Protocol, "sink closed", elapsed_ms(start), false)`.)*
   - `AgentEnd { messages }`: extract token usage via `mapper::extract_token_usage(&messages)`. Drop stream. `transport.close_stdin().await`. Break to step 8.
   - `AgentError { message }`: classify(`message`, `PiErrorKind::AgentError`, start) → `internal`. Drop sink, drop stream, return.
   - `RetryFailed { final_error }`: classify(`final_error`, `PiErrorKind::RetryExhausted`, start) → `transport` or `auth`. Drop sink, drop stream, return.
   - `Ignored`: continue.
8. After `AgentEnd` break: drop sink.
9. Wait for subprocess: `if !transport.wait_exit(Duration::from_secs(5)).await { transport.kill().await; }`
10. Return `Ok(RunSummary::new(token_usage, elapsed_ms(start)))`.

**Cancel path** (inline in the `select!` `cancel.cancelled()` arm):
1. Drop stream.
2. `transport.send_command(&json!({"type":"abort"})).await` — ignore error.
3. `if !transport.wait_exit(grace).await { transport.kill().await; }`
4. Drop sink. Return `BackendError { code: cancelled, duration_ms: elapsed_ms(start), retryable: false, message: "cancelled" }`.

**`impl Backend for PiBackend`**:
1. Log run start at `info!` (intent_id, dir_name, cli_version).
2. Deserialize `intent.resolved_config` into `PiRpcBackendConfig`. Error → `Internal` with "resolved_config deserialize".
3. `build_subprocess_args(&resolved, &self.cli_path)` → `(cli_path, args)`.
4. Spawn subprocess with `Command::new(cli_path).args(args).current_dir(&resolved.working_dir).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped())`.
5. Spawn failure → `BackendError { code: internal, ... classify(PiErrorKind::SpawnFailed) }`.
6. Construct `RealPiRpcTransport` (taking stdin, stdout, spawning stderr task).
7. `compute_grace(&resolved, intent.cancellation_deadline)` → grace.
8. `run_lifecycle(&mut transport, intent.body.clone(), cancel, sink, grace, start).await`.
9. Log run end at `info!` with duration, status, error_code.
10. Return result.

**`#[cfg(test)]` block — `FakePiRpcTransport`**:
```rust
struct FakePiRpcTransport {
    sent_commands: Arc<Mutex<Vec<Value>>>,
    scripted: Arc<Mutex<Vec<Result<Value, io::Error>>>>,
    pause_after: Option<usize>,
    pause_gate: Arc<Notify>,
    killed: Arc<AtomicBool>,
    stdin_closed: Arc<AtomicBool>,
}
```
`take_event_stream`: constructs and returns an owned `async-stream` that drains `scripted` with optional pause (same `with_pause_after` pattern as `FakeClaudeRunner`). `send_command` appends to `sent_commands`. `close_stdin` sets `stdin_closed`. `kill` sets `killed`. `wait_exit` resolves immediately with `true`.

Unit tests (in `#[cfg(test)]`):
- Lifecycle succeeds: `agent_end` with usage → `RunSummary` with correct token_usage, prompt command in `sent_commands`, `stdin_closed` set.
- Lifecycle streams turns then succeeds: assistant text + tool call + tool result in order.
- Cancellation: pause gate + cancel token → abort command written, `BackendError::Cancelled`, partial turns. Duration_ms non-zero.
- Subprocess hangs after `agent_end`: `wait_exit` overridden to return `false` → `killed` set, run still returns `Ok`.
- `RetryFailed` with auth signal → `BackendError { code: auth }`. Duration_ms present.
- `RetryFailed` without auth signal → `BackendError { code: transport }`. Duration_ms present.
- `AgentError` → `BackendError { code: internal }`. Duration_ms present.
- Stdout closes before `agent_end` → `BackendError { code: transport }`. Duration_ms present.
- `SinkClosed` → `BackendError { code: protocol }`. (Drop the receiver before run_lifecycle starts.)
- Stdin write failure: override `send_command` to return `Err` → `BackendError { code: transport }`, `killed` set.
- `build_subprocess_args` test: each config field maps to expected CLI flag. All configs include `--mode rpc` and `--no-session`. `no_context_files: true` adds `--no-context-files`.
- `compute_grace` boundary tests: specified within global, specified too large, default = global - 1s, floor at 1s.

### Step 6: Wire into registry

**Files**: `src/backend/pi_rpc/mod.rs` (complete), `src/backend/registry.rs`
**Addresses**: REQ-PI-RPC-1 (selector), registry wiring

Complete `src/backend/pi_rpc/mod.rs`:
- `pub fn register(registry: &mut Registry) -> Result<(), RegistryError>`: identical structure to `claude_sdk::register`. Selector is `"pi-rpc"`. Factory is `Box::new(factory::build)`. Override list from `OVERRIDE_ALLOWED`.
- Unit tests: `register_adds_one_entry` checks selector + override_allowed. `register_twice_fails_with_duplicate`. `run_with_invalid_resolved_config_returns_internal` (identical pattern to claude-sdk's test in mod.rs, but using a fake `pi` stub script).

`src/backend/registry.rs`, `default_with_backends()`:
```rust
pub fn default_with_backends() -> Registry {
    let mut r = Registry::new();
    crate::backend::claude_sdk::register(&mut r).expect("register claude-sdk");
    crate::backend::pi_rpc::register(&mut r).expect("register pi-rpc");
    r
}
```

Update the existing test `default_with_backends_registers_claude_sdk`: rename to `default_with_backends_registers_all_backends`, assert `r.len() == 2`, and check both `"claude-sdk"` and `"pi-rpc"` are present.

### Step 7: Integration test

**Files**: `tests/pi_rpc_cli.rs`
**Addresses**: REQ-PI-RPC-4 (factory probe), all lifecycle requirements via real subprocess

Mirror `tests/claude_sdk_cli.rs` exactly in structure. Gate variable: `RUN_PI_INTEGRATION`. Timeout: 60s.

The test:
1. Checks for `RUN_PI_INTEGRATION` env var; prints skip message and returns if absent.
2. Builds the registry with `default_with_backends()`.
3. Resolves config: `working_dir` = tempdir, `system_prompt` = "You are a test agent. Reply with the single word 'pong'.", `max_turns: 1` (pi uses `--max-turns` — check if that's a supported field; if not, omit). Actually: looking at the pi CLI help, there's no `--max-turns`. The `max_turns` field is not in the pi-rpc config. Omit it in the integration test. Use `tools: ["bash"]` or omit tools entirely.
4. `spawn_blocking` wraps `registry.build("pi-rpc", &config)`.
5. Drives `backend.run(intent, cancel, sink)` with 45s cancellation deadline.
6. On `Ok(summary)`: assert ≥ 1 assistant Message turn, assert `token_usage.is_some()`.
7. On `Err(e)` with `code == Auth`: acceptable (unauthenticated host), print and return.
8. Any other error: panic.

### Step 8: Validate against spec

Launch a sub-agent with fresh context. The agent reads:
- `.lore/work/specs/pi-rpc-backend.md`
- All files in `src/backend/pi_rpc/`
- `src/backend/mod.rs` and `src/backend/registry.rs` (changed sections)
- `tests/pi_rpc_cli.rs`

The agent checks every REQ-PI-RPC-N for implementation coverage, flags any requirement not implemented, and confirms test coverage matches the AI Validation section of the spec.

Run all five CI gates:
```bash
cargo fmt --all -- --check
cargo clippy --all-targets --all-features -- -D warnings
cargo build --all-features --locked
cargo test --all-features --locked
cargo audit --deny warnings
```

All five must pass before this step is complete.

## Delegation Guide

Steps requiring specialized expertise: none. All steps are Rust + tokio subprocess I/O, following established patterns in the codebase.

Security note: no new crate dependencies are introduced. The supply-chain concern documented in `.lore/work/audits/claude-sdk-backend.md` (specifically, the `claude-agent-sdk-rs` risk) does not apply here. The pi-rpc backend communicates with a process via stdin/stdout using a documented protocol; there is no third-party SDK in the data path.

## Open Questions

- **`max_turns` via pi CLI**: the pi CLI has no `--max-turns` flag. The spec's `tools` field maps to `--tools`, but there is no turn-count ceiling in the pi-rpc config. If a turn ceiling is wanted for the integration test, the system prompt should instruct the agent to respond once. This is already the pattern in the integration test above.
- **stderr capture strategy**: stderr is captured on spawn but held in a buffer. The buffer is only surfaced when the process exits before `agent_end`. Consider whether a fixed stderr byte cap (like the 200-byte `STDERR_CAPTURE_LIMIT` in the factory) should apply to the run-time stderr buffer too, or whether it's safe to let it grow (typically small for a normal pi run).
