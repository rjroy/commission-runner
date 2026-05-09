---
title: Backend Trait
date: 2026-05-08
status: approved
tags: [trait, backend, agent, plugin-api, rust]
modules: [commission-runner]
related: [.lore/work/specs/commission-runner-service.md]
req-prefix: BACKEND
---

# Spec: Backend Trait

## Overview

The Backend trait is the contract every agent implementation honors so the commission-runner service can dispatch intents without knowing whether the agent is a Claude Agent SDK loop, a CLI subprocess, or an HTTP call. The trait fixes the shape of inputs (intent + resolved config), outputs (an incremental stream of turns plus a final structured summary), cancellation semantics, and lifecycle. It is the seam between the runner's lifecycle/state machinery and any concrete agent implementation.

This spec defines the trait contract and the registry that maps configuration selectors to concrete backend instances. It does not define any specific backend (those are separate specs, e.g., [STUB: claude-sdk-backend]).

## Entry Points

- The runner constructs a backend instance once per intent directory at the moment that directory's worker starts (on service startup, on hot-reload add, or on retry after a config error). Construction goes through the registry.
- The runner invokes the backend's `run` operation once per intent processed by that directory's worker.
- The runner signals cancellation via a cancellation token when shutting down, draining a removed directory, or otherwise aborting an in-flight run.

## Requirements

### Trait shape

- REQ-BACKEND-1: Backends implement an async `run` operation that takes (a) a borrowed reference to the intent (frontmatter, body, and the resolved config produced by the runner after applying any allowed per-intent overrides per REQ-BACKEND-15), (b) a cancellation token, and (c) a turn sink the backend writes turns into. The operation returns either a final structured summary on success or a structured error on failure.
- REQ-BACKEND-2: The trait is object-safe so that the runtime registry (REQ-BACKEND-12) can hold heterogeneous backends behind a uniform interface (`Box<dyn Backend>` or equivalent). Associated types and generic methods that prevent object-safety are not permitted on the dispatch surface.
- REQ-BACKEND-3: The trait requires `Send + Sync` so that backend instances can be held by tokio tasks and shared across cancellation-aware contexts.

### Turn streaming

- REQ-BACKEND-4: Turns are delivered to the runner incrementally through the sink as the backend produces them, not buffered until the end of the run. The runner is responsible for persisting turns to the response file as they arrive (see parent spec REQ-RUNNER-17).
- REQ-BACKEND-4a: The backend closes the sink before returning from `run`. The runner treats the `run` return value as definitive only after the sink is closed; turns observed after `run` returns are a contract violation. Closing the sink does not block on the runner; pending turns already enqueued continue to flow.
- REQ-BACKEND-5: The sink offers backpressure: if the runner is slow to persist a turn, the backend's send awaits until capacity is available. Backends MUST NOT drop or reorder turns.
- REQ-BACKEND-6: The set of turn kinds the trait supports is closed and versioned in this spec. The initial set is:
  - `Message { role: assistant | user | system, text: string }`
  - `ToolCall { id: string, name: string, arguments: structured }`
  - `ToolResult { call_id: string, result: structured, is_error: bool }`
  Any future kind requires a spec amendment. Backends that have richer internal events (thinking traces, status pings) either omit them or fold them into one of the above.
- REQ-BACKEND-7: Each turn carries a runner-attributed monotonic sequence number and a backend-attributed wall-clock timestamp. The runner stamps the sequence; the backend reports the timestamp it observed.

### Final summary

- REQ-BACKEND-8: After the last turn is sent and the sink is closed (REQ-BACKEND-4a), the backend returns a structured `RunSummary` with: terminal status (`succeeded` only on this path), an optional `token_usage` (either fully populated `{ input: int, output: int, total: int }` where each is a non-negative integer (zero permitted, meaning "measured and reported zero"), or entirely absent/`None` meaning "the backend did not measure"; partial reporting is not supported — a backend that has only input or only output treats the result as not measured), and `duration_ms` (integer, backend-measured wall-clock duration of the run in milliseconds; mandatory). The runner maps absent `token_usage` to an absent `token_usage` key in the response frontmatter (response-format spec REQ-RESPONSE-7). Backend-defined fields are not permitted in this struct; backend-specific data goes in turns. The "last assistant text" surfaced in the response file is derived by the runner from the persisted turn log (last `Message { role: assistant }`, or empty if none). Backends do not report it.
- REQ-BACKEND-8a: Optional fields MAY be added to `RunSummary` in future versions without breaking existing backends (additive change). This asymmetry with REQ-BACKEND-20 (closed turn-kind set, no optional fields on existing turn kinds) is deliberate: a `RunSummary` field defaults to "not reported" with no effect on the response log, while a new optional field on a turn kind would silently change the recorded shape of historical-format response files.
- REQ-BACKEND-9: A failed run returns a structured `BackendError` instead of a summary. The error carries: a stable error code (one of: `cancelled`, `timeout`, `auth`, `transport`, `protocol`, `internal`), a human-readable message, `duration_ms` (integer, backend-measured wall-clock duration of the run up to the point of failure, in milliseconds; mandatory, same semantics as `RunSummary.duration_ms` per REQ-BACKEND-8), and an optional retryable flag (advisory only; the runner does not auto-retry per parent spec REQ-RUNNER-22).
- REQ-BACKEND-10: A backend that exits via panic is treated by the runner as a `BackendError { code: internal }` (parent spec REQ-RUNNER-15). Backends are not required to convert panics themselves, but well-behaved implementations should.

### Cancellation

- REQ-BACKEND-11: The cancellation token passed to `run` MUST be observed by the backend at every await point that could plausibly block (network reads, child-process waits, sleeps). On cancellation:
  - The backend stops producing new turns and returns `BackendError { code: cancelled }` within a configurable cancellation deadline (default in the global config; recommended 5 seconds). The deadline is the primary contract; the runner enforces it by hard-aborting the task if exceeded and recording a `cancelled` failure regardless.
  - In-flight turns already sent to the sink remain valid (they were already persisted).
  - The backend MUST NOT swallow cancellation and return success.

### Registry and selection

- REQ-BACKEND-12: A runtime registry maps a backend selector string (declared in the global config) to a factory that produces an instance. The registry is populated once at service startup; backends register themselves via a static initialization mechanism (or are registered explicitly in `main`). The registry is not modified during runtime.
- REQ-BACKEND-13: Selectors are stable identifiers (kebab-case, e.g., `claude-sdk`, `cli-subprocess`). A selector unknown to the registry is a configuration error and prevents the affected directory from starting (parent spec REQ-RUNNER-6 isolates the failure to that dir).
- REQ-BACKEND-14: Each registered backend declares a JSON Schema describing its configuration block. The runner validates the resolved per-directory config against this schema before invoking the factory; validation errors are reported as configuration errors. Backends MAY rely on the runner's schema validation and assume valid input in their factory.
- REQ-BACKEND-15: Each registered backend declares the subset of its config fields that may be overridden via per-intent frontmatter (parent spec REQ-RUNNER-5). This list is registry metadata (alongside the factory and schema), not a trait method. Backends do not handle override enforcement themselves; the runner reads the list from the registry, applies allowed overrides to the resolved config, drops disallowed overrides with a warning, and only then invokes `run`. The trait surface is therefore unaware of overrides.

### Lifecycle

- REQ-BACKEND-16: A backend instance is constructed once per intent directory and reused across all intents processed by that directory's worker. Backends MAY hold long-lived state (HTTP clients, connection pools, caches) across runs.
- REQ-BACKEND-17: The runner does not invoke `run` concurrently on a single backend instance (per-dir worker is serial per parent spec REQ-RUNNER-19). Backends MAY assume sequential `run` calls per instance and need not synchronize internal state for concurrent dispatch.
- REQ-BACKEND-18: A backend instance is dropped when its directory is removed via hot-reload, when the service shuts down, or when the directory is restarted due to config change. A backend MAY implement Drop to release resources; the runner does not provide a separate `shutdown` hook in v1.
- REQ-BACKEND-19: If construction fails (network unreachable, credentials missing, schema-valid but semantically rejected by the backend), the factory returns a structured `BackendError`. The runner reports the dir as failed-to-start and continues with other dirs (parent spec REQ-RUNNER-6).

### Versioning and stability

- REQ-BACKEND-20: The trait, turn enum, summary struct, and error struct are all versioned together. Adding a turn kind, an error code, or a required field is a breaking change requiring a coordinated update to all backends. Adding optional summary fields is permitted; adding optional fields to existing turn kinds is not (would silently change the recorded log shape).

## Exit Points

| Exit | Triggers When | Target |
|------|---------------|--------|
| Backend constructed | Dir worker starts and registry returns a factory | Backend instance held by the dir worker |
| Backend rejected at startup | Selector unknown, schema invalid, or factory errors | Dir reported as failed-to-start (parent spec REQ-RUNNER-6) |
| Run succeeded | `run` returns `Ok(RunSummary)` | Runner writes success response (parent spec REQ-RUNNER-17) |
| Run failed | `run` returns `Err(BackendError)` (incl. `cancelled`) | Runner writes failure response (parent spec REQ-RUNNER-18) |
| Backend dropped | Dir removed, service shutting down, or dir config changed | Drop runs; resources released |

## Success Criteria

- [ ] A backend that emits N turns and returns a summary causes the runner to write a response file containing all N turns in order plus the summary.
- [ ] Cancellation requested mid-run causes the backend to return `cancelled` within the configured cancellation deadline; if the backend exceeds the deadline, the runner hard-aborts the task and still records `cancelled`. No further turns are emitted past the moment the runner observes cancellation completion.
- [ ] A backend whose factory returns an error causes its directory to be reported failed-to-start while other dirs continue normally.
- [ ] A backend whose `run` panics is caught by the runner and recorded as `internal` error; the worker survives and processes the next intent.
- [ ] An intent with frontmatter that overrides an allowed field is processed with the override applied; an override on a disallowed field is logged with a warning and ignored.
- [ ] A configuration value that violates a backend's declared JSON Schema is rejected before the backend factory is invoked.
- [ ] Two intents processed by the same dir worker share the same backend instance (verifiable via a fake backend that counts construction events).
- [ ] A turn sent through the sink while the response writer is paused causes the backend's send to await rather than dropping the turn.

## AI Validation

**Defaults** (apply unless overridden):
- Unit tests with mocked time, cancellation tokens, and an in-memory sink. No real LLM calls.
- 90%+ coverage on trait dispatch, registry, and schema validation paths.
- Code review by fresh-context sub-agent.

**Custom**:
- A `FakeBackend` test fixture implements the trait deterministically: it accepts a script (sequence of turns + final summary or error) and replays it against the sink. All trait/runner integration tests use this.
- A cancellation test asserts: token tripped at turn N causes the backend to stop before turn N+1, the partial log is preserved, and the run resolves to `cancelled` within the bounded window.
- A schema-validation test asserts: an invalid config is rejected with a useful error before factory invocation.
- A panic-isolation test asserts: a backend that panics in `run` does not propagate the panic to the dir worker task; the worker continues.
- A registry test asserts: an unknown selector produces a deterministic configuration error referring to the dir name and the unknown selector string.

## Constraints

- Rust + tokio. The trait's async shape uses tokio's cancellation primitives and async-stream-compatible types.
- The trait is object-safe to support a runtime registry of trait objects.
- Schema validation is JSON Schema (draft TBD in plan). Concrete schema crate selection is implementation detail.
- No dynamic plugin loading in v1. New backends are compiled into the binary and registered statically.
- This spec governs the contract only. Concrete trait Rust signature and registry plumbing are plan territory.

## Context

Parent: `.lore/work/specs/commission-runner-service.md` (Backend Trait corresponds to the [STUB: backend-trait] reference in REQ-RUNNER-13 and REQ-RUNNER-14).

Stubs spawned by this spec:
- [STUB: claude-sdk-backend] - First concrete backend implementation. Defines its config schema, override-allowed fields, and how it maps Claude Agent SDK events to the closed turn-kind set defined here (REQ-BACKEND-6).
- [STUB: response-format] - Persists what the backend produces. Must round-trip the turn kinds (REQ-BACKEND-6) and summary fields (REQ-BACKEND-8) defined here.
