---
title: "Implementation plan: global config schema"
date: 2026-05-08
status: approved
tags: [plan, config, toml, hot-reload, env-interpolation, redaction]
modules: [commission-runner]
related: [.lore/work/specs/global-config-schema.md, .lore/work/plans/foundation-and-backend-trait.md, .lore/work/audits/global-config-schema.md]
---

# Plan: Global Config Schema

This is plan 4 of 6. It implements the global-config-schema spec: the TOML parser, strict validation, env-var interpolation with redaction tracking, schema-version handling, and the hot-reload diff that drives the runner's per-dir worker churn. It depends on plan 1 (registry surface, JSON Schema validator) for per-backend block validation.

## Spec Reference

**Spec**: `.lore/work/specs/global-config-schema.md`

Requirements addressed:

- REQ-CONFIG-1 (TOML, RFC-conformant) → Step 1
- REQ-CONFIG-2 (`--config` flag required, no implicit default lookup) → Step 2
- REQ-CONFIG-3 (relative paths resolved against config file's parent dir; no tilde expansion) → Step 3
- REQ-CONFIG-4 (`schema_version` integer; three distinct error cases) → Step 4
- REQ-CONFIG-5 (additive within version; bump for renames/removals) → noted; enforced by code review of future changes
- REQ-CONFIG-6 (unknown fields are fatal at every level) → Step 5
- REQ-CONFIG-7 (missing required fields, wrong types are fatal with path/expected/actual) → Step 5
- REQ-CONFIG-8 (per-backend block validated against backend's JSON Schema) → Step 8
- REQ-CONFIG-9 (top-level shape: schema_version + globals + intent_dirs) → Step 5
- REQ-CONFIG-10 (no other top-level fields permitted in v1) → Step 5
- REQ-CONFIG-11 (globals: state_db_path, log_level, log_format, cancellation_deadline_secs) → Step 5
- REQ-CONFIG-12 (single shared state DB; no per-dir override) → Step 5 (negative — no field exposed)
- REQ-CONFIG-13 (intent_dir block fields) → Step 5
- REQ-CONFIG-14 (`name` uniqueness across whole document) → Step 7
- REQ-CONFIG-15 (intent_dir / response_dir overlap rules; warn on overlap) → Step 7
- REQ-CONFIG-16 (`${ENV_VAR}` interpolation; missing var is fatal) → Step 6
- REQ-CONFIG-17 (interpolation rules: `${VAR}`, `$${VAR}` escape, raw `$` left literal) → Step 6
- REQ-CONFIG-18 (interpolation only on string values) → Step 6
- REQ-CONFIG-19 (interpolated values are sensitive; redacted in all logs and diagnostics) → Steps 6, 11
- REQ-CONFIG-20 (hot-reload re-parses, re-validates, re-resolves; failure preserves prior valid config) → Step 9
- REQ-CONFIG-21 (add/remove/modify dir reload semantics; drain-and-rebuild on change) → Step 10
- REQ-CONFIG-21a (deleted intent_dir path during reload is fatal reload error) → Step 9
- REQ-CONFIG-22 (globals reload granularity; state_db_path immutable at runtime) → Steps 9, 10
- REQ-CONFIG-22a (single-reload atomicity; rebuilt backend sees new globals) → Step 10
- REQ-CONFIG-23 (structured diagnostic per problem; multiple problems collected when possible) → Step 11
- REQ-CONFIG-23a (warnings: overlapping watch paths, disallowed overrides) → Steps 7, 11
- REQ-CONFIG-24 (one-line startup summary at info; per-dir at debug) → Step 12

Dependencies on other plans:

- Plan 1 owns the registry and the per-backend JSON Schema; this plan calls `Registry::lookup(selector).config_schema` and validates the per-dir `backend_config` block against it.
- Plan 5 owns the hot-reload trigger (filesystem watcher on the config file) and applies the `ConfigDiff` this plan produces.

## Codebase Context

After plans 1-3, `src/backend/`, `src/state/`, `src/response/` exist. This plan introduces `src/config/`:

```
src/config/
├── mod.rs           # public ResolvedConfig + ResolvedConfigView (with redaction predicate)
├── parse.rs         # TOML deserialization with deny_unknown_fields
├── interpolate.rs   # ${VAR} resolver, escape rules, redaction tracking
├── validate.rs      # cross-field checks (uniqueness, paths, JSON Schema dispatch)
├── reload.rs        # diff config A vs config B → ConfigDiff
└── error.rs         # structured ConfigError with field path + diagnostic
```

`src/main.rs` (plan 1+2) gains `--config <path>` as a global clap arg (already in plan 2's CLI scaffold). `src/error.rs` gets `Error::Config(ConfigError)`. `src/log.rs` gains a config-driven `init_from(...)` to replace `init_default()` once a config has loaded.

## Implementation Steps

### Step 1: Cargo dependencies

**Files**: `Cargo.toml`

**Addresses**: REQ-CONFIG-1.

Add `toml` (latest; serde-friendly, supports `deny_unknown_fields`), `serde_path_to_error` (provides field-path on serde errors so REQ-CONFIG-7 diagnostic precision is satisfied without manual path tracking), and `notify` (filesystem watcher used here AND in plan 5; landing the dependency early).

### Step 2: CLI arg + initial load entry point

**Files**: `src/main.rs`, `src/config/mod.rs`

**Addresses**: REQ-CONFIG-2.

Plan 2's clap scaffold already declares `#[arg(long, global = true)] config: PathBuf`. Mark this as required (no default) — clap requires explicit `required = true` on global args that are not optional. The `serve`, `state`, and `db` subcommand handlers all consume the same path.

Public entry point in `src/config/mod.rs`:

```rust
pub fn load(path: &Path, registry: &Registry) -> Result<ResolvedConfig, ConfigError>;
pub fn reload(path: &Path, prior: &ResolvedConfig, registry: &Registry) -> Result<ReloadOutcome, ConfigError>;
```

Both go through the same parse-validate-resolve pipeline; `reload` additionally runs the diff (Step 10).

### Step 3: Path resolution

**Files**: `src/config/parse.rs`

**Addresses**: REQ-CONFIG-3.

Two helpers:

- `pub fn resolve_relative(value: &str, config_dir: &Path) -> PathBuf` — if `value` is absolute, return it; otherwise join with `config_dir` (the parent of the supplied config file path).
- A unit test asserts: tilde paths (`~/foo`) are NOT expanded — they're returned literally, which downstream IO will fail on. This makes the absence of tilde expansion testable per REQ-CONFIG-3.

### Step 4: Schema-version handling

**Files**: `src/config/parse.rs`

**Addresses**: REQ-CONFIG-4.

The TOML parser does a TWO-PASS load:

1. First pass: parse to a generic `toml::Value` and inspect `schema_version` only. Three distinct errors (REQ-CONFIG-4):
   - Missing key → `ConfigError::SchemaVersionMissing`.
   - Present but non-integer → `ConfigError::SchemaVersionWrongType { actual: <type-name> }`.
   - Integer but not `1` → `ConfigError::UnsupportedSchemaVersion { found: i64, supported: 1 }`.
2. Second pass: parse the full document into the strongly-typed `RawConfig` struct using `toml::from_str` + `serde_path_to_error::deserialize` with `deny_unknown_fields` (Step 5).

The two-pass approach ensures schema-version errors are reported as REQ-CONFIG-4 cases (with their distinguishable diagnostics) even when other fields are also wrong; otherwise serde's first error wins and operators get a generic "missing field" instead of the targeted version-error.

The supported version list is currently `[1]`. Adding version 2 requires updating this list AND providing migration documentation (REQ-CONFIG-5); enforced by reviewer checklist.

### Step 5: Strongly-typed deserialization

**Files**: `src/config/parse.rs`

**Addresses**: REQ-CONFIG-6, REQ-CONFIG-7, REQ-CONFIG-9, REQ-CONFIG-10, REQ-CONFIG-11, REQ-CONFIG-12, REQ-CONFIG-13.

```rust
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawConfig {
    pub schema_version: u32,
    #[serde(default)]
    pub globals: RawGlobals,
    #[serde(default)]
    pub intent_dirs: Vec<RawIntentDir>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct RawGlobals {
    pub state_db_path: Option<String>,
    pub log_level: Option<String>,
    pub log_format: Option<String>,
    pub cancellation_deadline_secs: Option<u32>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawIntentDir {
    pub name: String,
    pub intent_dir: String,
    pub response_dir: String,
    pub backend: String,
    pub backend_config: toml::Value,
}
```

`deny_unknown_fields` is set at every level (REQ-CONFIG-6). `serde_path_to_error` wraps deserialization to carry the field path on errors (REQ-CONFIG-7). Each error reports `field path`, `expected type`, and `actual type` (and, where the parser exposes them, file/line — `toml`'s span info is exposed via `toml::Error::span()`).

REQ-CONFIG-12 (single shared DB): there's no per-dir `state_db_path` field on `RawIntentDir`; the absence enforces the requirement structurally.

REQ-CONFIG-10 (no other top-level fields): `deny_unknown_fields` on `RawConfig` rejects them.

The `backend_config` is left as `toml::Value` — opaque at this stage. Step 8 converts it to `serde_json::Value` and passes it to the backend's JSON Schema validator.

### Step 6: Env interpolation

**Files**: `src/config/interpolate.rs`

**Addresses**: REQ-CONFIG-16, REQ-CONFIG-17, REQ-CONFIG-18, REQ-CONFIG-19.

Hand-written parser (regex won't cleanly handle the `$$` escape rule). State machine over the input string:

```
state ::= Literal | DollarSeen | OpenBraceSeen | InVar
```

Algorithm: walk character-by-character.

- In `Literal`: emit chars verbatim until `$` is seen → transition to `DollarSeen`.
Final rules (after consolidating REQ-CONFIG-17):

- `${VAR}` → resolve `VAR` (interpolation).
- `$${VAR}` → emit `${VAR}` literally; the `{...}` is NOT re-interpolated.
- `$<anything-else>` (lone `$` followed by non-`{`, non-`$`) → emit `$` and the next char literally.
- `$$<non-{>` → first `$` emitted literally; second `$` becomes a fresh start (recurse).

State machine refinement:

- In `DollarSeen`:
  - Next char `{` → enter `OpenBraceSeen` (begin interpolation).
  - Next char `$` → peek at char-after:
    - If char-after is `{`: this is the `$${...}` escape. Consume `$$`, emit single `$`, then **immediately resume `Literal` state** so the `{` and following chars (including any `${...}` inside) are emitted byte-for-byte without re-interpolation. The implementer MUST NOT enter `OpenBraceSeen` from this branch; doing so would re-resolve the escaped `${VAR}`.
    - If char-after is anything else: the first `$` is literal-with-no-special-meaning. Emit `$`, consume the first `$`, transition fresh `DollarSeen` for the second `$`.
  - Next char anything else → emit `$` and that char literally; back to `Literal`.
- In `OpenBraceSeen`:
  - Move to `InVar`; accumulate var-name chars.
- In `InVar`:
  - Accumulate until `}`. On `}`, look up env; on success, emit value and mark the emitted byte range as "interpolated" for redaction tracking (REQ-CONFIG-19); on miss, return `ConfigError::EnvVarMissing { name, field_path }` (REQ-CONFIG-16).

Output: a `(String, Vec<Range<usize>>)` pair — the resolved string and the byte ranges within it that originated from interpolation. Plan 5 only ever surfaces the field path (not the byte ranges) when redacting in logs; the ranges are kept for property-test verification.

REQ-CONFIG-18 (only on strings): the interpolator only runs over fields the deserializer knows are `String`. Integer/boolean/array fields aren't passed to it. A unit test confirms a config with `${VAR}` in an integer field fails with a normal type error from the deserializer (the VAR is never resolved).

REQ-CONFIG-17 testing: a property test (per spec AI Validation) generates random valid TOML strings with random `${VAR}` patterns and asserts:
- `$${VAR}` always emits literal `${VAR}` (the second pass would re-resolve, so we test that double-interpolation does not happen).
- `$VAR` (no braces) emits as `$VAR` literally.
- Idempotence: resolving a resolved string with no `${...}` left in it produces the same string.

The redaction tracker: as the interpolator walks the typed config struct, every field whose final resolved string had at least one interpolated range is added to a `HashSet<FieldPath>` carried alongside the resolved config. This is REQ-CONFIG-19's mechanism: a field is "redacted" iff its value has at least one interpolated component, regardless of name.

### Step 7: Cross-field validation

**Files**: `src/config/validate.rs`

**Addresses**: REQ-CONFIG-13 (path existence), REQ-CONFIG-14, REQ-CONFIG-15.

After the typed parse + interpolation, run validation:

- REQ-CONFIG-14: `name` uniqueness across `intent_dirs`. Hash-set check; first duplicate is reported with field path `intent_dirs[i].name` and the prior occurrence's path.
- REQ-CONFIG-13 path checks:
  - `intent_dir`: must exist and be a readable directory at load time. Use `std::fs::metadata` + `is_dir()`. Failures are fatal.
  - `response_dir`: created if missing, must be writable. `std::fs::create_dir_all` then a write-permission probe (try to create a temp file, delete it; or `std::fs::OpenOptions` write-only without create-new in a probe path inside the directory). The probe is done once per dir at validation time, not per intent.
- REQ-CONFIG-13 selector check: `Registry::lookup(backend)` — unknown selector is `ConfigError::UnknownBackend { selector, dir_name }`.
- REQ-CONFIG-15 overlap check: collect all `(intent_dir, response_dir)` paths; warn (not fatal) when any two distinct dirs reference the same canonical path. Implementation: canonicalize each path and compare. The warning carries the two dir names.

`backend_config` schema validation is Step 8; it can run in parallel with these checks since failures are independent.

REQ-CONFIG-23a (warnings): collected into a `Vec<ConfigWarning>` returned alongside the resolved config. Plan 5 logs them at `warn` level after a successful load.

### Step 8: Per-backend JSON Schema validation

**Files**: `src/config/validate.rs`

**Addresses**: REQ-CONFIG-8.

For each `intent_dir`, after Step 7's selector check passes:

- Convert `backend_config: toml::Value` to `serde_json::Value`. Both crates' Value types are structurally similar; a small `toml_to_json` helper handles the conversion (TOML datetimes are converted to RFC 3339 strings; that's the only non-trivial case, and TOML datetimes have no use in our schemas anyway).
- Look up the backend's JSON Schema: `let schema = registry.lookup(&dir.backend)?.config_schema;` and `schema::compile(schema)?` (plan 1 step 8) → `CompiledSchema`.
- `compiled.validate(&json_value)`. Errors are translated into `ConfigError::BackendSchema { dir_name, errors: Vec<SchemaError> }`. Each `SchemaError` carries the field path within `backend_config`, which combines with the dir's path prefix to form the full document path.

REQ-CONFIG-8: this happens BEFORE the backend factory is called. The factory is invoked only by the runner (plan 5) and only after this validation has passed.

### Step 9: ResolvedConfig and ResolvedConfigView

**Files**: `src/config/mod.rs`

**Addresses**: REQ-CONFIG-19 (view exposes redaction predicate), REQ-CONFIG-20, REQ-CONFIG-21a, REQ-CONFIG-22.

```rust
pub struct ResolvedConfig {
    pub schema_version: u32,
    pub globals: ResolvedGlobals,
    pub intent_dirs: Vec<ResolvedIntentDir>,
    pub redacted_fields: HashSet<FieldPath>,    // for REQ-CONFIG-19
    pub warnings: Vec<ConfigWarning>,
}

pub struct ResolvedGlobals {
    pub state_db_path: PathBuf,
    pub log_level: LogLevel,
    pub log_format: LogFormat,
    pub cancellation_deadline_secs: u32,
}

pub struct ResolvedIntentDir {
    pub name: String,
    pub intent_dir: PathBuf,
    pub response_dir: PathBuf,
    pub backend: String,
    pub backend_config: serde_json::Value,
}

pub struct ResolvedConfigView<'a>(&'a ResolvedConfig);

impl ResolvedConfigView<'_> {
    pub fn is_field_redacted(&self, path: &str) -> bool;  // REQ-CONFIG-19 predicate
    pub fn render_for_log(&self, path: &str) -> Cow<'_, str>;  // returns "<redacted>" if redacted, else the value
}
```

`load(...)` returns `ResolvedConfig`. `reload(...)` calls `load` against the new path content and returns `ReloadOutcome::Accepted(ResolvedConfig)` or `ReloadOutcome::Rejected(ConfigError)` (REQ-CONFIG-20: failed reload preserves prior valid config; the runner is responsible for not swapping its in-memory copy).

REQ-CONFIG-21a (deleted intent_dir path during reload): the path-existence check in Step 7 fires identically on initial load and reload. On reload failure, `Rejected` is returned and plan 5 keeps the prior config active.

REQ-CONFIG-22 (state_db_path immutable at runtime): handled by the diff (Step 10).

### Step 10: Reload diff (`ConfigDiff`)

**Files**: `src/config/reload.rs`

**Addresses**: REQ-CONFIG-21, REQ-CONFIG-22, REQ-CONFIG-22a.

```rust
pub struct ConfigDiff {
    pub globals_changed: GlobalsChange,
    pub dirs_added: Vec<ResolvedIntentDir>,
    pub dirs_removed: Vec<String>,           // by name
    pub dirs_modified: Vec<DirModification>, // includes whether to rebuild
}

pub struct DirModification {
    pub name: String,
    pub new: ResolvedIntentDir,
    pub kind: ModKind,                       // Rebuild | RebuildAfterRename | NonRebuild
}

pub struct GlobalsChange {
    pub log_level: Option<LogLevel>,         // Some(_) when changed
    pub log_format: Option<LogFormat>,
    pub cancellation_deadline_secs: Option<u32>,
    pub state_db_path_changed: bool,         // if true, reload is rejected before this struct is built
}
```

Diff algorithm:
- REQ-CONFIG-22 state_db_path immutable: if `prior.globals.state_db_path != new.globals.state_db_path`, return `ConfigError::StateDbPathChanged` BEFORE constructing the diff. Plan 5 receives this and logs/keeps prior config.
- Match dirs by `name`:
  - Names in new only → `dirs_added`.
  - Names in prior only → `dirs_removed`.
  - Names in both:
    - REQ-CONFIG-21 rebuild trigger: any change to `intent_dir`, `response_dir`, `backend`, or `backend_config` → `ModKind::Rebuild`.
    - Otherwise → `ModKind::NonRebuild` (no actual modification needed; effectively no-op).
  - Name change is treated as remove-of-old + add-of-new (REQ-CONFIG-21).

REQ-CONFIG-22a atomicity: the diff struct is computed before any application happens. Plan 5 applies the diff in this order, keeping operations atomic per dir:
1. Apply globals (log level, format, cancellation deadline) to runtime state — these are read for next-use, so applying first means rebuilt backends (next step) see the new globals.
2. Stop removed dirs (drain in-flight intent, then drop).
3. Rebuild modified dirs (drain in-flight intent on old backend, then construct new backend with new globals + new dir config).
4. Start added dirs.

Plan 5 owns the application; this plan provides the diff struct.

### Step 11: Diagnostic formatting

**Files**: `src/config/error.rs`

**Addresses**: REQ-CONFIG-23, REQ-CONFIG-23a, REQ-CONFIG-19 (redaction in diagnostics).

```rust
pub struct ConfigDiagnostic {
    pub severity: Severity,                  // Error | Warning
    pub field_path: String,                  // dotted/bracketed: "intent_dirs[0].backend_config.api_key"
    pub message: String,
    pub location: Option<TextLocation>,      // file/line when toml's span info is available
}

pub struct ConfigError {
    pub diagnostics: Vec<ConfigDiagnostic>,
}
```

REQ-CONFIG-23 (multi-problem collection) — explicit phase boundaries:

The pipeline is sequential across phases (an earlier phase's failure prevents the next from running) and collecting within each phase:

1. Phase A: schema_version check (Step 4). Single error; phase-fatal. If fails, stop here.
2. Phase B: deserialize the typed `RawConfig` (Step 5). Serde aborts on the first error; phase-fatal. If fails, stop here.
3. Phase C: cross-field validation (Step 7). Iterates over all dirs, collects ALL violations into the diagnostic vector. Three duplicate names → three diagnostics. Failure of phase C does not prevent phase D from running on the dirs that passed cross-field checks.
4. Phase D: per-backend JSON Schema validation (Step 8). For each dir whose `backend` selector resolved successfully in phase C, run the schema validation; collect all schema violations across all dirs.
5. Final: warnings from phase C are appended to the diagnostic vector. The vector is sorted (severity desc, then field path asc) and returned.

A config with both phase-B and phase-C errors reports ONLY the phase-B error. A config with both phase-C and phase-D errors reports both. The implementer MUST NOT collect across phase boundaries A→B or B→C, because the typed config representation those phases operate on is unavailable until the prior phase completes.

The output is a stable sorted list (severity desc, then field path asc). Errors and warnings are reported in the same call; warnings never block load. `Display for ConfigError` produces a multi-line human-readable message; structured logging uses the `diagnostics` field directly.

REQ-CONFIG-19 (redaction in diagnostics): when a diagnostic's `field_path` corresponds to an interpolated field, the formatter substitutes the redaction marker for the value. Crucially, schema-violation diagnostics may want to quote "expected type X, got value Y" — for a field whose value came from interpolation, Y is replaced with `<redacted>` in the message string. Implementation: the diagnostic builder takes the redaction predicate as input.

### Step 12: Startup summary logging

**Files**: `src/config/mod.rs` (provides the data); plan 5 owns the actual log call

**Addresses**: REQ-CONFIG-24.

Expose `pub fn startup_summary_line(cfg: &ResolvedConfig) -> String` that returns one line: `"loaded N intent dirs, schema_version=1, log_level=info, state_db_path=/var/run/...db"`. Plan 5 logs this at `info` after a successful load. `state_db_path` is a path, never interpolated, so no redaction needed; if a future field is added that could be interpolated, the line builder consults the redacted_fields set.

Per-dir details logged at `debug`: dir name, paths, backend selector, the resolved `backend_config` rendered through the redaction view (so e.g., a `${API_KEY}`-derived field shows `<redacted>` rather than the secret).

### Step 13: Tests

**Files**: per-module `#[cfg(test)]` and integration tests in `tests/config/`

**Expertise**: none specific.

Cover:
- Parsing:
  - Minimal valid config (`schema_version = 1`, no dirs) → loads, zero warnings.
  - Missing `schema_version` → distinct error vs. wrong-type vs. unsupported-version (REQ-CONFIG-4 distinguishability).
  - Unknown field at every level → unknown-field error with field path.
  - Missing required field → missing-field error with field path.
  - Wrong type (e.g., `name` as integer) → type error with expected/actual.
- Path resolution:
  - Relative path resolves against config dir, not cwd. Test: chdir to /tmp, supply config at `<temp>/cfg.toml` with `state_db_path = "./state.db"`, assert the resolved path is `<temp>/state.db`.
  - Absolute path is preserved.
  - `~/foo` is NOT expanded (literal `~` in resolved path).
- Interpolation:
  - `${SET_VAR}` resolves to env value; field is marked redacted.
  - `${MISSING_VAR}` is a load error.
  - `$${VAR}` emits literal `${VAR}`; field is NOT marked redacted.
  - `$VAR` (no braces) emits literally; field is NOT marked redacted.
  - Property test: random strings with random `${...}` patterns; assert idempotence and `$${...}` escape semantics.
- Cross-field:
  - Duplicate `name` → fatal with both occurrences referenced.
  - Missing `intent_dir` path → fatal.
  - Non-writable `response_dir` → fatal (test using a tmpdir whose permissions are stripped — Linux/macOS only; gate on Unix).
  - Overlapping intent/response paths → warning, load succeeds.
- Backend schema:
  - Unknown selector → fatal with selector name and dir name.
  - Schema-violating `backend_config` → fatal with field path within the dir.
- ResolvedConfigView:
  - `is_field_redacted("intent_dirs[0].backend_config.api_key")` → true after interpolation.
  - `render_for_log` of a redacted field → `<redacted>`.
  - `render_for_log` of a non-redacted field → the value.
- Diff:
  - Add/remove/modify each documented field type.
  - Name change → remove + add.
  - State_db_path change → returns `StateDbPathChanged` BEFORE diff is constructed (REQ-CONFIG-22).
  - Globals-only change with no dir changes → empty `dirs_*`, populated `globals_changed`.
  - **Reload-diff fixture (spec AI Validation requirement)**: `tests/config/fixtures/reload_diff/` contains paired `before.toml` and `after.toml` files plus an expected `diff.json` for each scenario (added-dir, removed-dir, modified-backend-config, name-change, globals-only-change, state-db-path-rejected). The test loop loads each pair and asserts the diff matches the checked-in expected output. This is the spec's requested fixture format; the unit tests above are necessary but not sufficient.
- Diagnostic formatting:
  - Multi-error config (three duplicate names + one unknown selector) → all four diagnostics returned, sorted stably.
  - Redacted-field diagnostic substitutes `<redacted>` for the value in the message.

90% coverage on `src/config/**`.

### Step 14: Validate Against Spec

**Expertise**: fresh-context sub-agent.

Launch `lore-development:plan-reviewer` with this plan and `.lore/work/specs/global-config-schema.md`. Pay attention to the interpolation state machine — ambiguity in REQ-CONFIG-17 around lone `$` vs. `$$` is the easiest place to mis-implement. After implementation, dispatch `pr-review-toolkit:silent-failure-hunter` against `src/config/interpolate.rs` and `src/config/validate.rs` (both are diagnostic-collection paths where it's tempting to fall through silently on ambiguous input).

## Delegation Guide

- Step 6 (interpolation): the hand-rolled state machine is the most subtle code in this plan. Property tests (Step 13) are mandatory; reviewer should specifically verify that `$${VAR}` cannot be re-interpolated after it produces `${VAR}`.
- Step 11 (diagnostics): operator-facing UX. Output stability matters; checked-in fixture diffs catch silent breakage.
- Step 14: `lore-development:plan-reviewer` (planning), `pr-review-toolkit:silent-failure-hunter` (post-impl), `pr-review-toolkit:type-design-analyzer` against `ResolvedConfig` and `ResolvedConfigView` (the redaction-predicate seam is exactly the kind of invariant the analyzer evaluates).

## Open Questions

- File/line info on serde errors: `toml`'s span info is exposed via `Error::span`, but `serde_path_to_error` doesn't always preserve it. If the underlying crate combination loses span info on deeply-nested errors, the diagnostic carries field path only and notes `location: None`. Acceptable per REQ-CONFIG-7 ("file/line if available").
- Permission probe for `response_dir`: the create-temp-file approach can race against the directory being deleted between probe and use. The probe is a load-time best-effort; the runner's actual writes have their own error paths.
- Hot-reload re-resolves env vars (REQ-CONFIG-20). If `${VAR}` was set at startup but unset at reload time, the reload is rejected (REQ-CONFIG-16). Confirm this matches operator expectations — there's no "use last known value" fallback. Document in the `--config` `--help`.
