---
title: "Dependency security audit: foundation and backend trait"
date: 2026-05-09
status: approved
tags: [audit, security, dependencies, rust, cargo]
modules: [commission-runner]
related: [.lore/work/plans/foundation-and-backend-trait.md]
---

# Dependency security audit: foundation and backend trait

Audit of the crates listed in `foundation-and-backend-trait.md` step 1, against current RustSec state. Read-only analysis; no Cargo.toml changes proposed in this document.

## Crates audited

Runtime: `tokio` (full), `tokio-util`, `tracing`, `tracing-subscriber` (env-filter + json), `thiserror`, `serde` (derive), `serde_json`, `async-trait`, `futures`, `jsonschema`, `chrono` (serde).

Dev: `tokio-test`, `tempfile`.

## Active advisories that matter to this plan

- **`tracing-subscriber` < 0.3.20** — RUSTSEC-2025-0055. ANSI escape sequence injection via untrusted log input. Low CVSS (2.3) but trivially exploitable: any log line that includes user-controlled text (intent body, frontmatter, backend output) can poison terminals or log viewers. **Pin `>= 0.3.20`** in `Cargo.toml`. Worth a one-line comment so future bumps don't accidentally relax it.
- **`tokio` — RUSTSEC-2025-0023** — broadcast channel `clone` race without `Sync` bound. Plan only uses `mpsc` (sink) and `oneshot` patterns implied by `CancellationToken`. **Not exposed**, but if anyone reaches for `broadcast` later (fan-out of turn streams, etc.), revisit.
- **`chrono`** — clean. Old `time` 0.1 transitive issue (RUSTSEC-2020-0159) was resolved years ago. No active advisories.
- **`jsonschema`, `tokio-util`, `serde`/`serde_json`/`serde_derive`, `async-trait`, `futures`, `thiserror`, `tempfile`, `tokio-test`** — no current advisories on file.

## Structural risks worth surfacing

- **`jsonschema` is the largest attack-surface dep on the list.** It pulls regex engines, URL parsing, and reference resolvers transitively. Smaller maintainer team than the rest. The wrapper in step 8 is the right call for swap-out, but consider also evaluating `boon` and `jsonschemars` before locking in — `boon` has a lighter dep tree and is actively maintained. Not blocking; flagging for plan-8 review when the schema shape is concrete.
- **`tokio = { features = ["full"] }`** is convenient now but expands the binary's exposed surface (signals, process spawn, fs APIs). Once plan 5 lands and actual feature use is known, narrow to the explicit set (`rt-multi-thread`, `macros`, `sync`, `time`, `io-util`, plus whatever backend code requires). Smaller surface = smaller advisory blast radius.
- **`chrono` vs `jiff`** — `jiff` (BurntSushi, 1.0 in 2025) was designed after chrono's lessons and avoids a class of timezone soundness footguns. Not urgent, but if you're greenfielding it's worth one round of comparison before committing. Chrono is fine; jiff is incrementally better-engineered.
- **Typosquat awareness** — multiple 2025–2026 advisories show the active pattern: malicious crates impersonating time/log utilities exfiltrating `.env` files (`chrono_anchor`, `time_calibrator`, etc.). The plan names crates correctly, but review the eventual `Cargo.toml` line-by-line before commit; a misspelled `tokio_util` would resolve to whatever someone parked there.
- **`serde` precompiled-binary incident (2023)** — `serde_derive` briefly shipped a precompiled binary, since reverted under community pressure. Worth knowing it happened; the maintainer has not retried, but it is the most prominent supply-chain trust event in the ecosystem the project depends on. No action needed.

## Process recommendations (for plan 5's CI step)

- Add `cargo-audit` to CI as a required check. Fails on any RustSec advisory affecting the resolved tree.
- Add `cargo-deny` with `bans`, `licenses`, `advisories`, and `sources` configured. Catches license drift and unintended dep introductions before they merge.
- Consider `cargo-vet` if the threat model warrants per-crate trust attestation (probably overkill for v1).
- Lockfile-committed-for-binary-crate is already in the plan — keeps `cargo audit` deterministic in CI.

## Net assessment

Dependency list is conservative and dominated by foundational crates. **Only one concrete must-fix: pin `tracing-subscriber >= 0.3.20`.** Everything else is future-tense hardening: tighten tokio features post-implementation, audit `jsonschema` choice when the schema work lands, wire `cargo-audit`/`cargo-deny` in plan 5.

## Sources

- [RustSec advisory index](https://rustsec.org/advisories/)
- [Tokio advisories](https://rustsec.org/packages/tokio.html)
- [RUSTSEC-2025-0055 (tracing-subscriber)](https://rustsec.org/advisories/RUSTSEC-2025-0055.html)
- [RUSTSEC-2020-0159 (chrono)](https://github.com/rustsec/advisory-db/blob/main/crates/chrono/RUSTSEC-2020-0159.md)
- [Socket.dev — malicious time-utility crates](https://socket.dev/blog/5-malicious-rust-crates-posed-as-time-utilities-to-exfiltrate-env-files)
