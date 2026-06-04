---
title: "Dependency security audit: commission runner service"
date: 2026-05-09
status: approved
tags: [audit, security, dependencies, rust, integration]
modules: [commission-runner]
related: [.lore/work/plans/commission-runner-service.md, .lore/work/audits/foundation-and-backend-trait.md]
---

# Dependency security audit: commission runner service

Audit of new crates introduced by `commission-runner-service.md` (plan 5). Crates already covered in earlier audits are not re-evaluated here.

## New crates

None of substance. Plan 5 wires plans 1–4 together. The watcher uses `notify` (audited in plan 4), state writes use `rusqlite` (plan 2), response writes use `serde_yaml`/`sha2` (plan 3), config goes through plans 4's parser. No new crate appears in plan 5's step list.

## Active findings (use-of-existing-deps risks)

- **`tokio` feature surface becomes concrete here.** Plan 5 introduces `serve` (long-running runtime), signal handling for graceful shutdown, `spawn_blocking` candidates (rusqlite calls, file writes), `Notify` for queue wakeups. Once these are wired, the `tokio = { features = ["full"] }` placeholder from plan 1 should be narrowed to the actual set used (`rt-multi-thread`, `macros`, `signal`, `time`, `sync`, `fs`, `io-util`, `process` if used). Smaller surface = smaller blast radius for any future tokio advisory.
- **`tokio::sync::broadcast` is NOT used by this plan** (worker fan-out is via per-worker mpsc, not broadcast). RUSTSEC-2025-0023 (broadcast `clone` race) does not apply. If a future amendment introduces broadcast (e.g., for fan-out logging or shutdown signaling to all workers), revisit.
- **YAML frontmatter parsing now appears in plan 5 too** (step 6 dispatch reads intent frontmatter). The `serde_yaml` swap recommended in the response-format audit applies here as well — this is the second of two call sites that must change in lockstep.

## Structural risks

- **Crash-recovery semantics depend on the state DB and response file being mutually consistent.** Plan 5's recovery path (REQ-RUNNER-15+, step 12) reads stale-terminal rows from rusqlite and reconciles with response files on disk. The audit concern: a partial write of the response file followed by a crash leaves a half-written file; the reconciliation logic must treat malformed response files as "no response" and not panic. The plan acknowledges this; worth a fuzz-style test that injects truncated/corrupted JSONL during recovery.
- **Signal handling is in-process only.** SIGTERM/SIGINT trigger graceful shutdown via `CancellationToken`; SIGKILL is observed only on next start. Cancellation grace is bounded (REQ-CONFIG-11), so a stuck backend can't hold shutdown indefinitely. The plan-6 caveat REQ-CLAUDE-14a (orphan `claude` subprocess after hard-abort) lives here in practice; the runner's responsibility ends at "I dropped my handle." Document in the runbook that operators may need to reap orphaned subprocesses.
- **Watcher crash recovery on inotify exhaustion.** Plan 5 open-question already names this: when `notify` returns a terminal error, the runner exits. That's the safer default — silent fallback to scan-only mode would mask a config problem (`fs.inotify.max_user_watches` too low) until an event was missed. Keep the loud-fail behavior.
- **Per-worker concurrency.** Each watched dir gets one worker (REQ-RUNNER-12); within a dir, intents serialize. Cross-dir parallelism is the runtime's worker-thread pool. No shared mutable state across workers other than the state DB (mutex-protected) and the registry (read-only after startup). The risk class is "deadlock between worker tasks" not "data race."
- **`spawn_blocking` for fs writes** — plan 5 mentions deferring this decision. If sync writes block the runtime under load, latency manifests as backpressure on the sink (plan 1 step 5), which is observable. Not a CVE risk; an operational one.

## Process recommendations

- Narrow `tokio` features before plan 5 ships. List the exact features used and remove `"full"`.
- Add a recovery fuzz test that corrupts response JSONL files in known-bad ways (truncation, invalid JSON line, `format_version` mismatch) and asserts the runner re-dispatches the intent without panicking.
- Add a `cargo-deny` rule that bans direct `std::process::Command` spawning outside the backend module (plan 6 needs it for the `claude` CLI; plan 5 should not need it). Prevents accidental shell-out from creeping into the runner.
- Wire `cargo-audit` and `cargo-deny` to CI here (plan 1's audit deferred this to plan 5; plan 5 is where it lands).

## Net assessment

No new dependencies → no new advisory exposure introduced by plan 5 itself. The audit work for plan 5 is integration-shaped: tighten tokio features, add the CI scanning, add fuzz coverage on the recovery path, and inherit the `serde_yaml` swap from the response-format audit.

## Sources

- [Tokio advisories](https://rustsec.org/packages/tokio.html)
- [RUSTSEC-2025-0023 (tokio broadcast)](https://rustsec.org/advisories/RUSTSEC-2025-0023.html)
- Foundation audit: `.lore/work/audits/foundation-and-backend-trait.md`
- Response-format audit (serde_yaml swap): `.lore/work/audits/response-format.md`
