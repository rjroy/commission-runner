---
title: "Dependency security audit: Claude SDK backend"
date: 2026-05-09
status: approved
tags: [audit, security, dependencies, rust, claude, sdk, supply-chain]
modules: [commission-runner]
related: [.lore/work/plans/claude-sdk-backend.md, .lore/work/audits/foundation-and-backend-trait.md]
---

# Dependency security audit: Claude SDK backend

Audit of new crates introduced by `claude-sdk-backend.md` (plan 6). Crates already covered in earlier audits are not re-evaluated here. Plan 6 carries the highest supply-chain risk on the project.

## New crates

- `claude-agent-sdk-rs` — community Rust port of Anthropic's Python `claude-agent-sdk`, wrapping the `claude` CLI subprocess. Maintained by GitHub user `tyrchen`. Spec REQ-CLAUDE-3 explicitly names it "community."
- `which` — locates the `claude` CLI on `$PATH`.
- `regex` — used directly for the secret-redaction passes (REQ-CLAUDE-16); also pulled in transitively by other deps.

## Active findings

- **`claude-agent-sdk-rs` is the largest single supply-chain risk on the project.** Concrete concerns:
  1. **Bus factor 1.** Single GitHub maintainer (`tyrchen`). No corporate ownership, no second reviewer of record. A compromised maintainer account would have direct write access to a crate that brokers every Claude API interaction.
  2. **Position in the data flow.** Every prompt, every tool call, every response, every token-usage number passes through this crate. An exfiltration insert in any release would have full visibility into the operator's Claude usage. The `claude` CLI handles auth, so the SDK doesn't see API keys directly — but it sees the conversation contents, which is often more sensitive than the keys.
  3. **"100% feature parity with Python SDK" surface area.** Hooks system, custom tools, plugin system, bidirectional streaming. Each of those is a code path that runs in-process with the runner's privileges.
  4. **Not Anthropic-published.** The official Anthropic Rust path (if one exists in the future) would be the lower-risk choice. This crate is a re-implementation, not a wrapper around an Anthropic library.

  **Action:** before adopting, do all of the following:
  - **Pin to an exact version** (not `^X.Y`). Plan 6 step 1 already says this; enforce it.
  - **Vendor the `Cargo.lock` entry**: capture the exact SHA so a re-publish under the same version number is detectable.
  - **Read the source of the pinned version end-to-end** before committing the dep. Specifically audit: subprocess spawning, any `unsafe` blocks, network code (should be none — the CLI handles that), any environment-variable reads beyond what the spec requires.
  - **Configure `cargo-deny` to require advisory review on bumps.** Treat a `claude-agent-sdk-rs` version bump like a security review event, not a routine dep update. Add a CODEOWNERS rule or PR template note.
  - **Consider direct CLI subprocess management as the alternative.** The SDK's value is the streaming JSON protocol and message mapping. Re-implementing that against the CLI's documented stream protocol removes the supply-chain dependency at the cost of more code in this project. Trade-off worth evaluating before locking in: how much code does the SDK actually save vs. the trust burden it adds?

- **`which`** — clean. Common, small surface, used only at factory time (REQ-CLAUDE-3). Acceptable.

- **`regex`** — clean. Maintained by the rust-lang org. Used for secret-pattern redaction. Confirm the regexes are constant strings (no operator-supplied patterns ever fed to `Regex::new` at runtime); REQ-CLAUDE-16's pattern set is closed (`format_version`-bounded), so this should hold.

## Structural risks

- **Subprocess hard-abort leaves orphans (REQ-CLAUDE-14a, acknowledged).** Documented limitation, not a CVE, but a real concern: orphaned `claude` subprocesses may continue making API calls after the runner thinks the run is dead. If those calls stream tool-use events, side effects in the workspace dir continue happening with no observer. Operationally: ensure the runbook tells operators to monitor for orphaned `claude` processes on the host. A periodic `pgrep claude` check in monitoring would catch this.
- **`workspace_dir` is the agent's writable surface.** REQ-CLAUDE-10 sets the SDK's `cwd` to a config-supplied path. Whatever the agent decides to write, write-access is bounded by the OS permissions of the process running the runner. Document the trust boundary: the runner process should NOT run as a privileged user; the workspace_dir should be the only writable path of consequence.
- **`allowed_tools` and `permission_mode` are the only in-process capability boundaries.** `bypass_permissions` mode disables the SDK's permission gating entirely. Document loud warnings around any operator using `bypass_permissions` in production configs. Consider a startup warning log if any intent dir's resolved config sets `permission_mode = "bypass_permissions"`.
- **Redaction pass design** (plan 6 step 10) is two-pass to preserve the literal `Bearer` prefix. Audit-relevant detail: the redaction set is `Lazy<Regex>` constants, not operator-configurable. Good — keeps the threat model bounded. Add a unit test that asserts known-bad strings (API keys in OpenAI/Anthropic format, JWT-shaped tokens, GitHub PAT prefixes) are caught.
- **MCP servers config (REQ-CLAUDE-7's `mcp_servers`)** — opaque pass-through to the SDK. This means an operator's config can introduce additional code/network surface (any MCP server the SDK loads). Out of scope for this audit, but worth a docstring: "`mcp_servers` configuration extends the trusted code surface of the runner. Validate any MCP server before adding it to a config."
- **`claude` CLI itself is the actual API transport.** This audit does not cover the CLI binary's security (it's not a Cargo dep). Note that operator updates of the CLI happen out-of-band; an outdated CLI on a host can carry its own CVEs. Flag in the runbook.

## Process recommendations

- Treat `claude-agent-sdk-rs` version bumps as a **manual security review** PR class. Add a CODEOWNERS rule or PR template line.
- Consider mirroring the chosen pinned version to a private registry or vendored copy, so a force-republish under the same version on crates.io can't sneak into a build.
- Add an integration test (gated, since it needs a live `claude` CLI) that asserts the SDK behaves as expected with a recorded fixture. Catches the case where the SDK silently changes wire-format behavior between versions.
- Add a redaction unit test suite with realistic secret shapes; assert no plaintext leaks across all current `BackendErrorCode` paths.

## Net assessment

**Two concerns dominate plan 6:**

1. **The community Claude SDK is the biggest supply-chain risk on the project.** Pin exact, audit before adoption, treat bumps as security reviews. Seriously consider whether direct CLI subprocess management would be preferable to a single-maintainer dep at this position in the data flow.
2. **Operational risks (orphan subprocess, `bypass_permissions`, MCP server expansion) need runbook coverage.** They aren't CVEs, but they are the kinds of things that turn into incidents months after deployment when nobody remembers the trade-off was accepted.

The other deps (`which`, `regex`) are unremarkable.

## Sources

- [claude-agent-sdk-rs on crates.io](https://crates.io/crates/claude-agent-sdk-rs)
- [tyrchen/claude-agent-sdk-rs (GitHub)](https://github.com/tyrchen/claude-agent-sdk-rs)
- Foundation audit (process recs for `cargo-audit`/`cargo-deny`): `.lore/work/audits/foundation-and-backend-trait.md`
