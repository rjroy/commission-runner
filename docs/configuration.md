# Configuration

The global config file is the single operator-facing description of what the service runs. It is TOML, strictly validated, schema-versioned, and supports `${ENV_VAR}` interpolation for secrets. The same file is loaded once at startup and watched for hot-reload while the service runs.

This document is the reference. The authoritative spec is `.lore/work/specs/global-config-schema.md`; the `claude-sdk` backend block is governed by `.lore/work/specs/claude-sdk-backend.md`.

## Where the file lives

There is no implicit default lookup. Every subcommand takes `--config <PATH>`:

```bash
commission-runner --config ./config.toml serve
commission-runner --config ./config.toml state list
commission-runner --config ./config.toml db version
```

Relative paths inside the file resolve against the **config file's parent directory**, not the process working directory. Absolute paths are used as-is. Tilde (`~`) is not expanded.

## Top-level shape

A valid config has exactly these top-level keys:

| Key | Type | Required | Notes |
|-----|------|----------|-------|
| `schema_version` | integer | yes | Currently `1`. Wrong type, missing, or unsupported version are distinct fatal errors. |
| `[globals]` | table | no | Service-wide defaults. Absent table means defaults apply. |
| `[[intent_dirs]]` | array of tables | no | Zero or more watched directories. An empty config validates and produces an idle service. |

Unknown keys at any level are a fatal load error with the offending field path and (where available) file/line.

## `[globals]`

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `state_db_path` | string path | `./commission-runner.state.db` (relative to config dir) | The single shared SQLite state DB for the running service instance. There is no per-dir override. |
| `log_level` | `error \| warn \| info \| debug \| trace` | `info` | Subscriber filter. Hot-reloadable. |
| `log_format` | `text \| json` | `text` | **Locked at startup.** Edits during a live run take effect only on next restart. |
| `cancellation_deadline_secs` | integer ≥ 1 | `5` | Soft deadline applied to backend runs when the backend doesn't override. |

There is exactly one shared state DB per service instance. An operator who needs separate state stores runs separate service instances against separate config files.

## `[[intent_dirs]]`

Each entry watches one directory and binds it to one backend instance.

| Field | Type | Required | Description |
|-------|------|----------|-------------|
| `name` | string | yes | Unique across the document; kebab-case recommended. Used in logs and as part of the natural key. |
| `intent_dir` | string path | yes | Must exist and be readable at load time. |
| `response_dir` | string path | yes | Created if missing; must be writable. |
| `backend` | string | yes | Registry selector. Must match a registered backend (currently `claude-sdk`). Case-sensitive. |
| `backend_config` | table | yes | Validated against the backend's JSON Schema. Opaque to the runner. |

Notes:

- `name` uniqueness is enforced across the whole document. Duplicates are a fatal load error.
- `intent_dir` and `response_dir` MAY be identical, distinct, or overlap with paths used by other entries. Overlap is operator responsibility; the runner warns at load time but does not deduplicate file events across overlapping watches.
- An unknown `backend` selector is a fatal load error naming the missing selector.

### Intent file conventions

The runner only considers `.md` files whose basename does **not** start with `.`. Other entries are ignored at the event level and never produce state DB rows.

An intent file must begin with a YAML frontmatter block delimited by `---` lines. The block MAY be empty. Any field present in the frontmatter that is in the backend's override-allowed set is applied for that intent only; fields outside the set are logged at `warn` and ignored. Files missing either delimiter, or with unparseable YAML between them, are recorded as `malformed` and skipped.

## Secrets and `${ENV_VAR}` interpolation

String fields support `${VAR}` interpolation, resolved at load time and at every reload.

- `${VAR}` resolves to the value of env var `VAR`. Unset variables are a fatal load error naming the field path and the variable.
- The resolved value is a literal string; nested `${...}` patterns inside a resolved value are not re-interpolated.
- `$${VAR}` emits the literal text `${VAR}`. The leading `$$` is a single escape that consumes both characters.
- Any other occurrence of `$` (e.g., `$5`, `$VAR` without braces) is a literal `$`.
- Interpolation applies to TOML strings only. Integer, boolean, and array fields do not interpolate.

**Redaction.** Any field whose resolved value came from `${VAR}` interpolation is treated as sensitive and never logged verbatim. The startup summary, validation diagnostics, debug logs, and reload reports show the field path and a `<redacted>` marker. The trigger is "this value came from interpolation," not "this field looks like a secret." Literal values written directly in the TOML are logged normally.

## Hot reload

The service watches the config file for changes. On modification it re-parses, re-validates, and re-resolves env interpolation.

- A successful reload applies the diff: new `[[intent_dirs]]` start workers; removed entries drain (current intent finishes, queue is discarded) and stop; modified entries drain and rebuild their backend instance against the new config.
- A failed reload logs at `error` and the previous valid configuration remains active. A subsequent successful change re-triggers reload.
- Changes to `intent_dir`, `response_dir`, `backend`, or `backend_config` cause a backend rebuild. The in-flight intent (if any) completes against the **old** backend instance using the **old** config; new intents observed during the drain wait until the new backend is constructed.
- Changing `name` is treated as remove + add (workers do not survive a name change).
- A reload where `intent_dir` references a path that no longer exists is a fatal reload error: the previous valid config remains active and the operator is alerted.

Globals are hot-reloaded per field:

| Field | Reload behavior |
|-------|-----------------|
| `log_level` | Applies immediately to subsequent log events. |
| `log_format` | **Not** reloaded in v1. Edits take effect on next restart. |
| `cancellation_deadline_secs` | Applies to subsequent runs only. |
| `state_db_path` | **Immutable at runtime.** A reload that changes it is a fatal reload error; previous valid config remains; operator must restart. |

When a single reload contains both `[globals]` changes and per-dir changes that trigger a backend rebuild, the new global values are in effect by the time the new backend is constructed. The reload is logically atomic.

## The `claude-sdk` backend

Selector: `claude-sdk`. The backend depends on the `claude` CLI being installed on the host and authenticated (login session on disk, `ANTHROPIC_API_KEY` env var, etc.). The runner does **not** manage API keys directly; auth lives entirely inside the CLI's own state.

At construction time the backend probes for the CLI (on `PATH` or at `claude_cli_path`) and runs a lightweight version check. A missing or non-executable CLI marks that directory as failed-to-start; other directories continue normally.

### `backend_config` fields

| Field | Type | Required | Default | Override per intent? |
|-------|------|----------|---------|----------------------|
| `workspace_dir` | string path | **yes** | — | no |
| `system_prompt` | string | no | SDK default | yes |
| `model` | string | no | SDK default | yes |
| `max_turns` | integer ≥ 1 | no | SDK default | yes |
| `permission_mode` | `default \| accept_edits \| plan \| bypass_permissions` | no | `default` | yes |
| `allowed_tools` | array of strings | no | SDK default (typically all built-ins) | no |
| `mcp_servers` | table or array | no | none | no |
| `claude_cli_path` | string path | no | search `PATH` | no |
| `cancellation_grace_secs` | integer ≥ 1 | no | derived from global `cancellation_deadline_secs` | no |

Override semantics: a per-intent frontmatter override on an allowed field applies for that intent only and reverts on the next intent. An override on a non-allowed field is logged at `warn` and ignored.

`workspace_dir` is shared across all intents processed by the same backend instance (one instance per directory). The backend does **not** clean, snapshot, or isolate the workspace between intents — agent-produced files persist. Operators who need per-intent isolation point each dir at a workspace they reset externally, or run separate dirs.

Model identifiers in use today: `claude-opus-4-7`, `claude-sonnet-4-6`, `claude-haiku-4-5`.

### Example

```toml
schema_version = 1

[globals]
state_db_path = "./commission-runner.state.db"
log_level = "info"
log_format = "json"
cancellation_deadline_secs = 10

[[intent_dirs]]
name = "summaries"
intent_dir = "./intents/summaries"
response_dir = "./responses/summaries"
backend = "claude-sdk"

[intent_dirs.backend_config]
workspace_dir = "./workspaces/summaries"
model = "claude-sonnet-4-6"
max_turns = 4
permission_mode = "default"
allowed_tools = ["Read", "Grep", "Glob"]

[[intent_dirs]]
name = "code-review"
intent_dir = "${REVIEW_HOME}/intents"
response_dir = "${REVIEW_HOME}/responses"
backend = "claude-sdk"

[intent_dirs.backend_config]
workspace_dir = "${REVIEW_HOME}/workspace"
model = "claude-opus-4-7"
permission_mode = "accept_edits"
```

The `${REVIEW_HOME}` references resolve at load time. The expanded paths in `intent_dir`, `response_dir`, and `workspace_dir` will be redacted in any log line that quotes them, because they were sourced from interpolation.

## Error reporting

Load errors (initial and reload) produce one structured diagnostic per problem with severity, field path, message, and file/line where available. The service emits these to stderr at startup and to the structured log on hot reload. Multiple problems are reported together when the parser can collect them; otherwise the first fatal error short-circuits.

Non-fatal warnings (overlapping watch paths, disallowed per-intent override fields) are emitted at `warn` with a field path and message. Warnings never prevent a config from loading.

At successful startup the runner logs a one-line `info` summary: number of intent dirs loaded, `schema_version`, `log_level`, `state_db_path`. Per-dir details log at `debug`.

## Schema evolution

`schema_version` is the explicit knob. Adding a new optional field within an existing version is non-breaking (additive). Renaming or removing a field, or changing field semantics, requires bumping `schema_version` and adding migration documentation. The runner does not auto-migrate older versions in v1; operators see an explicit upgrade error referencing the version mismatch.
