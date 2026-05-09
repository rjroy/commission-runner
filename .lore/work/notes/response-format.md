---
title: "Implementation notes: response file format"
date: 2026-05-09
status: complete
tags: [implementation, notes, response]
source: .lore/work/plans/response-format.md
modules: [commission-runner]
---

# Implementation Notes: Response File Format

## Progress
- [x] Phase 1: Module skeleton, deps, hash primitive (Steps 1-2)
- [x] Phase 2: TurnRecord + sidecar writer (Steps 3-4)
- [x] Phase 3: Frontmatter + Summary + composer (Steps 5-7)
- [x] Phase 4: ResponseWriter facade — finalize, collision, malformed, no-sidecar (Steps 8-9a)
- [x] Phase 5: Recovery, redaction, stale-terminal (Steps 10-12)
- [x] Phase 6: Test coverage sweep (Step 13)
- [x] Phase 7: Spec validation + silent-failure-hunter sweep (Step 14)

## Briefing (carried into every dispatch)

- **YAML crate**: use `serde_yml` (audit blocker — `serde_yaml` is unmaintained as of March 2024, RustSec flag pending). Centralize YAML calls in `src/response/frontmatter.rs`.
- **Hash crate**: `sha2` for SHA-256 (lowercase hex). `intent_content_hash` covers raw file bytes (frontmatter + body).
- **Error type discipline**: `ResponseError` is `#[non_exhaustive]`; named variants over generic `Io`/`Yaml` catch-alls; `Serialize`-only (no `Deserialize`).
- **Timestamps**: `Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true)` everywhere.
- **Module layout**: mirror `src/state/` style — `mod.rs` is the public facade; sub-modules expose only what they need; `pub use` from `mod.rs` for the canonical surface.
- **Lints**: every PR clears `clippy::pedantic`/`clippy::nursery`/`missing_docs`. Doc every public item from day one.
- **Tests**: integration tests in `tests/response/` are gated `#![cfg(feature = "test-fixtures")]`. Unit tests live in module `#[cfg(test)]` blocks.
- **Defensive branches**: keep them, document why uncovered ones are deliberate (mirror plan 2 posture).
- **Verification**: full local CI gates (`cargo fmt --all -- --check`, `cargo clippy --all-targets --all-features -- -D warnings`, `cargo build --all-features --locked`, `cargo test --all-features --locked`, `cargo audit --deny warnings`).

## Log

### Phase 1: Module skeleton, deps, hash primitive
- Added `serde_yml = "0.0.12"` (with comment on `serde_yaml` archival) and `sha2 = "0.10"` to `Cargo.toml`.
- Created `src/response/{mod,frontmatter,sidecar,render,recovery,redact}.rs` with stubs.
- `ResponseError`: `#[non_exhaustive]`, variants `Io`, `Json`, `Yaml`, `SidecarCorrupt {line, source}`, `PreExistingResponse {path}`, `FrontmatterParse(String)`. No `Deserialize`.
- `intent_content_hash(&[u8]) -> String` SHA-256 lowercase hex.
- Wired `pub mod response;` into `lib.rs` and `Error::Response(#[from] ...)` into `error.rs`.
- All five CI gates green.
- **Surprise**: my dispatch had a typo in the SHA-256 known vector for `b"abc"` (one digit off). Agent verified via `sha256sum` and locked the canonical value `ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad`. No spec edits needed; the typo was only in my prompt.

### Phase 2: TurnRecord + sidecar writer
- `TurnRecord` lives in `src/response/sidecar.rs` as the frozen on-disk JSONL type — deliberately decoupled from `StampedTurn` so the on-disk schema does not move when the in-memory backend type does. `From<StampedTurn>` plumbs the conversion.
- `SidecarWriter` exposes `create/path/append/close/delete`. `append` does write + flush + `sync_data` per turn (REQ-RESPONSE-16). `delete` does NOT swallow `NotFound`; recovery handles that explicitly.
- `pub use` from `mod.rs` exposes `SidecarWriter` and `TurnRecord` at the crate facade, matching plan 2's style.
- Five tests, all four CI gates green, no clippy suppressions needed.

### Phase 3: Frontmatter + Summary + composer
- `ResponseFrontmatter`, `ResponseStatus`, and `FORMAT_VERSION` const live in `src/response/frontmatter.rs`. Four status-specific constructors (`for_success`, `for_failure`, `for_malformed`, `for_recovery`) take a shared `FrontmatterCommon` helper holding the nine identity/metadata fields and route through a private `base()` plus `const fn` `with_*` mutators.
- `for_recovery` deliberately leaves `duration_ms` as `None` (REQ-RESPONSE-21).
- `serde_yml::to_string` ends every block with `\n`; the composer relies on this and locks it with an exact-byte structural assertion so future emitter changes fail loudly.
- Composer fence constants kept private; empty turn log produces `## Turn Log\n\n\`\`\`jsonl\n\`\`\`\n` per REQ-RESPONSE-5.
- 26 tests across the response module; all five CI gates green.
- **Note (not a divergence)**: `BackendErrorCode` gained `Deserialize`. The plan-1 prohibition was on `BackendError` (the struct carrying runner-attributed `duration_ms`); the tag enum carries no authority. `ResponseFrontmatter` round-trip and the Phase 5 recovery frontmatter parser require this. Doc comment on the type explains the asymmetry.

### Phase 4: ResponseWriter facade
- `ResponseWriter` lives in `src/response/mod.rs`. Public surface: `new`, `finalize`, `check_collision`, `finalize_malformed`, `finalize_no_sidecar`, plus standalone `parse_frontmatter`.
- Private helpers: `final_path`/`tmp_path` builders, `atomic_write` (temp+fsync+rename core), `finalize_empty_turn_log` shared by `finalize_malformed` and `finalize_no_sidecar`. Public methods stay distinct so caller-intent split (REQ-RESPONSE-20 vs REQ-RUNNER-18/REQ-RESPONSE-21) is visible.
- `read_sidecar_turns` rejects any malformed line on the live finalize path (`SidecarCorrupt { line, source }`). Recovery (Phase 5) will tolerate the torn final line; this path does not.
- `check_collision` collapses corrupt prior frontmatter (`FrontmatterParse` or `Yaml`) into "treat as no prior response" — forward-progress bias. Doc comment names this explicitly so plan 5 reviewers can revisit if a stricter posture is wanted.
- `u64::try_from(len)` saturating to `u64::MAX` instead of `as` cast — clippy-clean, never panics.
- `rename` is atomic on Linux/macOS within one mount; Windows errors on rename-over-existing and is deliberately not handled this phase (open question in the plan defers to v2).
- 40 tests across the response module (14 added this phase). All five CI gates green.

### Phase 5: Recovery + redaction + stale-terminal
- `src/response/recovery.rs`: `recover_orphan` (sub-step 0 stranded `.tmp` cleanup → sub-step 1 canonical-response check via `parse_frontmatter` → sub-step 2 sidecar materialization with torn-tail tolerance), `RecoveryOutcome` enum, `check_stale_terminal` + `StaleCheckOutcome`. Mid-file corrupt lines are hard `SidecarCorrupt`; only the trailing line is dropped (logged at `tracing::debug!`).
- `src/response/redact.rs`: `enforce_no_interpolated_values` and `REDACTION_MARKER`. v1 scope is `error_message` and `last_assistant_text`; doc comment names the scope so the predicate query set doesn't expand without spec change.
- Phase 4's `atomic_write` lifted from `impl ResponseWriter` to a free `pub(crate) fn write_response_atomically` in `mod.rs`; recovery and finalize both call it. Path helpers `final_response_path`, `tmp_response_path`, `sidecar_path_for` also lifted. No duplicated temp+rename logic.
- 17 new tests; 57 total in the response module.

### Mid-phase divergence escalated and resolved: YAML crate swap
- `cargo audit` failed on RUSTSEC-2025-0067 (`libyml`) and RUSTSEC-2025-0068 (`serde_yml`), both flagged unsound+unmaintained 2025-09-11.
- The Phase 1 audit briefing was working off `serde_yaml`'s March-2024 archival; the recommended substitute (`serde_yml`) has since been flagged too.
- User chose `serde_yaml_ng = "0.10"` (maintained fork of `serde_yaml`, drop-in API). Mechanical swap across 6 files; round-trip and structural tests all passed without modification.
- Cargo.toml comment now records the full audit history.
- All five CI gates now green including `cargo audit`.

### Phase 6: Coverage sweep
- Tarpaulin per-file coverage: `frontmatter.rs` 100%, `mod.rs` 100%, `recovery.rs` 95.08%, `redact.rs` 100%, `render.rs` 98.41%, `sidecar.rs` 100%. Aggregate 91.46%, every file past the 90% gate.
- 11 tests added (sidecar From<StampedTurn> arms, recovery I/O error propagation paths, parse_frontmatter and check_collision error edges).
- Five "deliberately uncovered — <reason>" annotations added: two `debug_assert!` tripwires (sidecar/render), one defensive empty-segments guard, one platform-specific sub-step-2 IO err. Mirrors plan 2's posture.
- All six CI gates green (fmt/build/clippy/test/audit/tarpaulin). 237 tests in suite, up from 226.

### Phase 7: Validation
- **Plan-reviewer (`lore-development:plan-reviewer`)**: all 24 REQ-RESPONSE-* requirements compliant. One hardening item: export the recovery error message as a constant so plan 5 cannot drift. Applied.
- **Silent-failure-hunter (`pr-review-toolkit:silent-failure-hunter`)**: clean. Two info-level doc gaps (justification on `write!` into String, unobservable OS close in `SidecarWriter::close`). Applied.
- **Type-design-analyzer (`pr-review-toolkit:type-design-analyzer`)** on `ResponseFrontmatter`: encapsulation 2/5, invariant expression 2/5, usefulness 4/5, enforcement 2/5. Recommends staying flat (do not split into sum type) but flags two cheap hardening edits worth considering: tighten field surface to `pub(crate)` with getters; add `#[serde(try_from)]` validation shim. Both are deferred — they are improvements, not spec compliance gaps. Filed as candidate enhancements.

### Post-review hardening applied
- `pub const RECOVERY_ERROR_MESSAGE: &str = "service did not complete this run";` exported from `src/response/recovery.rs` and re-exported from `mod.rs`. Test helpers and the `finalize_no_sidecar_for_recovery_omits_duration_ms_key` test now use the constant. Plan 5's call site has a precedent.
- `let _ = write!(out, "{byte:02x}")` in `intent_content_hash` now carries `// write! into String cannot fail per the std::fmt::Write impl.`
- `SidecarWriter::close` doc now names that errors from the underlying OS `close(2)` during `Drop` are unobservable; durability comes from the explicit `sync_data`.

### Final status
- 237 unit tests + 5 integration tests, all passing.
- All five CI gates green: `cargo fmt --all -- --check`, `cargo build --all-features --locked`, `cargo clippy --all-targets --all-features -- -D warnings`, `cargo test --all-features --locked`, `cargo audit --deny warnings`.
- Tarpaulin: `src/response/**` per-file ≥95%; aggregate 91.46%.
- Plan 3 implementation is ready to commit.

### Candidate follow-up enhancements (NOT applied)
- Tighten `ResponseFrontmatter` field visibility to `pub(crate)` with public getters (would prevent post-construction mutation; redact module already mutates fields directly so this requires getters with `&mut`).
- Add `#[serde(try_from = "ResponseFrontmatterRaw")]` validation shim so deserialized frontmatter is invariant-checked the same way constructor-built frontmatter is.
- Distinguish recovery-failed from live-failed via either a fifth `ResponseStatus` variant or a `recovery: bool` field (would be a `format_version` bump per REQ-RESPONSE-23).

## Divergence

- **YAML crate substitute**: spec did not name a crate; plan named `serde_yaml`; audit briefing redirected to `serde_yml`; mid-Phase-5 audit failure forced a third swap to `serde_yaml_ng`. User-approved.
- **`atomic_write` lift**: Phase 4 had it as `impl ResponseWriter`; Phase 5 lifted to `pub(crate) fn` in `mod.rs` to avoid duplication with recovery's temp+rename. Plan did not specify which module owns the helper; the lift is consistent with plan 2's "single seam for I/O atomic ops" pattern.
- **`BackendErrorCode` Deserialize derive** (Phase 3): plan-1 retro forbade `Deserialize` on `BackendError`; that prohibition does not extend to the tag enum, and the response frontmatter round-trip requires it. Doc comment on the type explains the asymmetry.
