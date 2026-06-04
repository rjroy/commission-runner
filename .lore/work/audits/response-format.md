---
title: "Dependency security audit: response format"
date: 2026-05-09
status: approved
tags: [audit, security, dependencies, rust, yaml, serde_yaml]
modules: [commission-runner]
related: [.lore/work/plans/response-format.md, .lore/work/audits/foundation-and-backend-trait.md]
---

# Dependency security audit: response format

Audit of new crates introduced by `response-format.md` (plan 3). Crates already covered in the foundation audit are not re-evaluated here.

## New crates

- `serde_yaml` (frontmatter parsing for response files)
- `sha2` (REQ-RESPONSE-12 hashing)

## Active findings

- **`serde_yaml` is unmaintained.** dtolnay archived the repository in **March 2024** and stopped publishing releases. The crate works but receives no security or correctness fixes. Any CVE in `unsafe-libyaml` (its underlying parser, also unmaintained) lands in this project with no upstream patch path. The same applies transitively to `yaml-rust` (RUSTSEC-2024-0320, unmaintained advisory).

  **Action:** swap `serde_yaml` for a maintained replacement before this code lands. Realistic options, in order of how active their maintenance has been:
  - `serde_yml` — fork using `libyml` (a maintained `unsafe-libyaml` fork). Most active. Drop-in API for the surface plan 3 uses (`from_str`, `to_string`, `Value`).
  - `serde_yaml_ng` — community continuation of `serde_yaml`. Fewer changes; smaller blast radius if you want to minimize behavior drift.
  - `serde_norway` — third option; maintainers explicitly disclaim long-term commitment.

  Plans 3 and 5 both reference `serde_yaml` (plan 5 step 6 parses intent frontmatter). Whichever crate is chosen must replace both call sites in lockstep.

- **`sha2`** — clean. Part of the RustCrypto suite. Constant-time guarantees aren't relevant for content hashing (REQ-RESPONSE-12 is collision resistance, not authentication), so the standard variant is fine. No active advisories.

## Structural risks

- **YAML in user-facing content is a parser-attack vector class.** YAML's complexity (tags, anchors, billion-laughs-style amplification) has historically yielded parser bugs in every implementation. Frontmatter is operator-authored, not adversary-authored, so the practical risk is low — but the attack surface exists. The mitigation is the same as the unmaintained-crate fix: pick a maintained parser and stay on its patches.
- **Frontmatter as a YAML mapping vs strict TOML/JSON.** The spec chose YAML for frontmatter ergonomics. Worth noting that the global config (plan 4) is TOML and the response data is JSONL — YAML appears only in this one slot. Consolidating to one of the existing formats would shrink the dep set, but the spec's UX argument (markdown with YAML frontmatter is the universal convention for this layout) is reasonable. Not a security ask, just visibility.
- **`sha2` algorithm choice** — REQ-RESPONSE-12 doesn't specify which SHA-2 variant. Default to SHA-256; SHA-512 would also be fine. Avoid SHA-1 for any new code path even though the `sha1` crate exists.

## Process recommendations

- Replace `serde_yaml` immediately on adoption. Don't ship plan 3 with the deprecated crate, even temporarily — `cargo-audit` will start flagging it as soon as RustSec issues an unmaintained-package advisory (likely already filed; verify before commit).
- Once swapped, add a `cargo-deny` ban on `serde_yaml` to prevent reintroduction.
- Keep YAML parsing centralized in `src/response/` and `src/runner/dispatch.rs` — if a future YAML CVE forces a swap, two call sites is recoverable; ten is not.

## Net assessment

**One concrete must-fix:** do not adopt `serde_yaml`; pick a maintained YAML crate (`serde_yml` is the leading candidate) before plan 3 lands. `sha2` carries no concerns. The YAML choice itself is fine for trusted-author frontmatter, but parser maintenance must stay current.

## Sources

- [Rust forum: serde_yaml deprecation thread](https://users.rust-lang.org/t/serde-yaml-deprecation-alternatives/108868)
- [serde_yaml unmaintained issue (rustsec/advisory-db)](https://github.com/rustsec/advisory-db/issues/2132)
- [RUSTSEC-2024-0320 (yaml-rust unmaintained)](https://rustsec.org/advisories/RUSTSEC-2024-0320.html)
