---
title: "Implementation plan: Claude SDK backend"
date: 2026-05-08
status: approved
tags: [plan, backend, claude-sdk, agent, redaction, tokio]
modules: [commission-runner]
related: [
  .lore/work/specs/claude-sdk-backend.md,
  .lore/work/plans/foundation-and-backend-trait.md,
  .lore/work/plans/commission-runner-service.md,
  .lore/work/audits/claude-sdk-backend.md
]
---

# Plan: Claude SDK Backend

This is plan 6 of 6, the final plan. It implements the claude-sdk-backend spec: integration with `claude-agent-sdk-rs`, the message-to-turn mapper honoring block order, error classification with secret-pattern redaction, cancellation via `interrupt()` within a grace window, and registry registration. With this plan complete, the commission-runner has at least one usable backend and end-to-end testing against a real `claude` CLI becomes possible.

## Spec Reference

**Spec**: `.lore/work/specs/claude-sdk-backend.md`

Requirements addressed:

- REQ-CLAUDE-1 (selector `claude-sdk`, case-sensitive) → Step 2
- REQ-CLAUDE-2 (declares JSON Schema for config block; published in binary) → Step 3
- REQ-CLAUDE-3 (depends on `claude` CLI; no API key management in the backend) → Steps 4, 5 (constraint)
- REQ-CLAUDE-4 (factory probes for CLI; failure → BackendError internal → failed-to-start dir) → Step 4
- REQ-CLAUDE-5 (config block fields and defaults) → Step 3
- REQ-CLAUDE-6 (`workspace_dir` is the only required field) → Step 3
- REQ-CLAUDE-7 (override-allowed list: `system_prompt`, `model`, `max_turns`, `permission_mode`) → Step 3
- REQ-CLAUDE-8 (workspace shared across intents; no cleanup) → Step 6 (negative requirement)
- REQ-CLAUDE-9 (backend never writes to intent or response dir) → Step 6 (negative requirement)
- REQ-CLAUDE-10 (run lifecycle: connect → query → receive_response → mapper → result → close sink → disconnect → return) → Step 6
- REQ-CLAUDE-11 (per-`run` `ClaudeClient`, not per-instance) → Step 6
- REQ-CLAUDE-12 (message-to-turn mapping with block-order rule) → Step 7
- REQ-CLAUDE-13 (`RunSummary`: status succeeded; token_usage all-or-nothing; runner-measured duration) → Step 8
- REQ-CLAUDE-14 (cancellation: stop pulling, `interrupt()` within grace, disconnect best-effort, close sink, return cancelled with backend-measured duration) → Step 9
- REQ-CLAUDE-14a (hard-abort cleanup caveat: Drop may not run; orphan subprocess possible) → Step 9 (documented)
- REQ-CLAUDE-15 (error classification: auth, transport, timeout, protocol, cancelled, internal) → Step 10
- REQ-CLAUDE-16 (BackendError.message redaction against v1 pattern set) → Step 10
- REQ-CLAUDE-16a (additive pattern additions within format_version) → Step 10 (documented)
- REQ-CLAUDE-17 (logging at info/debug/warn/error through runner's structured log) → Step 11

## Codebase Context

After plans 1-5, the runner is end-to-end testable against the FakeBackend. This plan introduces:

```
src/backend/claude_sdk/
├── mod.rs           # public registration entry: claude_sdk::register(&mut Registry)
├── factory.rs       # ClaudeBackend struct + factory + CLI probe
├── config.rs        # typed config + JSON Schema literal + override-allowed list
├── runner.rs        # ClaudeBackend::run lifecycle (REQ-CLAUDE-10)
├── mapper.rs        # SDK Message → Turn translation (REQ-CLAUDE-12)
├── error.rs         # SDK error → BackendError classification + redaction (REQ-CLAUDE-15/16)
└── tests/
    ├── fake_transport.rs   # scripted SDK transport
    └── ...
```

`src/backend/registry.rs` (plan 1)'s `Registry::default_with_backends()` calls `claude_sdk::register(&mut r)`.

## Implementation Steps

### Step 1: Add the SDK crate

**Files**: `Cargo.toml`

**Addresses**: REQ-CLAUDE-3 dependency, External Dependencies in spec.

Add `claude-agent-sdk-rs = "<pinned>"`. Pin a specific patch version, not `^X.Y`. Per the user's reproducible-builds rule, the lock file holds the exact version; the manifest pin documents intent.

If the SDK exposes a `Transport` trait or `with_transport` constructor (per spec AI Validation), enable that feature here. If not, the unit tests in Step 13 use a wrapper around the SDK's lower-level interfaces.

The SDK's exact module shape is plan-time-unknown without inspecting the crate. Step 6 (run lifecycle) uses the names the spec uses (`ClaudeClient`, `connect`, `query`, `receive_response`, `disconnect`, `interrupt`, `Message`, `ContentBlock`, `ClaudeAgentOptions`); if the actual crate diverges, this plan's symbol references shift but the structure does not.

### Step 2: Module skeleton + selector registration

**Files**: `src/backend/claude_sdk/mod.rs`, `src/backend/registry.rs`

**Addresses**: REQ-CLAUDE-1, REQ-BACKEND-12.

`src/backend/claude_sdk/mod.rs`:

```rust
pub fn register(registry: &mut Registry) -> Result<(), RegistryError> {
    registry.register(
        "claude-sdk",
        BackendEntry {
            factory: Box::new(factory::build),
            config_schema: config::schema(),
            override_allowed: config::OVERRIDE_ALLOWED.into(),
        },
    )
}
```

`src/backend/registry.rs::default_with_backends()`:

```rust
pub fn default_with_backends() -> Self {
    let mut r = Self::new();
    crate::backend::claude_sdk::register(&mut r).expect("register claude-sdk");
    r
}
```

REQ-CLAUDE-1 case-sensitivity is enforced by the registry (it uses `String` keys; `Lookup` is exact match).

### Step 3: Config block, schema, override list

**Files**: `src/backend/claude_sdk/config.rs`

**Addresses**: REQ-CLAUDE-2, REQ-CLAUDE-5, REQ-CLAUDE-6, REQ-CLAUDE-7.

```rust
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClaudeBackendConfig {
    pub workspace_dir: PathBuf,             // REQ-CLAUDE-6: required
    #[serde(default)]
    pub system_prompt: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub max_turns: Option<u32>,
    #[serde(default = "default_permission_mode")]
    pub permission_mode: PermissionMode,    // default: Default (the literal name)
    #[serde(default)]
    pub allowed_tools: Option<Vec<String>>,
    #[serde(default)]
    pub mcp_servers: Option<serde_json::Value>,  // opaque pass-through (REQ-CLAUDE-5)
    #[serde(default)]
    pub claude_cli_path: Option<PathBuf>,
    #[serde(default)]
    pub cancellation_grace_secs: Option<u32>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionMode { Default, AcceptEdits, Plan, BypassPermissions }

pub const OVERRIDE_ALLOWED: &[&str] = &[
    "system_prompt", "model", "max_turns", "permission_mode",
];

pub fn schema() -> serde_json::Value;     // returns the JSON Schema literal
```

`schema()` returns a Draft 2020-12 JSON Schema document mirroring the struct. Include constraints:

- `workspace_dir`: `"type": "string"` (required).
- `model`: `"type": ["string", "null"]`.
- `max_turns`: `"type": ["integer", "null"], "minimum": 1`.
- `permission_mode`: `"enum": ["default", "accept_edits", "plan", "bypass_permissions"]`.
- `allowed_tools`: `"type": ["array", "null"], "items": { "type": "string" }`.
- `mcp_servers`: no shape constraint (opaque per REQ-CLAUDE-5).
- `cancellation_grace_secs`: `"type": ["integer", "null"], "minimum": 1`.
- `additionalProperties: false` (matches `deny_unknown_fields` and REQ-CONFIG-6).

Test: a malformed config (e.g., `max_turns: 0`, unknown field) is rejected by `schema().validate()` BEFORE the factory is invoked (plan 4 owns the call site). A success-path test passes a minimal config with just `workspace_dir` and asserts the typed deserialize uses defaults for everything else (REQ-CLAUDE-6).

### Step 4: Factory and CLI probe

**Files**: `src/backend/claude_sdk/factory.rs`

**Addresses**: REQ-CLAUDE-4, REQ-CLAUDE-3.

`pub fn build(config: &serde_json::Value) -> Result<Box<dyn Backend>, BackendError>`:

1. Deserialize `config` into `ClaudeBackendConfig` via `serde_json::from_value`. Errors here are `BackendError { code: internal, ... }` — but JSON Schema validation in plan 4 should catch this first; reaching this branch is a code-path bug.
2. Probe the CLI:
   - Determine the binary path. If `config.claude_cli_path` is Some, use it. Otherwise resolve via `which::which("claude")`. (Add the `which` crate to `Cargo.toml`.)
   - Verify it's executable: `std::fs::metadata(&path)?.permissions()`. On Unix, check the executable bit; on Windows, just the existence (PATHEXT handles the executable check).
   - Run `<path> --version` with a 2-second timeout. Non-zero exit OR timeout → factory error.
   - On success, capture the version string for diagnostic logs (REQ-CLAUDE-17 includes version in startup log; bonus value).
3. Verify `workspace_dir` exists and is writable (mirror plan 4's response_dir probe).
4. Return `Box::new(ClaudeBackend { config, cli_path, cli_version })`.

Probe failures: `BackendError { code: internal, message: format!("claude CLI not usable at {}: {}", path.display(), reason), duration_ms: 0, retryable: false }`. The runner (plan 5 step 5) catches the factory error and reports the dir failed-to-start.

REQ-CLAUDE-3 (no API key management): the probe does NOT inspect or set environment variables related to authentication. Auth is whatever the CLI is configured with on its own.

### Step 5: ClaudeBackend struct

**Files**: `src/backend/claude_sdk/mod.rs` (the type), `src/backend/claude_sdk/runner.rs` (the impl)

**Addresses**: REQ-BACKEND-3, REQ-BACKEND-16, REQ-CLAUDE-11.

```rust
pub struct ClaudeBackend {
    config: ClaudeBackendConfig,
    cli_path: PathBuf,
    cli_version: String,
}
```

REQ-BACKEND-16 (one instance per dir, reused): no per-run state on the struct. REQ-CLAUDE-11 (client per-`run`, not per-instance): the `ClaudeClient` is constructed inside `run` (Step 6) and dropped at end-of-run.

### Step 6: Run lifecycle

**Files**: `src/backend/claude_sdk/runner.rs`

**Addresses**: REQ-CLAUDE-10, REQ-CLAUDE-11.

```rust
#[async_trait::async_trait]
impl Backend for ClaudeBackend {
    async fn run(
        &self,
        intent: &ResolvedIntent,
        cancel: CancellationToken,
        sink: TurnSink,
    ) -> Result<RunSummary, BackendError> {
        let start = std::time::Instant::now();
        let resolved = self.resolve_with_overrides(&intent.resolved_config)?;
        let opts = build_claude_agent_options(&resolved, &self.cli_path);
        let mut client = ClaudeClient::new(opts).map_err(|e| classify(e, start))?;
        client.connect().await.map_err(|e| classify(e, start))?;
        client.query(intent.body.clone(), None).await.map_err(|e| classify(e, start))?;

        let mut stream = client.receive_response();
        let outcome = drive_stream(&mut stream, &sink, &cancel, &resolved, start).await;

        // Per REQ-BACKEND-4a: close the sink before returning so the runner observes definitive end.
        drop(sink);

        // REQ-CLAUDE-10 step 7: disconnect (best-effort).
        let _ = client.disconnect().await;

        match outcome {
            Outcome::Success { token_usage } => Ok(RunSummary {
                token_usage,
                duration_ms: start.elapsed().as_millis() as u64,
            }),
            Outcome::Cancelled => Err(BackendError {
                code: BackendErrorCode::Cancelled,
                message: "cancelled".into(),
                duration_ms: start.elapsed().as_millis() as u64,
                retryable: false,
            }),
            Outcome::Failed(err) => Err(err),
        }
    }
}
```

Helpers:

- `resolve_with_overrides`: takes the runner-side resolved config (already merged per REQ-BACKEND-15 by plan 1's helper) and converts to typed `ClaudeBackendConfig`. The override-allowed list (Step 3) is what the runner used; this step trusts that and just deserializes.
- `build_claude_agent_options`: maps `ClaudeBackendConfig` fields to the SDK's `ClaudeAgentOptions` builder. Sets `cwd` to `workspace_dir` (REQ-CLAUDE-10), forwards `system_prompt`, `model`, `max_turns`, `permission_mode`, `allowed_tools`, `mcp_servers`. Forwards `claude_cli_path` to whichever SDK option drives the CLI binary path.
- `drive_stream`: Step 7's mapper.

REQ-CLAUDE-9 (negative): the run never writes to the intent dir or response dir directly. The agent CAN write files via tool use; those writes target `workspace_dir`. This is enforced by NOT passing intent_dir or response_dir to the SDK at all.

REQ-CLAUDE-8 (workspace shared, no cleanup): no `fs::remove_dir_all` or snapshot logic.

### Step 7: Message-to-turn mapper

**Files**: `src/backend/claude_sdk/mapper.rs`, `src/backend/claude_sdk/runner.rs`

**Addresses**: REQ-CLAUDE-12.

```rust
async fn drive_stream(
    stream: &mut MessageStream,
    sink: &TurnSink,
    cancel: &CancellationToken,
    resolved: &ClaudeBackendConfig,
    start: Instant,
) -> Outcome;
```

State machine:

- For each `Message` from `stream.next().await`:
  - If `cancel.is_cancelled()`: branch to cancellation handling (Step 9).
  - `Message::Assistant(blocks)`: walk blocks IN ORDER per REQ-CLAUDE-12 cardinal rule:
    - For each `ContentBlock::Text(text)`: if non-empty, send `Turn::Message { role: Assistant, text }` through the sink.
    - For each `ContentBlock::ToolUse { id, name, input }`: send `Turn::ToolCall { id, name, arguments: serde_json::to_value(input)? }`.
    - Empty text blocks dropped.
  - `Message::User(blocks)`:
    - For each `ContentBlock::ToolResult { tool_use_id, content, is_error }`: send `Turn::ToolResult { call_id: tool_use_id, result: serde_json::to_value(content)?, is_error }`.
    - For each `ContentBlock::Text(_)`: ignored (REQ-CLAUDE-12: "the user prompt is already known to the runner").
  - `Message::System(_)`: ignored (REQ-CLAUDE-12).
  - `Message::Result(result)`: capture for `RunSummary` (Step 8). End of stream is implied by `Result` per the SDK; subsequent messages are protocol violations.
  - Other variants: log at `debug` with the variant name; skip (REQ-CLAUDE-12 last bullet, REQ-CLAUDE-17 warn for unmapped).
    Actually re-reading REQ-CLAUDE-17: "warn for unmapped SDK message variants encountered". Use `warn!` not `debug!`.

A unit test asserts the cardinal rule: an assistant message with `[Text("a"), ToolUse, Text("b")]` produces THREE turns in that order, NOT a grouped `[Message{a+b}, ToolCall]`.

`sink.send` failures: the runner closed the sink, which means dispatch is being wound down. Treat as `Outcome::Failed(BackendError { code: protocol })` — actually, this case is more subtle: if the runner closed the sink due to its own state-machine completion, the backend should respect that and stop. Practically: a sink-closed signal during normal operation is a runner bug, since the runner only closes the receiver after the backend's `run` returns. Treat as protocol error.

### Step 8: Token usage and final result

**Files**: `src/backend/claude_sdk/runner.rs`

**Addresses**: REQ-CLAUDE-13.

When `Message::Result` is observed:

```rust
let token_usage = match (result.input_tokens, result.output_tokens) {
    (Some(input), Some(output)) => Some(TokenUsage {
        input,
        output,
        total: input.saturating_add(output),
    }),
    _ => None,    // REQ-CLAUDE-13 + REQ-BACKEND-8: partial reporting → None
};
```

`duration_ms` is runner-side (`start.elapsed()` measured from the top of `run`). REQ-CLAUDE-13 says backend-measured "from start of step 1 to start of step 8" of REQ-CLAUDE-10's lifecycle — that maps to "from the top of `run` to the end of receive-stream loop, BEFORE disconnect". We measure to the moment we observe `Outcome::Success`, which is right at the end of `drive_stream` returning — in line with the spec.

A unit test injects:
- A `Result` message with both tokens → `RunSummary.token_usage.is_some()`.
- A `Result` message with input only → `token_usage` is `None`.
- A `Result` message with neither → `token_usage` is `None`.

### Step 9: Cancellation

**Files**: `src/backend/claude_sdk/runner.rs`

**Addresses**: REQ-CLAUDE-14, REQ-CLAUDE-14a.

When the cancel token is observed inside `drive_stream`:

REQ-CLAUDE-14 step 1 specifies: "stop pulling new SDK messages; in-flight sink send (a single `send` future already awaiting backpressure) is allowed to complete". The structural mechanism: `drive_stream` does NOT use `tokio::select!` over the stream's `next()` and the cancel token. Instead, between each iteration it does a non-cancellable `cancel.is_cancelled()` poll AND awaits any pending `sink.send` to completion before checking. Concretely:

```rust
async fn drive_stream(...) -> Outcome {
    loop {
        if cancel.is_cancelled() { return cancel_path(client, sink, grace, start).await; }
        let msg = match stream.next().await {
            Some(m) => m,
            None => return finish_path(start),
        };
        // Map msg → 0..N turns, send each via sink. Each send is awaited to completion;
        // if cancel trips DURING a send, the send still completes (backpressure may delay it).
        for turn in map_message(msg) {
            sink.send(turn, Utc::now()).await.map_err(...)?;
        }
    }
}
```

This guarantees: a turn that was being sent at the moment of cancellation is delivered (REQ-CLAUDE-14 step 1 "in-flight send completes"); no NEW message is pulled from the SDK stream after cancel is observed; the next loop iteration sees `cancel.is_cancelled()` and branches into `cancel_path`. The runner-side hard-abort (plan 5 step 9 `run_with_grace`) is the safety net if a `sink.send` itself never completes.

```rust
async fn cancel_path(client: &mut ClaudeClient, sink: &TurnSink, grace: Duration, start: Instant) -> Outcome {
    // REQ-CLAUDE-14 step 2: interrupt within grace.
    let _ = tokio::time::timeout(grace, client.interrupt()).await;

    // REQ-CLAUDE-14 step 3: disconnect (best-effort).
    let _ = client.disconnect().await;

    // REQ-CLAUDE-14 step 4: close sink — the caller drops `sink` after `drive_stream` returns.

    // REQ-CLAUDE-14 step 5: return cancelled with backend-measured duration (computed by caller).
    Outcome::Cancelled
}
```

`grace` comes from `resolved.cancellation_grace_secs.unwrap_or_else(|| globals_default - reserve)`. Since the backend doesn't have direct access to the global `cancellation_deadline_secs`, REQ-CLAUDE-5's default is "derived from the global ... minus a small reserve". Implementation: the runner (plan 5) passes the effective grace to the backend via a thread-local? No — cleaner: the runner passes the global cancellation deadline as a field in `ResolvedIntent` (a small extension of plan 1 step 6's struct), and the backend computes its own grace as `min(resolved.cancellation_grace_secs.unwrap_or(global_deadline - 1s), global_deadline)`. Either way, the runner enforces the global as the final ceiling (plan 5 step 9's `run_with_grace`).

Update plan 1 step 6: `ResolvedIntent` gains a `pub cancellation_deadline: Duration` field set by the runner from globals. (Carry this back to plan 1's draft if review surfaces the gap.)

REQ-CLAUDE-14a (hard-abort cleanup): if the runner's `run_with_grace` (plan 5 step 9) hard-aborts because grace expired, the backend's task is dropped at its current await point; `Drop` on `ClaudeClient` MAY not run, leaving the `claude` subprocess orphaned. Documented in module docs and in the runner's logging:

> "After hard-abort, an orphaned `claude` subprocess may remain. Operators observing such processes should reap them via OS tools."

Also document: implementers should structure their code so `interrupt()` reliably finishes within `cancellation_grace_secs - reserve` to avoid hard-abort. The "reserve" exists for this reason.

### Step 10: Error classification and redaction

**Files**: `src/backend/claude_sdk/error.rs`

**Addresses**: REQ-CLAUDE-15, REQ-CLAUDE-16, REQ-CLAUDE-16a.

```rust
pub fn classify(err: SdkError, start: Instant) -> BackendError {
    let code = match err.kind() {
        SdkErrorKind::AuthMissing | SdkErrorKind::AuthInvalid | SdkErrorKind::HttpStatus(401) => Auth,
        SdkErrorKind::Network | SdkErrorKind::PipeBroken => Transport,
        SdkErrorKind::Timeout => Timeout,
        SdkErrorKind::ProtocolViolation | SdkErrorKind::UnexpectedFrame => Protocol,
        _ => Internal,
    };
    BackendError {
        code,
        message: redact_secrets(&err.to_string()),
        duration_ms: start.elapsed().as_millis() as u64,
        retryable: false,    // backend doesn't request retry; the runner doesn't honor anyway
    }
}
```

The `SdkErrorKind` variants depend on the actual SDK; the spec describes the categorization, not the SDK's exact error type. Step 1's pin-time inspection of the SDK determines the exact match arms. If an SDK error variant exists that isn't matched, it falls through to `Internal` — REQ-CLAUDE-15 last bullet.

Redaction (REQ-CLAUDE-16). Two-pass to handle Bearer correctly: pass 1 redacts API keys with the full match replaced; pass 2 redacts Bearer tokens preserving the literal prefix.

```rust
use once_cell::sync::Lazy;
use regex::Regex;

// Pass 1: full-match patterns. Each match in the alternation is replaced wholesale by `<redacted>`.
static FULL_MATCH_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(sk-ant-[A-Za-z0-9_-]{20,})|(AKIA[0-9A-Z]{16})").unwrap()
});

// Pass 2: Bearer pattern with named capture group around the prefix only. The replacement
// preserves `Bearer ` and replaces only the token portion. Bearer is case-sensitive per
// HTTP convention; matches the spec's pattern (REQ-CLAUDE-16).
static BEARER_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?P<prefix>Bearer\s+)[A-Za-z0-9._-]{20,}").unwrap()
});

pub fn redact_secrets(input: &str) -> String {
    let after_pass1 = FULL_MATCH_RE.replace_all(input, "<redacted>");
    BEARER_RE.replace_all(&after_pass1, "${prefix}<redacted>").into_owned()
}
```

This explicitly avoids the one-pass alternation that would replace `Bearer <token>` with `<redacted>` (losing the literal "Bearer" prefix the spec requires preserved). REQ-CLAUDE-16a (additive patterns within format_version): adding to pass 1 is a constant edit; adding new prefix-preserving patterns is a new `Lazy<Regex>` + a third pass.

Tests:
- Anthropic key (`sk-ant-`+20 chars) is replaced with `<redacted>`.
- AWS key (`AKIA`+16 caps/digits) is replaced.
- `Bearer <50 chars>` becomes `Bearer <redacted>`.
- A string with no matches passes through unchanged (verbatim).
- A string with multiple matches has all of them redacted.

REQ-CLAUDE-16a (additive): adding a pattern is a const list edit + a new test. No spec coordination needed.

### Step 11: Logging

**Files**: scattered

**Addresses**: REQ-CLAUDE-17.

Per the spec:
- `info!(target: "backend.claude_sdk", "run start", intent_id, dir_name)` at the top of `run`.
- `info!("run end", intent_id, dir_name, duration_ms, status, error_code = ?error_code)` at the end.
- `debug!("turn", kind, seq)` per emitted turn.
- `warn!("unmapped sdk variant", variant_name)` when the mapper hits an unknown message variant.
- `error!("classified error", code, message)` on failure paths (the message is post-redaction).

All emitted via `tracing` so plan 5's structured-log subscriber picks them up.

### Step 12: Static registration entry

**Files**: `src/backend/claude_sdk/mod.rs`

**Addresses**: REQ-BACKEND-12 (registry populated at startup).

`pub fn register(registry: &mut Registry)` is what plan 1 step 7's `Registry::default_with_backends` calls. No initialization-order surprises because the registry is constructed in `main` before any worker runs.

### Step 13: Tests

**Files**: `src/backend/claude_sdk/tests/`, integration in `tests/integration/claude_sdk_*.rs`

**Expertise**: testing rigor.

Unit tests with a `FakeClaudeTransport`:

- The SDK exposes `ClaudeClient::with_transport(t: Box<dyn Transport>)` (per spec AI Validation). The fake transport replays scripted message sequences.
- Map-to-turn fixture (REQ-CLAUDE-12): scripted assistant message with `[Text("a"), ToolUse, Text("b")]` produces three turns in that order.
- All-text assistant message produces one turn per non-empty block; empty blocks dropped.
- User message with ToolResult produces a `ToolResult` turn; `is_error: true` propagates.
- User message with Text is ignored (no turn emitted).
- System message ignored.
- Result message with both tokens populates `token_usage`; with one token, `token_usage` is `None`.
- Unknown variant logs at `warn` and emits no turn.

Cancellation test (REQ-CLAUDE-14):
- Scripted transport produces 3 turns then awaits a never-fired signal.
- Runner-side cancellation token tripped; assert `interrupt()` was called on the client (mock recording), `disconnect()` was called, return value is `BackendError { code: Cancelled }`, partial turn log has 3 turns.

Error classification test (REQ-CLAUDE-15):
- Inject each SDK error variant; assert the mapped `BackendError.code`.

Redaction test (REQ-CLAUDE-16):
- Inject an SDK error whose message contains `sk-ant-AAA...AAA`; assert `BackendError.message` contains `<redacted>` and not the secret.
- Same for Bearer and AWS patterns.
- Plain message with no patterns passes through.

Override application test (REQ-BACKEND-15 + REQ-CLAUDE-7):
- Build `dir.backend_config = { workspace_dir, system_prompt: "BASE" }`.
- Build intent frontmatter `{ system_prompt: "OVERRIDE" }`.
- Drive through plan 1's `apply_overrides` + `run`; assert the SDK options passed to `ClaudeClient::new` reflect `system_prompt: "OVERRIDE"`.
- Build a second intent with no override; assert SDK options revert to `"BASE"`.

Workspace persistence test (REQ-CLAUDE-8):
- Run intent A whose script (via fake transport) emits a tool_use that "wrote" a marker file. Since the fake transport doesn't actually run tools, the test instead writes a marker file directly in the workspace_dir between intents and asserts the workspace_dir is unchanged before intent B's run.
- Confirms the backend does NOT clean the workspace between runs.

Real-CLI integration test (gated):

- `#[cfg_attr(not(feature = "integration-claude-cli"), ignore)]` or `#[cfg_attr(not(env::var_os("RUN_CLAUDE_INTEGRATION").is_some()), ignore)]`.
- Spins up a temp config with one dir using `claude-sdk` against a real `claude` CLI; drops a trivial intent; asserts the response file exists with `status: succeeded` and a `RunSummary.token_usage.is_some()`.
- This is the only test that contacts the network. CI without `claude` skips it.

90% coverage on `src/backend/claude_sdk/**` from unit tests alone (the network-dependent path is the gated test, not part of coverage).

### Step 14: Validate Against Spec

**Expertise**: fresh-context sub-agent.

Launch `lore-development:plan-reviewer` with this plan and `.lore/work/specs/claude-sdk-backend.md`. Cross-check that the cancellation grace derivation (Step 9) matches the spec's "global minus reserve" wording AND respects the runner-side ceiling (plan 5 step 9 `run_with_grace`). Also verify that the message-mapper's block-order rule is implemented as described (not lost in translation).

After implementation:
- `pr-review-toolkit:silent-failure-hunter` against `src/backend/claude_sdk/runner.rs` — the cancellation path has multiple `let _ =` ignored-error sites that are intentional (per REQ-CLAUDE-14 "best-effort") but should be reviewed for completeness.
- `pr-review-toolkit:code-reviewer` against `src/backend/claude_sdk/error.rs` — secret redaction is the kind of code where a regex bug is silent and dangerous.
- The real-CLI test (Step 13) is the spec's contract with the underlying SDK; if the SDK ships breaking changes, this test catches it before users do.

## Delegation Guide

- **Pre-condition for Step 9:** plan 1 (`foundation-and-backend-trait.md`) must include `cancellation_deadline: Duration` on `ResolvedIntent`. This is now in plan 1's Step 6 ResolvedIntent definition (added during cross-plan review). If plan 1 is implemented before this field lands, Step 9 cannot start. Verify the field exists in `src/backend/mod.rs::ResolvedIntent` before writing `runner.rs`.
- Step 1 (SDK pin): version pin should not move without coordination with Step 13's integration test. A SDK update that changes message variants requires regenerating the mapper (Step 7).
- Step 7 (mapper): the cardinal block-order rule is THE correctness lynchpin. Use a property-based test if practical: random sequences of blocks → assert turn order matches block order regardless of kinds. Property statement: for any sequence of blocks, the emitted turn sequence is a subsequence of the block sequence preserving relative order within each message.
- Step 9 (cancellation): hard-abort orphan subprocess (REQ-CLAUDE-14a) is a documented limitation, not a bug. Reviewers should not "fix" this without changing the spec.
- Step 10 (redaction): regex correctness matters here. The Bearer pattern is the trickiest because of group-capture vs. literal-prefix. Reviewer should specifically test that `Bearer\s+\S+` doesn't redact too aggressively.
- Step 14: `lore-development:plan-reviewer`, `pr-review-toolkit:silent-failure-hunter`, `pr-review-toolkit:code-reviewer`.

## Open Questions

- Exact `claude-agent-sdk-rs` API: this plan uses spec-level names (`ClaudeClient`, `ClaudeAgentOptions`, `Message`, `ContentBlock`). The crate's actual surface may differ. First implementation step (after Step 1's pin) is to read the crate docs and adjust symbol references; structural plan stays the same.
- The "reserve" in `cancellation_grace_secs - reserve`: REQ-CLAUDE-5 says "minus a small reserve" without quantifying. Defaulted to 1 second. Bump if integration testing shows interrupts that take 800-1200 ms regularly.
- `mcp_servers` shape (REQ-CLAUDE-5): treated as `serde_json::Value` (opaque). If the SDK rejects values it can't deserialize, the failure surfaces as an SDK error (Internal classification). Documented limitation; revisit if MCP becomes a primary use case.
- Real-CLI integration test gating: feature flag (`integration-claude-cli`) vs env var (`RUN_CLAUDE_INTEGRATION`). Plan defaults to env var since CI workflows typically set env vars for credentialed jobs. Confirm during implementation.
