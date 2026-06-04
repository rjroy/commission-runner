---
title: "Dependency security audit: state DB choice"
date: 2026-05-09
status: approved
tags: [audit, security, dependencies, rust, sqlite, rusqlite]
modules: [commission-runner]
related: [.lore/work/plans/state-db-choice.md, .lore/work/audits/foundation-and-backend-trait.md]
---

# Dependency security audit: state DB choice

Audit of new crates introduced by `state-db-choice.md` (plan 2). Crates already covered in the foundation audit (`tokio`, `chrono`, `serde_json`, etc.) are not re-evaluated here.

## New crates

- `rusqlite` with features `["bundled", "chrono", "serde_json"]`
- `clap` with feature `["derive"]`

## Active findings

- **`rusqlite` bundled SQLite must be ≥ 3.50.2** — CVE-2025-6965 is a memory-corruption bug in SQLite affecting versions < 3.50.2 (aggregate terms exceeding column count corrupt memory). Because plan 2 enables `bundled`, rusqlite ships SQLite with the binary; the host's libsqlite is irrelevant. Mapping:
  - rusqlite 0.36.x bundles SQLite 3.49.2 → **vulnerable**
  - rusqlite 0.37.0 bundles SQLite 3.50.2 → patched
  - rusqlite 0.38.0 bundles SQLite 3.51.1
  - rusqlite 0.39.0 bundles SQLite 3.51.3

  **Action:** pin `rusqlite >= 0.37.0` in `Cargo.toml` and document the lower bound with a comment referencing CVE-2025-6965. The plan's `<latest>` placeholder should resolve to ≥ 0.37 today; the lower-bound pin guards against an accidental downgrade in a future `Cargo.toml` rewrite.
- **`rusqlite` historical advisory** — RUSTSEC-2021-0128 (closure-lifetime soundness) was fixed in 0.25.4 / 0.26.2. Modern versions are unaffected. Not actionable; mentioned for completeness.
- **`clap`** — no current advisories. Mainstream maintenance.

## Structural risks

- **Bundled SQLite means the project owns CVE response for SQLite itself.** The trade-off chosen in REQ-STATE-1 (operator-friendly: "no system SQLite version dependence") moves the patch obligation onto this project's release cadence. When SQLite ships a CVE fix, you can't rely on distros patching it for you — a rusqlite bump and a re-release are required. Worth naming explicitly in the runbook: "if a SQLite CVE drops, our patch path is rusqlite version bump, not OS update."
- **`bundled` feature build cost** — compiles SQLite from C in the build. Means the build host needs a working C toolchain. Not a security issue per se, but it expands the trusted build environment. CI image hardening matters more for builds with C compilation.
- **`rusqlite` feature surface** — `chrono` and `serde_json` features are narrow and pull in nothing the project doesn't already use. Avoid speculatively enabling other features (`load_extension`, `vtab`, `hooks`) — each one widens the surface that must be reviewed for misuse.
- **Single-threaded `Connection` + `tokio::sync::Mutex` pattern** (plan 2 step 6) is correct, but means the `await` holds the lock across blocking SQLite work. The plan acknowledges this and chooses not to `spawn_blocking`. Worth noting: any SQL that becomes slow (large recovery scans, full-table COUNT) will block the runtime indefinitely, not just other DB calls. Operational concern, not a CVE concern.

## Process recommendations

- Add a CI step that asserts the resolved `rusqlite` version's bundled SQLite is ≥ 3.50.2. A small build script reading the bundled `sqlite3.h` `SQLITE_VERSION` would do it. `cargo-audit` won't catch C-library CVEs hidden inside a Rust crate.
- When a SQLite CVE is announced, the project's response is a rusqlite bump + re-release. Document this in the eventual runbook.
- `cargo-deny` should ban `rusqlite < 0.37` once the pin is in place, as belt-and-suspenders.

## Net assessment

**One concrete must-fix:** pin `rusqlite >= 0.37.0` so the bundled SQLite includes the CVE-2025-6965 patch. `clap` adds no notable risk. The `bundled` choice transfers SQLite CVE-response ownership to this project — a reasonable trade for operator UX, but worth recording so it's not a surprise later.

## Sources

- [CVE-2025-6965 (NVD)](https://nvd.nist.gov/vuln/detail/CVE-2025-6965)
- [rusqlite releases (bundled SQLite versions)](https://github.com/rusqlite/rusqlite/releases)
- [rusqlite advisories](https://rustsec.org/packages/rusqlite.html)
- [SQLite CVE list](https://sqlite.org/cves.html)
