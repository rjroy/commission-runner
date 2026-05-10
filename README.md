# commission-runner

A long-running Rust service that watches one or more intent directories. When a markdown intent file appears, the service routes it to a configured backend (currently the Claude Agent SDK) and writes a correlated response file. Multiple directories run concurrently, each with its own backend instance and its own per-directory serial queue.

The service is the substrate. Backends are pluggable behind a single async trait; the first concrete backend (`claude-sdk`) ships in the binary.

## Status

All six implementation plans have landed: project skeleton, state DB, response file format, global config schema, runner orchestration, and the Claude SDK backend. Specs and per-plan implementation notes live under `.lore/work/`.

## Quickstart

```bash
# build
cargo build --all-features --locked

# minimum config (./config.toml)
cat > config.toml <<'TOML'
schema_version = 1

[globals]
state_db_path = "./commission-runner.state.db"
log_level = "info"
log_format = "text"

[[intent_dirs]]
name = "demo"
intent_dir = "./intents"
response_dir = "./responses"
backend = "claude-sdk"

[intent_dirs.backend_config]
workspace_dir = "./workspace"
TOML

# create the dirs the config references
mkdir -p intents responses workspace

# run the service
cargo run -- --config ./config.toml serve
```

Drop a `.md` file with a YAML frontmatter block into `./intents/`. The service writes a response file into `./responses/` whose stem mirrors the intent.

```markdown
---
model: claude-sonnet-4-6
---
Summarize the architecture of this repo in three bullets.
```

## Documentation

- [Configuration reference](docs/configuration.md) — full TOML schema, env interpolation, hot-reload semantics, and the `claude-sdk` backend block.
- [CLI reference](docs/cli.md) — `serve`, `state`, and `db` subcommands; exit codes; flag-by-flag behavior.

## Local verification

Match CI before committing. The five gates in `.github/workflows/ci.yml` are the contract:

```bash
cargo fmt --all -- --check
cargo clippy --all-targets --all-features -- -D warnings
cargo build --all-features --locked
cargo test --all-features --locked
cargo audit --deny warnings    # cargo install cargo-audit --locked if missing
```

If a gate passes locally but fails in CI (or vice versa), treat it as a real bug.

## Layout

```
src/
  backend/    backend trait, registry, fake fixture, claude-sdk implementation
  config/     TOML parser, env interpolator, validator, hot-reload diff
  response/   response-file render, frontmatter, sidecar, secret redaction
  runner/     dispatch loop, watch, enqueue, worker, recovery, hot-reload
  state/      SQLite state DB, schema migrations, CLI handlers
  log.rs      tracing-subscriber init (env-filter or JSON)
  main.rs     thin clap entry point
.lore/work/   specs, plans, notes, audits, retros
```

Single crate, not a workspace. Test fixtures (`FakeBackend`, scripted Claude transport) sit behind the `test-fixtures` cargo feature; integration tests in `tests/` are gated `#![cfg(feature = "test-fixtures")]` and require `--all-features`.

## Dependencies of note

- `claude-agent-sdk-rs` (pinned `=0.6.4`) — supply-chain audit on every bump (`.lore/work/audits/`).
- `claude` CLI on `PATH` (or `claude_cli_path`) and authenticated. The runner does not bundle, install, or authenticate the CLI; auth lives in the CLI's own state.
- `rusqlite` `>=0.37` (CVE-2025-6965 floor), `tracing-subscriber` `>=0.3.20` (RUSTSEC-2025-0055 floor). Do not relax these.

## License

MIT. See [LICENSE](LICENSE).
