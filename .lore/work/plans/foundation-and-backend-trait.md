---
title: "Implementation plan: foundation and backend trait"
date: 2026-05-08
status: approved
tags: [plan, backend, trait, foundation, rust, tokio]
modules: [commission-runner]
related: [.lore/work/specs/backend-trait.md, .lore/work/specs/commission-runner-service.md, .lore/work/audits/foundation-and-backend-trait.md]
---

# Plan: Foundation and Backend Trait

This is plan 1 of 6 for the commission-runner. It establishes the project skeleton (Cargo, lints, runtime, logging seam, error type) and implements the backend-trait spec end-to-end. Subsequent plans (state DB, response format, config, runner orchestration, Claude SDK backend) all link against the trait and module layout introduced here.

## Spec Reference

**Spec**: `.lore/work/specs/backend-trait.md`

Requirements addressed:

- REQ-BACKEND-1 (`run` shape: intent + cancellation + sink → summary or error) → Steps 5, 6
- REQ-BACKEND-2 (object-safe trait) → Step 6
- REQ-BACKEND-3 (`Send + Sync`) → Step 6
- REQ-BACKEND-4 (incremental turn delivery via sink) → Step 5
- REQ-BACKEND-4a (sink closed before `run` returns; turns post-return are contract violation) → Steps 5, 9
- REQ-BACKEND-5 (sink backpressure; no drop or reorder) → Step 5
- REQ-BACKEND-6 (closed turn-kind set) → Step 4
- REQ-BACKEND-7 (runner-attributed seq, backend-attributed ts) → Steps 4, 5
- REQ-BACKEND-8 (`RunSummary`: status, optional token_usage all-or-nothing, mandatory `duration_ms`) → Step 5
- REQ-BACKEND-8a (RunSummary additive evolution) → Step 5
- REQ-BACKEND-9 (`BackendError` codes + mandatory `duration_ms` + advisory retryable) → Step 5
- REQ-BACKEND-10 (panic → BackendError internal at runner) → Step 10 (the trait permits well-behaved conversion; runner-side catch is plan 5)
- REQ-BACKEND-11 (cancellation token observation + grace deadline + hard-abort) → Step 6 (trait shape only); runner-side enforcement is plan 5
- REQ-BACKEND-12 (runtime registry, populated at startup) → Step 7
- REQ-BACKEND-13 (kebab-case selectors; unknown selector is a config error) → Step 7
- REQ-BACKEND-14 (each backend declares JSON Schema for its config) → Steps 7, 8
- REQ-BACKEND-15 (override-allowed set is registry metadata, runner applies overrides) → Steps 7, 10
- REQ-BACKEND-16 (one instance per dir, reused across intents) → Step 6 (trait permits; runner-side reuse is plan 5)
- REQ-BACKEND-17 (no concurrent `run` per instance; backends may assume serial) → Step 6 (documented contract)
- REQ-BACKEND-18 (instance dropped on dir removal/restart/shutdown; no separate shutdown hook) → Step 6 (Drop is the only hook)
- REQ-BACKEND-19 (factory failure → BackendError; runner reports failed-to-start) → Step 7
- REQ-BACKEND-20 (versioning: turn enum closed, summary additive, breaking changes coordinated) → Steps 4, 5

Cross-cutting project setup that this plan also delivers (no spec REQ, derived from constraints across all 6 specs):

- Cargo manifest, workspace layout, `.gitignore` additions, `rust-toolchain.toml` (latest stable).
- Tokio multi-thread runtime; `tracing` + `tracing-subscriber` for structured logs.
- Crate-wide `Error` enum with `thiserror`.
- Lint config (clippy, rustfmt) and CI hooks (deferred to plan 5; this plan installs the lints, plan 5 wires CI).

## Codebase Context

Greenfield. The `.lore/` directory and `.gitignore` already exist; no Cargo manifest, no `src/`. This plan introduces the entire crate skeleton.

Module layout introduced here (referenced by all subsequent plans):

```
commission-runner/
├── Cargo.toml
├── rust-toolchain.toml
├── src/
│   ├── main.rs          # CLI entry — placeholder in this plan, fleshed out in plans 2 (state CLI) and 5 (serve)
│   ├── lib.rs           # pub re-exports for integration tests
│   ├── error.rs         # crate-wide error
│   ├── log.rs           # tracing-subscriber setup (placeholder; configured by globals in plan 4)
│   ├── backend/
│   │   ├── mod.rs       # Backend trait, RunSummary, BackendError, turn enum, Sink
│   │   ├── registry.rs  # selector → factory + JSON Schema + override-allowed list
│   │   ├── schema.rs    # JSON Schema validation wrapper
│   │   └── fake.rs      # FakeBackend test fixture (cfg(any(test, feature = "test-fixtures")))
│   ├── config/          # plan 4
│   ├── state/           # plan 2
│   ├── response/        # plan 3
│   └── runner/          # plan 5
└── tests/               # integration tests, populated by plans 2-6
```

Why a single crate (not a workspace): the spec set is internally cohesive — every module references at least one other. A multi-crate workspace forces premature interface boundaries and slows iteration. Revisit if/when a second binary or a published library emerges.

## Implementation Steps

### Step 1: Cargo skeleton and toolchain

**Files**: `Cargo.toml`, `rust-toolchain.toml`, `.gitignore`, `clippy.toml` (optional), `rustfmt.toml`

**Addresses**: project setup (no REQ); enables every subsequent step.

Create `Cargo.toml` with:
- `[package]` name `commission-runner`, edition 2021, version 0.1.0, authors, license deferred
- `[[bin]]` name `commission-runner` pointing at `src/main.rs`
- `[lib]` pointing at `src/lib.rs` so integration tests in `tests/` can `use commission_runner::*`
- `[dependencies]`: `tokio` (full feature set), `tokio-util` (CancellationToken), `tracing`, `tracing-subscriber` (env-filter + json), `thiserror`, `serde` (derive), `serde_json`, `async-trait`, `futures` (for stream combinators), `jsonschema` (latest stable; chosen for Draft-7 + Draft 2020-12 support and pure Rust), `chrono` (RFC 3339 timestamps with `serde` feature)
- `[dev-dependencies]`: `tokio-test`, `tempfile`
- `[features]`: `test-fixtures = []` so the FakeBackend can be exposed to integration tests in other plans without leaking into release builds

Pin `rust-toolchain.toml` to `stable` (channel only; no version pin yet — let `cargo update` drive). Per the user's reproducible-builds rule, lock files are committed separately when they appear.

Add to `.gitignore`: `/target`, `**/*.rs.bk`, `Cargo.lock` is committed (binary crate convention).

`rustfmt.toml`: `edition = "2021"`, `imports_granularity = "Module"`, `group_imports = "StdExternalCrate"`.

`clippy.toml` (optional): `cognitive-complexity-threshold = 25`.

Lint enforcement in `src/lib.rs` (Step 2) via `#![warn(clippy::pedantic, clippy::nursery, missing_docs)]` — restricted to `warn` not `deny` so iteration isn't blocked, but every PR must address.

### Step 2: Crate root and entry stubs

**Files**: `src/lib.rs`, `src/main.rs`, `src/error.rs`, `src/log.rs`

**Addresses**: project setup; foundation for subsequent steps.

`src/lib.rs`:
- Module declarations: `pub mod backend; pub mod error; pub mod log;` (other modules added by their owning plans).
- Crate-level lints (Step 1).
- Re-export `error::Error` and `error::Result`.

`src/error.rs`:
- `pub enum Error` with `thiserror::Error` derive. Variants seeded for each module added: `Backend(#[from] backend::BackendError)`, `Config(...)`, `State(...)`, `Response(...)`, `Io(#[from] std::io::Error)`, `Json(#[from] serde_json::Error)`, etc. Plans 2-6 add their variants when they introduce their modules.
- `pub type Result<T> = std::result::Result<T, Error>;`.

`src/log.rs`:
- `pub fn init_default()` that installs a `tracing_subscriber::fmt` layer with `EnvFilter::from_default_env().add_directive(LevelFilter::INFO.into())` for early-startup logs. Plan 4 replaces this with config-driven setup.

`src/main.rs`:
- Minimal `#[tokio::main]` async fn that calls `log::init_default()` and exits with a "no command implemented yet" error. Plan 2 hooks the `state` subcommand; plan 5 hooks `serve`.

Smoke test: `cargo build` succeeds, `cargo run` exits non-zero with the placeholder message.

### Step 3: Backend module skeleton and re-exports

**Files**: `src/backend/mod.rs`

**Addresses**: container for steps 4-10.

Declare child modules: `pub mod registry; pub mod schema;` and `#[cfg(any(test, feature = "test-fixtures"))] pub mod fake;`.

Re-export the trait, types, registry, and turn enum from `mod.rs` for ergonomic external use.

### Step 4: Closed turn-kind set with seq + timestamp

**Files**: `src/backend/mod.rs`

**Addresses**: REQ-BACKEND-6, REQ-BACKEND-7, REQ-BACKEND-20 (closed set).

Define:

- `pub enum Turn` with three variants matching REQ-BACKEND-6 exactly:
  - `Message { role: MessageRole, text: String }`
  - `ToolCall { id: String, name: String, arguments: serde_json::Value }`
  - `ToolResult { call_id: String, result: serde_json::Value, is_error: bool }`
- `pub enum MessageRole { Assistant, User, System }`.
- `pub struct StampedTurn { seq: u64, ts: chrono::DateTime<chrono::Utc>, turn: Turn }` — the on-the-wire shape between backend and runner. The backend stamps `ts`; the runner stamps `seq` (assigned by the sink at receive time).

`Turn` and `StampedTurn` derive `Debug`, `Clone`, `serde::Serialize`, `serde::Deserialize`. The on-disk JSONL shape (response-format spec REQ-RESPONSE-9) is plan 3's concern; this step only fixes the Rust shape.

Document in module-level doc comment: "Adding a variant to `Turn` is a coordinated breaking change across this crate, the response format spec REQ-RESPONSE-9, and every concrete backend (REQ-BACKEND-20)."

### Step 5: RunSummary, BackendError, and the sink

**Files**: `src/backend/mod.rs`

**Addresses**: REQ-BACKEND-1, REQ-BACKEND-4, REQ-BACKEND-4a, REQ-BACKEND-5, REQ-BACKEND-7 (sink stamps seq), REQ-BACKEND-8, REQ-BACKEND-8a, REQ-BACKEND-9, REQ-BACKEND-20.

Types:

- `pub struct TokenUsage { pub input: u64, pub output: u64, pub total: u64 }` — REQ-BACKEND-8 forbids partial reporting, so `Option<TokenUsage>` carries the absent-vs-zero distinction.
- `#[non_exhaustive] pub struct RunSummary { pub token_usage: Option<TokenUsage>, pub duration_ms: u64 }` — `status: succeeded` is implicit by virtue of being on the `Ok` arm. The `non_exhaustive` attribute is REQUIRED, not optional: REQ-BACKEND-8a permits additive optional fields, and this attribute is the structural mechanism that prevents downstream consumers (plans 3, 5, 6) from match-binding the struct in ways a future field addition would break. Construction sites must use the struct-update syntax (`RunSummary { token_usage: ..., duration_ms: ..., ..Default::default() }`) once a default impl exists; for v1 the field set is small enough to construct positionally inside the crate.
- `pub enum BackendErrorCode { Cancelled, Timeout, Auth, Transport, Protocol, Internal }` (closed set per REQ-BACKEND-9).
- `pub struct BackendError { pub code: BackendErrorCode, pub message: String, pub duration_ms: u64, pub retryable: bool }`. Implements `std::error::Error` via `thiserror`.

Sink type: a wrapper around `tokio::sync::mpsc::Sender<StampedTurn>` (bounded channel for backpressure per REQ-BACKEND-5):

- `pub struct TurnSink { tx: mpsc::Sender<StampedTurn>, next_seq: AtomicU64 }`. Hidden by sink ownership: the runner allocates the sink with capacity (plan 5 picks the value, default 16) and clones the sender side for the backend. The receiver lives in the runner.
- `impl TurnSink { pub async fn send(&self, turn: Turn, ts: DateTime<Utc>) -> Result<(), SinkClosed> }`. The sink stamps `seq` here (REQ-BACKEND-7) before forwarding. Closed-channel errors map to a `SinkClosed` newtype the backend treats as a fatal protocol error.
- Closing semantics (REQ-BACKEND-4a): the sink's `Drop` closes the channel. The backend lets the sink go out of scope as the last step of `run`; the runner observes channel close as the signal that no more turns will arrive.

Document in module doc: "Backends must NOT drop or reorder turns. Send-failure is observable; a backend that catches it and continues is in violation."

### Step 6: The `Backend` trait

**Files**: `src/backend/mod.rs`

**Addresses**: REQ-BACKEND-1, REQ-BACKEND-2, REQ-BACKEND-3, REQ-BACKEND-11 (signature only; runner enforcement is plan 5), REQ-BACKEND-16, REQ-BACKEND-17, REQ-BACKEND-18.

Define:

```rust
#[async_trait::async_trait]
pub trait Backend: Send + Sync {
    async fn run(
        &self,
        intent: &ResolvedIntent,
        cancel: CancellationToken,
        sink: TurnSink,
    ) -> Result<RunSummary, BackendError>;
}
```

Where:
- `ResolvedIntent` is a struct produced by the runner:
  ```rust
  pub struct ResolvedIntent {
      pub intent_id: u64,
      pub dir_name: String,
      pub body: String,
      pub frontmatter: serde_json::Value,        // converted from YAML at the dispatch boundary in plan 5
      pub resolved_config: serde_json::Value,    // post-override, post-schema-validation
      pub cancellation_deadline: std::time::Duration,  // snapshot of globals.cancellation_deadline_secs at dispatch start (plan 5 step 6)
  }
  ```
  The `resolved_config` field is the per-backend config block AFTER the runner has applied allowed overrides (REQ-BACKEND-15) and AFTER JSON Schema validation (REQ-BACKEND-14). Backends consume it as `serde_json::Value` and deserialize into their own typed config; this keeps the trait surface free of generics. The `frontmatter` field is `serde_json::Value` (not `serde_yaml::Value`) so this crate has NO `serde_yaml` dependency on the trait surface — plan 5's dispatch reads the YAML frontmatter, converts to JSON via `serde_json::to_value(serde_yaml_parsed_value)`, and hands the JSON to backends. The `cancellation_deadline` field carries the per-run grace deadline; plan 6 (Claude SDK backend) reads it; plans 5 and 6 agreed on this seam during plan-reviewer cross-check.
- `CancellationToken` is `tokio_util::sync::CancellationToken`.
- `Box<dyn Backend>` is the dispatch shape (REQ-BACKEND-2 object-safety).

REQ-BACKEND-3 (`Send + Sync`) is enforced by the trait bound. REQ-BACKEND-16 (one instance per dir, reused) is a runner-side guarantee documented in the trait's module doc; backends MAY assume serial calls per REQ-BACKEND-17.

REQ-BACKEND-18 (no separate shutdown hook): the trait deliberately does NOT have a `shutdown()` method. Implementations that need teardown rely on `Drop`.

REQ-BACKEND-11 (cancellation): the trait's contract requires backends to observe `cancel` at every plausibly-blocking await. Runner-side hard-abort enforcement (the deadline) is plan 5; this step only fixes the trait surface.

Add a `compile_test_object_safe` doctest (or a `tests::trait_is_object_safe` test that constructs `let _: Box<dyn Backend> = todo!();`) to fail compilation early if anyone makes the trait non-object-safe.

### Step 7: Registry: selector → factory + schema + override list

**Files**: `src/backend/registry.rs`

**Addresses**: REQ-BACKEND-12, REQ-BACKEND-13, REQ-BACKEND-14, REQ-BACKEND-15, REQ-BACKEND-19.

Types:

- `pub struct BackendEntry { factory: BoxedFactory, config_schema: serde_json::Value, override_allowed: Vec<String> }` where `BoxedFactory = Box<dyn Fn(&serde_json::Value) -> Result<Box<dyn Backend>, BackendError> + Send + Sync>`. `config_schema` is the JSON Schema document (REQ-BACKEND-14). `override_allowed` is the list of field names overridable per-intent (REQ-BACKEND-15).
- `pub struct Registry { entries: HashMap<String, BackendEntry> }`.

Methods:
- `pub fn new() -> Self` — empty registry.
- `pub fn register(&mut self, selector: &str, entry: BackendEntry) -> Result<(), RegistryError>`. Selector must be kebab-case (REQ-BACKEND-13); duplicate registration is an error.
- `pub fn lookup(&self, selector: &str) -> Result<&BackendEntry, RegistryError>`. Unknown selector returns `RegistryError::UnknownSelector` — the runner translates this to a per-dir failed-to-start (parent spec REQ-RUNNER-6, applied in plan 5).
- `pub fn build(&self, selector: &str, config: &serde_json::Value) -> Result<Box<dyn Backend>, BackendError>`. Looks up the entry, validates `config` against `entry.config_schema` (Step 8), then invokes `entry.factory(config)`. Factory failures (REQ-BACKEND-19) propagate as `BackendError`.

Static initialization (REQ-BACKEND-12): the registry is constructed once at service startup. Plan 5 owns the construction site (`runner::main`); plan 6 owns the registration of `claude-sdk`.

This plan ships:

```rust
pub fn default_with_backends() -> Registry {
    let r = Registry::new();
    // TODO(plan-6): r.register("claude-sdk", claude_sdk::entry()).expect("register claude-sdk");
    r
}
```

The body returns `Registry::new()` and nothing else — a single TODO comment marks where plan 6 will add the line. This compiles cleanly without plan 6's module existing. Unit tests in this plan drive the registry via direct `register()` calls with `FakeBackend` entries.

Selector kebab-case validation: a tiny regex `^[a-z][a-z0-9-]*$`. Reject at `register` time (compile-time would be nicer but isn't possible for string keys).

### Step 8: JSON Schema validation wrapper

**Files**: `src/backend/schema.rs`

**Addresses**: REQ-BACKEND-14, supports REQ-CONFIG-8 (plan 4 calls into this).

Wrap the `jsonschema` crate behind a small surface:

- `pub fn compile(schema: &serde_json::Value) -> Result<CompiledSchema, SchemaError>`.
- `pub struct CompiledSchema(jsonschema::JSONSchema)` (or equivalent) that exposes `pub fn validate(&self, value: &serde_json::Value) -> Result<(), Vec<SchemaError>>`.

`SchemaError` carries field path + message + expected/actual where the underlying crate exposes them, so plan 4's REQ-CONFIG-7 diagnostic precision is satisfied without re-implementing JSON pointers.

Why wrap: keeps the `jsonschema` crate version swap localized, and gives plan 4 a stable error shape that maps onto its diagnostic format.

### Step 9: FakeBackend test fixture

**Files**: `src/backend/fake.rs`

**Addresses**: AI Validation in backend-trait spec; supports tests in plans 3, 4, 5.

Behind `#[cfg(any(test, feature = "test-fixtures"))]`:

- `pub struct FakeBackendScript { pub turns: Vec<Turn>, pub outcome: FakeOutcome }`
- `pub enum FakeOutcome { Success { token_usage: Option<TokenUsage> }, Failure { code: BackendErrorCode, message: String }, Cancellable, Panic }` — `Cancellable` waits on the cancellation token forever and resolves to `cancelled` when tripped; `Panic` panics inside `run` to exercise REQ-BACKEND-10 panic isolation in plan 5.
- `pub struct FakeBackend { script: Mutex<VecDeque<FakeBackendScript>> }`. Factory: `Box::new(|_config: &serde_json::Value| Ok(Box::new(FakeBackend::new(scripts)) as Box<dyn Backend>))`.
- `impl Backend for FakeBackend` walks the script: for each turn, send through the sink with `chrono::Utc::now()`; on outcome, return `Ok(RunSummary)` or `Err(BackendError)` (with `duration_ms` measured per REQ-BACKEND-8/9).

Document: "Each `run` consumes one script from the queue. Tests that need N runs queue N scripts."

### Step 10: Override application helper (registry → resolved config)

**Files**: `src/backend/mod.rs` (helper) or `src/backend/registry.rs`

**Addresses**: REQ-BACKEND-15.

Helper that the runner calls before `Registry::build` to merge per-intent frontmatter overrides into the dir-level resolved config:

- `pub fn apply_overrides(base_config: &serde_json::Value, intent_frontmatter: &serde_yaml::Value, allowed: &[String]) -> (serde_json::Value, Vec<String>)`.
- Walks the frontmatter as a top-level mapping; for each key in the intent frontmatter that matches a `base_config` field name AND is in `allowed`, merge into a clone of base_config; for each key not in `allowed`, push the field name onto a "ignored overrides" warning list.
- Returns `(resolved, ignored)`. The runner logs `ignored` at `warn` level (REQ-CONFIG-23a in plan 4).

Restrict merge to top-level scalar replacement; nested objects are not merged. This matches what the Claude backend's allowed list looks like (`system_prompt`, `model`, `max_turns`, `permission_mode` per REQ-CLAUDE-7, all scalars).

### Step 11: Test suite for trait, registry, schema, FakeBackend

**Files**: `src/backend/tests.rs` (or inline `#[cfg(test)] mod tests` in each file)

**Expertise**: none specific.

Cover:
- `Backend` trait is object-safe (compile-time test from Step 6).
- `Registry::register` rejects non-kebab-case, rejects duplicates, returns ergonomic errors.
- `Registry::lookup` on an unknown selector produces a deterministic error naming the selector.
- `Registry::build` rejects a config that violates the entry's JSON Schema before the factory is invoked.
- `apply_overrides`:
  - Allowed override is applied; absent allowed key uses base value.
  - Disallowed override is ignored and reported.
  - Frontmatter that is not a mapping is rejected with a clear error.
- `FakeBackend`:
  - Script with N turns delivers them through the sink in order with monotonic seq starting at 1.
  - `Cancellable` script returns `cancelled` within ms of token trip.
  - `Panic` script panics inside `run` (used by plan 5 to verify catch-and-recover).
- Sink:
  - Bounded channel applies backpressure (sender awaits when receiver is paused).
  - Sink close after `run` returns is observable by the receiver (no more turns will arrive).

Coverage target: 90% on `src/backend/**` (per spec AI Validation defaults).

### Step 12: Validate Against Spec

**Expertise**: fresh-context sub-agent.

Launch the `lore-development:plan-reviewer` agent with a prompt referencing this plan and `.lore/work/specs/backend-trait.md`. It reviews requirement coverage, step feasibility, and scope discipline. Findings are addressed before plan 2 begins.

## Delegation Guide

- Step 11 (test suite): no specialized agent; standard implementation.
- Step 12 (validation): `lore-development:plan-reviewer` for spec coverage; once code lands, `pr-review-toolkit:silent-failure-hunter` for the cancellation/sink-close paths (silent error suppression is a known risk class for async stream handling).

The full set of available specialized agents lives in `.lore/lore-agents.md` (not yet present in this project; consult on discovery).

## Open Questions

- `jsonschema` crate version: latest stable supports both Draft 7 and Draft 2020-12. The Claude backend's schema (plan 6) and the global config schema (plan 4) decide which they target. Default: Draft 2020-12 unless the Claude SDK's schema metadata forces otherwise.
- Sink channel capacity: default 16 in this plan; plan 5 may tune based on observed backpressure under realistic backend output rates.
- `apply_overrides` accepts the intent frontmatter as `serde_json::Value`, not `serde_yaml::Value` — plan 5's dispatch handles the YAML→JSON conversion at the dispatch boundary so this crate has no `serde_yaml` dependency on the trait surface. (Resolved during cross-plan review; documented here for tracing.)
