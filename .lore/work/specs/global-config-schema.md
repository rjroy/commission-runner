---
title: Global Config Schema
date: 2026-05-08
status: approved
tags: [config, schema, toml, runner, operator-interface]
modules: [commission-runner]
related: [.lore/work/specs/commission-runner-service.md, .lore/work/specs/backend-trait.md]
req-prefix: CONFIG
---

# Spec: Global Config Schema

## Overview

The global config file is the single operator-facing description of what the commission-runner service runs. It declares the watched intent directories, the backend each one uses with its full backend-specific block, the location of the shared state DB, and a small set of service-wide defaults (logging, cancellation deadline). The file is TOML, strictly validated, schema-versioned, and supports `${ENV_VAR}` interpolation for secrets.

This spec defines the shape, validation rules, path resolution semantics, hot-reload semantics, and error reporting expected of the config layer. It does not define the schema of any individual backend's config block (those live in concrete backend specs and are validated through the backend's declared JSON Schema per backend-trait spec REQ-BACKEND-14).

## Entry Points

- The service binary takes a CLI argument naming the config file path. The file is loaded once at startup (parent spec REQ-RUNNER-2).
- The same file is watched for changes and re-evaluated on modification (parent spec REQ-RUNNER-3).
- Operators edit the file directly with any text editor; no companion tool is required.

## Requirements

### File format and location

- REQ-CONFIG-1: The config file is TOML (RFC-conformant).
- REQ-CONFIG-2: The file path is supplied to the binary via a single required CLI flag (e.g., `--config <path>`). There is no implicit default lookup. If the flag is absent or the file is missing, the service exits with a non-zero status and a clear error.
- REQ-CONFIG-3: Relative paths inside the config file are resolved against the config file's parent directory, not the process working directory. Absolute paths are used as-is. Tilde expansion (`~`) is not supported.

### Schema versioning

- REQ-CONFIG-4: The config file declares an explicit `schema_version` integer at the top level. The current version is `1`. Three error cases are fatal load errors with distinct, stable diagnostic messages:
  - **Missing**: no `schema_version` key. Message form: `schema_version: required field missing`.
  - **Wrong type**: present but not an integer (e.g., string, float, table). Message form: `schema_version: expected integer, got <type>`.
  - **Unsupported version**: a valid integer that this binary does not recognize. Message form: `schema_version: unsupported version <N>; this binary supports version 1`.
  These exact phrasings are not required, but the three cases MUST be distinguishable in the diagnostic so operators and tests can rely on the difference.
- REQ-CONFIG-5: Adding a new optional field within an existing schema version is a non-breaking change (additive). Renaming or removing a field, or changing field semantics, requires bumping `schema_version` and adding migration documentation. The runner does not auto-migrate older versions in v1; operators see an explicit upgrade error referencing the version mismatch.

### Strict validation

- REQ-CONFIG-6: Unknown fields at any level (top-level, `[globals]`, per-dir block, per-backend block) are a fatal load error. Error messages name the offending field, its path within the document, and the file/line if available.
- REQ-CONFIG-7: Required fields missing from the document, or fields present with the wrong type, are fatal load errors with the same precision (path, expected vs. actual, file/line).
- REQ-CONFIG-8: A backend's per-backend block is validated against the JSON Schema declared by the backend in the registry (per backend-trait spec REQ-BACKEND-14) before the backend's factory is invoked.

### Top-level shape

- REQ-CONFIG-9: The top-level document contains at minimum:
  - `schema_version` (integer, required)
  - `[globals]` table (optional; absent means defaults apply)
  - `[[intent_dirs]]` array of tables (zero or more; an empty config validates and produces an idle service)
- REQ-CONFIG-10: No other top-level fields are permitted in `schema_version: 1`.

### Globals

- REQ-CONFIG-11: `[globals]` exposes the following fields, all optional with documented defaults:
  - `state_db_path` (string path; default `./commission-runner.state.db` relative to config file)
  - `log_level` (string: `error | warn | info | debug | trace`; default `info`)
  - `log_format` (string: `text | json`; default `text`)
  - `cancellation_deadline_secs` (integer ≥ 1; default `5`; used when a backend doesn't specify its own)
- REQ-CONFIG-12: There is exactly one shared state DB for the running service instance. No per-dir override exists. An operator who needs separate state stores runs separate service instances against separate config files.

### Intent directory blocks

- REQ-CONFIG-13: Each `[[intent_dirs]]` entry has the following fields:
  - `name` (string, required, unique across the document; kebab-case recommended; used in logs and error messages)
  - `intent_dir` (string path, required; must exist and be a readable directory at load time)
  - `response_dir` (string path, required; created if missing, must be writable)
  - `backend` (string selector, required; must match a registered backend per backend-trait spec REQ-BACKEND-13)
  - `backend_config` (table, required; opaque to the runner, validated against the backend's JSON Schema per REQ-CONFIG-8)
- REQ-CONFIG-14: `name` uniqueness is enforced across the whole document. Duplicate names are a fatal load error.
- REQ-CONFIG-15: `intent_dir` and `response_dir` MAY be identical or distinct paths. They MAY overlap with paths used by other intent_dirs entries, but doing so is operator responsibility (the runner does not de-duplicate file events across overlapping watches and will warn at load time).

### Secrets and interpolation

- REQ-CONFIG-16: String fields support `${ENV_VAR}` interpolation. The runner resolves env vars at load time (and at every reload). Unresolved (unset) env vars referenced in the document are fatal load errors with the offending field path.
- REQ-CONFIG-17: Interpolation rules:
  - `${VAR}` resolves to the value of env var `VAR` (REQ-CONFIG-16 governs missing-var behavior).
  - The value of a resolved env var is a literal string; nested `${...}` patterns inside an env var's value are not re-interpolated.
  - `$${VAR}` emits the literal text `${VAR}`. The leading `$$` is a single escape that consumes both characters.
  - Any other occurrence of `$` (e.g., `$5`, `$VAR` without braces, `$$` not followed by `{`) is a literal `$` with no special meaning. Only the explicit forms above are recognized.
- REQ-CONFIG-18: Interpolation applies only to TOML string values. Integer, boolean, and array fields do not interpolate (operators must supply the correct typed value).
- REQ-CONFIG-19: Any field whose resolved value came from `${ENV_VAR}` interpolation is treated as sensitive and never appears verbatim in any log output, including the startup summary (REQ-CONFIG-24), error diagnostics, debug logs, and reload reports. The runner emits the field path and a redaction marker (e.g., `<redacted>`) in place of the value. This rule is independent of the field's name; the trigger is "this value came from interpolation," not "this field looks like a secret." A field whose literal value is written directly in the TOML (no interpolation) is logged normally.

### Hot-reload semantics

- REQ-CONFIG-20: On config file modification (parent spec REQ-RUNNER-3), the runner re-parses, re-validates, and re-resolves env interpolation. A successful reload updates the running dir set and per-dir settings; a failed reload is logged at error level and the previous valid configuration remains active.
- REQ-CONFIG-21: A reload that adds a new `[[intent_dirs]]` entry starts a worker for it. A reload that removes an entry drains and stops the worker (current intent finishes; queue is discarded). A reload that modifies a retained entry applies as follows:
  - Changes to `intent_dir`, `response_dir`, `backend`, or `backend_config` cause that dir's worker and backend instance to be drained and rebuilt. "Drain" means: the current in-flight intent (if any) completes against the old backend instance using the old config; new intents observed during the drain wait until the new backend is constructed; only then is the old instance dropped. This matches parent spec REQ-RUNNER-3's "modified per-dir settings are applied to subsequent intents only" and the dir-removal drain in the parent spec.
  - Changes to `name` are treated as a remove + add (workers do not survive a name change).
- REQ-CONFIG-21a: A reload where `intent_dir` references a path that no longer exists (deleted between reloads) is a fatal reload error: the previous valid configuration remains active and the operator is alerted. The runner does not silently disable a dir whose path vanished.
- REQ-CONFIG-22: Changes to `[globals]` apply at the granularity of each global field on next use:
  - `log_level` and `log_format` apply immediately to subsequent log events.
  - `cancellation_deadline_secs` applies to subsequent runs only.
  - `state_db_path` is immutable at runtime: a hot-reload that changes it is a fatal load error (the previous valid config remains; operator must restart).
- REQ-CONFIG-22a: When a single reload contains both `[globals]` changes and per-dir changes that trigger a backend rebuild (REQ-CONFIG-21), the new global values are in effect by the time the new backend instance is constructed. The reload is logically atomic: parse, validate, then apply all changes against the new global values. There is no observable interleaving where a rebuilt backend sees the old globals.

#### v1 implementation notes (non-normative)

- `log_format` is locked at the first subscriber init and is NOT reloaded in v1. Edits to `globals.log_format` in the live config take effect only on next service restart. The cost of carrying two concrete formatter types through a `tracing-subscriber` 0.3 reload handle is meaningfully higher than the operator value of switching format on a live process; a later iteration can revisit if the limitation bites. `log_level` IS hot-reloadable per REQ-CONFIG-22. See `src/log.rs` for the type-plumbing detail.

### Error reporting

- REQ-CONFIG-23: Load errors (initial load and hot-reload) produce a single structured diagnostic per problem with: severity, field path, message, and file/line where available. The service emits these to stderr at startup and to the log on hot-reload. Multiple problems are reported together when the parser can collect them; otherwise the first fatal error short-circuits.
- REQ-CONFIG-23a: Non-fatal warnings (e.g., overlapping watch paths per REQ-CONFIG-15, disallowed per-intent override fields per backend-trait spec REQ-BACKEND-15) are emitted to the structured log at `warn` level with a field path and message. Warnings never prevent a config from loading.
- REQ-CONFIG-24: At successful startup the runner logs a one-line summary at `info` level: number of intent dirs loaded, schema_version, log_level, state_db_path. Per-dir details are logged at `debug`.

## Exit Points

| Exit | Triggers When | Target |
|------|---------------|--------|
| Service started | Config loaded and validated successfully | Per-dir workers (parent spec REQ-RUNNER-1) |
| Service exits | Initial load fails | Process exit non-zero with diagnostic to stderr |
| Reload accepted | Hot-reload validates | Workers added/removed/rebuilt per REQ-CONFIG-21 |
| Reload rejected | Hot-reload fails validation | Previous valid config remains; error logged |
| Backend rejected | `backend_config` fails JSON Schema | Affected dir not started or workers stopped (parent spec REQ-RUNNER-6) |

## Success Criteria

- [ ] A minimal valid config (`schema_version = 1` and zero `[[intent_dirs]]`) loads cleanly and the service idles.
- [ ] A config referencing a non-existent `intent_dir` path fails to load with an error pointing at the offending field path and dir name.
- [ ] A typo in any field name (e.g., `responce_dir`) fails to load with an unknown-field error naming the path.
- [ ] A `${MISSING_VAR}` in a string field fails to load with an interpolation error naming the field path and the missing variable.
- [ ] A `${SET_VAR}` in a string field is resolved correctly, and any subsequent log message that quotes the field's value redacts it.
- [ ] Two `[[intent_dirs]]` entries with the same `name` fail to load.
- [ ] Editing the file at runtime to add an intent dir starts a new worker; removing it drains the worker; modifying its `backend_config` while an intent is in flight allows the in-flight intent to complete on the old backend, then constructs the new backend before the next intent runs.
- [ ] Editing `state_db_path` at runtime is rejected as a fatal reload error and the previous config continues running.
- [ ] An invalid TOML syntax error reports file/line and does not partially load.
- [ ] An empty `[[intent_dirs]]` table with `backend = "unknown"` (a selector not in the registry) fails to load with a clear "no such backend" error.

## AI Validation

**Defaults** (apply unless overridden):
- Unit tests with mocked filesystem and env. No real disk DB, no real env mutation across tests.
- 90%+ coverage on the parser, validator, env interpolator, and reload diff logic.
- Code review by fresh-context sub-agent.

**Custom**:
- A property-based test for env interpolation: random valid TOML strings with random `${VAR}` patterns; assert idempotence and that `$${VAR}` always escapes.
- A reload-diff test fixture: load config A, hot-reload to config B, assert which workers were started, stopped, or rebuilt according to REQ-CONFIG-21.
- A redaction test: any log line that includes the value of a field that came from `${VAR}` interpolation must show a redaction marker, never the resolved value.
- A schema-version test asserts that loading a config with a future `schema_version` (e.g., `2`) produces a clear "unsupported version" error rather than a partial parse.

## Constraints

- TOML parsed with a Rust crate that supports preserve-on-error position info (concrete crate is implementation choice; spec only requires file/line in errors).
- Strict-mode parsing (deny unknown fields) is required; the runner uses serde with `deny_unknown_fields` or equivalent.
- Backend-specific blocks are opaque to the runner; their content is governed by each backend's declared JSON Schema.
- The state DB choice (sqlite or otherwise) is a separate stub [STUB: state-db-choice]; this spec only governs the file path and that there is exactly one such DB per service instance.
- This spec does not define the field set of any specific backend's `backend_config`. Concrete backend specs do.

## Context

Resolves the [STUB: global-config-schema] referenced by the commission-runner-service spec. Touches the backend-trait spec at REQ-BACKEND-13 (selector resolution) and REQ-BACKEND-14 (per-backend schema validation).

Adjustments inherited by parent specs:
- Confirms parent REQ-RUNNER-4: state DB is a single shared instance, no per-dir override (the "or shared default" wording in REQ-RUNNER-4 is now resolved as "shared, period").

Stubs spawned by this spec:
- None new. Existing related stubs: [STUB: state-db-choice], [STUB: claude-sdk-backend], [STUB: response-format].
