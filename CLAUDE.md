# commission-runner

A service that dispatches per-directory intents to pluggable backends. Plan 1 of 6 has landed (project skeleton plus the backend trait, registry, schema wrapper, and FakeBackend test fixture). Plans 2-6 cover state DB, response format, global config, runner orchestration, and the first concrete backend (Claude SDK). Specs and implementation plans live under `.lore/work/`.

## Local verification

Match CI before committing. The five gates in `.github/workflows/ci.yml` are the contract; running them locally is the cheapest way to keep PRs green.

```bash
cargo fmt --all -- --check
cargo clippy --all-targets --all-features -- -D warnings
cargo build --all-features --locked
cargo test --all-features --locked
cargo audit --deny warnings --ignore RUSTSEC-2024-0436    # cargo install cargo-audit --locked if missing
```

If a gate passes locally but fails in CI (or vice versa), treat it as a real bug. Track it down rather than working around it.

A separate `.github/workflows/audit.yml` re-runs `cargo audit` on a daily schedule so a fresh RustSec advisory against an existing pinned dependency surfaces even when no code is changing.

## Project state

Plans 2-6 are not implemented. The directories `src/config/`, `src/state/`, `src/response/`, and `src/runner/` deliberately do not exist yet. Adding them ahead of their owning plan is scope creep. The empty `default_with_backends()` in `src/backend/registry.rs` carries a `TODO(plan-6)` marker for where the `claude-sdk` backend will register.

Implementation logs, review-driven changes, and approved divergences from each plan live in `.lore/work/notes/`. Read the notes for the relevant plan before extending its module.

## Conventions worth surfacing

- Single crate, not a workspace. Revisit only if a second binary or a published library emerges.
- `FakeBackend` and the rest of the test fixtures sit behind the `test-fixtures` cargo feature. Integration tests in `tests/` are gated `#![cfg(feature = "test-fixtures")]` and require `--all-features` (or `--features test-fixtures`) to run. Production builds exclude all of it.
- `tracing-subscriber` is pinned `>= 0.3.20` to avoid RUSTSEC-2025-0055 (ANSI escape injection). Do not relax that floor; the comment in `Cargo.toml` records the reason.
- RUSTSEC-2024-0436 (`paste` unmaintained) is suppressed in `audit.toml` and via `--ignore` in the local audit gate. `paste` is a transitive dependency of the pinned `claude-agent-sdk-rs = "=0.6.4"` and carries no CVE — only an unmaintained status. Suppress until the SDK is bumped through a supply-chain review.
- The crate runs `#![warn(clippy::pedantic, clippy::nursery, missing_docs)]`. Lints fire at `warn` level so iteration is not blocked, but every PR is expected to clear them.
- `BackendError` deliberately does NOT derive `Deserialize`. The runner is the authoritative source of `duration_ms`; round-tripping a `BackendError` through serde would let stale on-disk values overwrite that. See `.lore/work/notes/foundation-and-backend-trait.md` for the rationale.
