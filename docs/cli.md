# CLI reference

The `commission-runner` binary has three subcommand groups: `serve` runs the dispatch service, `state` inspects and modifies state records, `db` reports on the state database itself.

```text
commission-runner [--config <PATH>] <SUBCOMMAND>
```

## Global flag

| Flag | Required | Notes |
|------|----------|-------|
| `--config <PATH>` | yes (every subcommand) | Path to the global config file. Marked `global = true`, so it can appear before or after the subcommand. There is no implicit default lookup. |

The same config file the service consumes also drives `state` and `db` (they read `[globals].state_db_path` to find the DB). All path resolution rules from [docs/configuration.md](configuration.md) apply.

## Exit codes

| Code | Meaning |
|------|---------|
| `0`  | Success. |
| `1`  | Subcommand-level failure (DB error, runner error, intent not found, etc.). The error is printed to stderr. |
| `2`  | Argument or config-load failure (`--config` missing, invalid TOML, schema validation error). |

`BrokenPipe` on stdout (e.g., `state list \| head -1`) is treated as a graceful exit, not an error.

## `serve`

Starts the dispatch service.

```bash
commission-runner --config ./config.toml serve
```

Behavior:

1. Load the global config. On failure the binary exits `2` with the diagnostic on stderr.
2. Initialize the structured log subscriber from `[globals]` (`log_level`, `log_format`).
3. Open the state DB at `[globals].state_db_path`.
4. **Recovery sweep.** Any state row left in `in_progress` from a prior crash is transitioned to `failed` with a "did not complete" message and a corresponding failure response file is written. Any `pending` row whose intent file no longer exists is moved to `failed` with `error_code: internal` and message `"intent file no longer present"`.
5. Start one worker per `[[intent_dirs]]` entry. Each worker watches its directory, processes intents serially in arrival order, and writes correlated response files into the directory's configured `response_dir`.
6. Watch the config file for changes and apply hot-reload diffs (see [docs/configuration.md](configuration.md#hot-reload)).
7. Run until `SIGINT`/`SIGTERM`. On signal, drain in-flight intents (one per directory), close the DB, and exit `0`.

If the configured `claude` CLI is missing or non-executable, that single directory is reported as failed-to-start; other directories continue normally.

## `state`

Inspects and modifies state records. Every subcommand opens the DB once, performs the operation, and releases the connection on return. Output is pipeline-friendly: tab-separated by default, NDJSON behind `--json`, no headers.

### `state list [--dir <NAME>] [--state <STATE>] [--json]`

Lists the natural-key + lifecycle columns for state records.

| Column | Notes |
|--------|-------|
| `intent_id` | Generated integer (REQ-STATE-5a). |
| `dir_name` | First half of the natural key (matches `[[intent_dirs]].name`). |
| `filename` | Second half of the natural key (basename within `intent_dir`). |
| `state` | Empty when the state row was cleared but the intent row remains. |
| `started_at` | RFC 3339 UTC. Empty when not yet transitioned. |
| `ended_at` | RFC 3339 UTC. Empty when not yet terminal. |

Filter values for `--state`: `pending`, `in_progress`, `succeeded`, `failed`, `malformed`. An unknown value exits non-zero before any DB work.

```bash
commission-runner --config ./config.toml state list
commission-runner --config ./config.toml state list --dir summaries --state failed
commission-runner --config ./config.toml state list --json | jq 'select(.state == "failed")'
```

### `state lookup <DIR_NAME> <FILENAME>`

Prints the `intent_id` for a `(dir_name, filename)` natural key. Exits non-zero with a stderr message when no match exists.

```bash
commission-runner --config ./config.toml state lookup summaries 2026-05-10-arch.md
# → 42
```

### `state show <INTENT_ID>`

Prints every CLI-visible field on the joined `intents` + `state` rows, one `key: value` per line. When the `intents` row exists but the `state` row was cleared, every state-shaped field renders as the empty string.

Fields: `intent_id`, `dir_name`, `filename`, `intent_created_at`, `state`, `content_hash`, `started_at`, `ended_at`, `error_code`, `error_message`, `state_created_at`, `state_updated_at`.

### `state clear <INTENT_ID> [--force]`

Deletes the `state` row only; the `intents` row is preserved. The next scan or filesystem event re-observes the intent file (same natural key → same `intent_id`) and reprocesses it.

`--force` is required to clear a row in `in_progress`. Without it, the command refuses with a typed error so an operator does not accidentally drop state under a running dispatch.

```bash
commission-runner --config ./config.toml state clear 42
commission-runner --config ./config.toml state clear 42 --force
```

### `state mark-failed <INTENT_ID> [--message <TEXT>]`

Transitions a `pending` or `in_progress` row to `failed` with `error_code: internal` and the operator-supplied message. Refuses on terminal records (`succeeded`, `failed`, `malformed`); there is no `--force` override on this path. Use `state clear` instead if you need to start over.

```bash
commission-runner --config ./config.toml state mark-failed 42 --message "stuck on broken auth, replaced by hand"
```

## `db`

Reports on the state database itself.

### `db version`

Prints the current schema version (the highest row in `schema_migrations`) as a plain integer. Useful for smoke-testing that the DB the service will use is the one the operator expected.

```bash
commission-runner --config ./config.toml db version
# → 1
```

## Logging

The `serve` subcommand initializes the log subscriber from the loaded `[globals]` (`log_level`, `log_format`). The `state` and `db` subcommands run a default subscriber because they print their own results before any config has been parsed; calling both initializers in one process would race because `tracing-subscriber::try_init` only succeeds once.

Override the subscriber's filter at runtime with `RUST_LOG`:

```bash
RUST_LOG=commission_runner=debug commission-runner --config ./config.toml serve
```

`RUST_LOG` is honored in addition to `[globals].log_level`; the env filter applies on top of the configured baseline.

## Common operational recipes

**Reprocess one intent.**

```bash
ID=$(commission-runner --config ./config.toml state lookup summaries 2026-05-10-arch.md)
commission-runner --config ./config.toml state clear "$ID"
# the running service picks it up on the next scan
```

**Find every failure for one directory.**

```bash
commission-runner --config ./config.toml state list --dir summaries --state failed
```

**Inspect the full record behind a failure.**

```bash
commission-runner --config ./config.toml state show 42
```

**Idle the service while you investigate.** Send `SIGINT` (Ctrl-C). The runner drains the in-flight intent per directory and exits cleanly.
