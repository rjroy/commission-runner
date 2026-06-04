---
title: "Dependency security audit: global config schema"
date: 2026-05-09
status: approved
tags: [audit, security, dependencies, rust, toml, notify]
modules: [commission-runner]
related: [.lore/work/plans/global-config-schema.md, .lore/work/audits/foundation-and-backend-trait.md]
---

# Dependency security audit: global config schema

Audit of new crates introduced by `global-config-schema.md` (plan 4). Crates already covered in the foundation audit are not re-evaluated here.

## New crates

- `toml` (TOML parser, deny_unknown_fields)
- `serde_path_to_error` (field-path on serde errors)
- `notify` (cross-platform filesystem watcher)

## Active findings

- **`toml`** — no current advisories. Mainstream, broadly used by `cargo` itself, well-maintained by the Rust toml-rs maintainers. Defaults are safe; `deny_unknown_fields` (REQ-CONFIG-6) is the right call and removes a class of typo-tolerance bugs.
- **`serde_path_to_error`** — no current advisories. dtolnay-maintained, very small surface (wraps a serde Deserializer to attribute errors to paths). Low risk.
- **`notify`** — no current RustSec advisories. Active maintenance under the notify-rs org. Historically has had platform-specific edge cases (inotify watch-limit exhaustion on Linux, FSEvents coalescing on macOS, Windows long-path quirks) but those are correctness concerns the plan already accounts for (REQ-RUNNER-24 backoff, plus the open question on inotify exhaustion in plan 5).

## Structural risks

- **Env-var interpolation is a redaction-correctness problem, not a CVE class.** REQ-CONFIG-15/17 require `${VAR}` substitution with redaction tracking so resolved values never appear in logs or error output. The audit concern: any code path that prints a `ResolvedConfig` (Debug, Display, error chains, panic messages) must consult the redacted-fields set first. Worth a `#[derive(Debug)]` audit on the resolved types — `serde_path_to_error` errors will faithfully reproduce field values into error strings, including interpolated secrets if a downstream validation fails on a resolved field. **Assertion to add to plan 4 step 7:** any error message that quotes a config field's value MUST consult the redacted-fields set or quote the placeholder (`${VAR}`) rather than the value.
- **`notify` event spoofing under attacker-writable paths.** `notify` reports filesystem events from any process, including malicious ones with write access to the watched dirs. Threat model question: who can write to `intent_dirs`? If only the operator, no concern. If any service user can drop files there, the runner picks them up and hands their YAML frontmatter to a backend. The spec's filtering (`.md` extension, no dotfiles) is hygiene, not a security boundary. Document the assumption: intent dirs are operator-trusted.
- **Two-pass TOML parse** (plan 4 step 4) is good defensively — operators get distinguishable errors instead of "missing field" when `schema_version` is wrong. No risk added.
- **Hot-reload diff** (REQ-CONFIG-18+) means a config file reload can cause the runner to drop and respawn workers. Operationally fine, but a malicious local user with write access to the config could trigger churn (DoS via flapping). Mitigation is filesystem permissions on the config file, which belongs in the runbook, not this audit.
- **Reload picks up env-var interpolation re-resolution.** If a `${VAR}` reference resolves to a different value on each reload (e.g., a rotating secret), the diff logic must not treat the literal `${VAR}` as unchanged while the resolved value changed. Plan 4 step 6 handles this correctly by diffing on resolved values, but it's a place where a subtle bug could leak rotation timing through worker-restart logs.

## Process recommendations

- Add a unit test asserting that `Debug` and `Display` impls of `ResolvedConfig` and any error type carrying a config snippet do NOT emit a known-secret value. A test that constructs a config with `password = "${SECRET}"`, sets `SECRET=hunter2` in the test, formats every error path, and greps for `hunter2` would catch the regression class.
- Pin `notify` to a known-good release rather than `<latest>`. The crate has had occasional API churn between major versions; pin protects against an accidental bump that breaks the plan-5 watcher wiring.
- Document the trust assumption on intent dirs in the eventual operator README.

## Net assessment

No CVEs, no must-fix dependency changes. The interesting risks are in *how* the deps are used:
1. Redaction discipline must extend to every place a resolved config value can appear in output (errors, debug, panics).
2. Intent-dir filesystem permissions are part of the security model.

Both are policy/code concerns, not crate-version concerns.

## Sources

- [RustSec advisory index](https://rustsec.org/advisories/)
- [notify-rs project](https://github.com/notify-rs/notify)
- [toml-rs (toml crate)](https://github.com/toml-rs/toml)
