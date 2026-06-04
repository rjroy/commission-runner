---
title: "Implementation plan: commission runner service"
date: 2026-05-08
status: approved
tags: [plan, runner, orchestration, file-watcher, workers, hot-reload, integration-tests]
modules: [commission-runner]
related: [
  .lore/work/specs/commission-runner-service.md,
  .lore/work/plans/foundation-and-backend-trait.md,
  .lore/work/plans/state-db-choice.md,
  .lore/work/plans/response-format.md,
  .lore/work/plans/global-config-schema.md,
  .lore/work/audits/commission-runner-service.md
]
---

# Plan: Commission Runner Service

This is plan 5 of 6. It implements the parent commission-runner-service spec: the `serve` binary entry point, the per-directory worker model, the filesystem watcher (with periodic-scan fallback), the dispatch loop, the startup ordering (recovery sweep → stale-terminal pass → start workers), signal-handled drain shutdown, and the cross-cutting integration tests that exercise everything plans 1-4 produced. Plan 6 (Claude SDK backend) lands after this; the runner is testable end-to-end against the FakeBackend from plan 1.

## Spec Reference

**Spec**: `.lore/work/specs/commission-runner-service.md`

Requirements addressed:

- REQ-RUNNER-1 (foreground process; SIGINT/SIGTERM; clean shutdown drains in-flight) → Steps 2, 12
- REQ-RUNNER-2 (CLI-provided config path; missing/invalid config exits non-zero with clear error) → Step 1 (config integration); plan 4 owns parsing
- REQ-RUNNER-3 (config hot-reload; failed reload retains prior config) → Step 11
- REQ-RUNNER-4 (per-dir blocks: name, intent_dir, response_dir, backend, backend_config; state_db is service-wide global) → consumed via plan 4's `ResolvedConfig`
- REQ-RUNNER-5 (per-intent frontmatter overrides; allowed set is per-backend) → Step 6 (worker dispatch path); plan 1 step 10 provides the helper
- REQ-RUNNER-6 (failed dir is reported and skipped; other dirs run) → Step 5
- REQ-RUNNER-7 (filesystem notifications; arrival order; only `.md` non-dotfiles) → Steps 3, 4
- REQ-RUNNER-8 (intent file shape: YAML frontmatter delimited by `---`, possibly empty body; malformed → recorded `malformed`) → Step 6
- REQ-RUNNER-9 (intent files not modified/moved/deleted by service) → Steps 4, 6 (negative requirement)
- REQ-RUNNER-10 (state values: pending, in_progress, succeeded, failed, malformed; state persists) → consumed via plan 2
- REQ-RUNNER-11 (terminal records skipped on startup/scan; operator-driven retry path) → Steps 7, 4
- REQ-RUNNER-11a (in_progress orphans → failed on startup with "did not complete" + corresponding failure response) → Step 7
- REQ-RUNNER-12 (intent_id scalar; natural key (dir_name, filename); rename = new id) → consumed via plans 1+2
- REQ-RUNNER-12b (file-existence check at dispatch; transition orphan pendings to failed; sweep applies at startup and during scans) → Steps 4, 6, 7
- REQ-RUNNER-13 (backend trait: async run, intent + cancel + sink → summary or error) → consumed via plan 1
- REQ-RUNNER-14 (≥1 backend implementation required for usefulness; trait independent of any specific impl) → consumed via plan 6
- REQ-RUNNER-15 (panic in backend → caught, converted to failed, runner continues) → Step 6
- REQ-RUNNER-16 (one response file per processed intent in dir's response dir) → consumed via plan 3
- REQ-RUNNER-17 (response file structure) → consumed via plan 3
- REQ-RUNNER-18 (response also written for failed/malformed; collision exception) → consumed via plan 3
- REQ-RUNNER-19 (per-dir worker; serial within dir; arrival order) → Steps 4, 5
- REQ-RUNNER-20 (workers run concurrently; no global concurrency cap) → Step 5
- REQ-RUNNER-21 (concurrent state DB writes are safe; DB is single source of truth) → consumed via plan 2
- REQ-RUNNER-22 (failure marks failed + writes failure response; no automatic retry) → Step 6
- REQ-RUNNER-23 (operator-driven retry: clear/delete state entry → reprocess + overwrite response) → consumed via plan 2 + plan 3
- REQ-RUNNER-24 (service-internal failures: log error; exit only when continued operation impossible; transient errors back off + continue) → Steps 9, 10, 11, 12
- REQ-RUNNER-25 (structured logs at startup, config (re)load, dir start/stop, intent enqueue/start/complete, errors) → Step 13

Cross-cutting validation (parent spec AI Validation): integration tests live in this plan because they exercise the runner orchestration end-to-end (multi-dir parallelism, crash recovery, hot-reload).

Dependencies on other plans (this plan WIRES them):

- Plan 1: `Backend` trait, `Registry`, `apply_overrides`, `FakeBackend`, sink + bounded channel.
- Plan 2: `StateManager` (open, observe, begin_dispatch, complete, sweep_in_progress_to_failed, sweep_pending_with_missing_files, terminal_in_dir, lookup_*).
- Plan 3: `ResponseWriter`, `SidecarWriter`, `recovery::recover_orphan`, `recovery::check_stale_terminal`, frontmatter constructors, redaction enforcer.
- Plan 4: `config::load`, `config::reload`, `ResolvedConfig`, `ResolvedConfigView`, `ConfigDiff`.

## Codebase Context

After plans 1-4, all module surfaces exist except `src/runner/`. This plan introduces:

```
src/runner/
├── mod.rs           # service entry: build registry, load config, run startup sequence, spawn workers, join
├── watch.rs         # filesystem watcher (notify) + periodic-scan tick
├── enqueue.rs       # discovery: scan + watch events → arrival-ordered queue per dir
├── worker.rs        # per-dir serial dispatch loop
├── dispatch.rs      # one intent: read file, validate frontmatter, build ResolvedIntent, run backend, finalize response
├── recovery.rs      # startup orchestration: open DB, sweep_in_progress, stale-terminal pass, then start workers
├── shutdown.rs      # SIGINT/SIGTERM trapping; drain coordinator
└── cancel.rs        # per-run cancellation + grace-window enforcement (REQ-BACKEND-11 hard-abort)
```

`src/main.rs` (plan 1+2) gains the `serve` subcommand handler that calls `runner::serve(&cfg)`. `src/log.rs` (plan 1) is replaced by `log::init_from(&ResolvedGlobals)` which honors the config's `log_level` and `log_format`.

## Implementation Steps

### Step 1: `serve` subcommand entry

**Files**: `src/main.rs`, `src/runner/mod.rs`

**Addresses**: REQ-RUNNER-1 (process entry), REQ-RUNNER-2 (config load).

`main.rs` `serve` handler:

```rust
TopCommand::Serve => {
    let registry = backend::registry::Registry::default_with_backends();  // plan 6 registers claude-sdk
    let cfg = config::load(&cli.config, &registry).map_err(|e| { eprintln!("{e}"); std::process::exit(2); })?;
    log::init_from(&cfg.globals);
    runner::serve(cli.config, cfg, registry).await?;
    Ok(())
}
```

`runner::serve(config_path: PathBuf, cfg: ResolvedConfig, registry: Registry) -> Result<()>` is the orchestration entry point. It owns the lifetime of every long-lived component (state DB, workers, watcher, signal trap).

A failure during startup BEFORE workers spawn (config invalid, state DB unopenable, recovery sweep errors) causes a non-zero exit per REQ-RUNNER-2 / REQ-RUNNER-24.

### Step 2: Logging configured from globals

**Files**: `src/log.rs`

**Addresses**: REQ-CONFIG-22 (log_level/log_format apply to subsequent log events on hot-reload), REQ-RUNNER-25 (structured logs).

Replace `init_default()` with:

```rust
pub fn init_from(globals: &ResolvedGlobals) -> tracing::Dispatch;
pub fn reload(globals: &ResolvedGlobals);
```

`init_from` builds a `tracing_subscriber` registry layer:
- `LogFormat::Text` → `tracing_subscriber::fmt::layer().compact()`.
- `LogFormat::Json` → `tracing_subscriber::fmt::layer().json()`.
- `EnvFilter` is built from `log_level`. We DON'T honor `RUST_LOG` env var (the spec says "Log format and level are configurable via the global config" — env-var override would surprise operators).

The subscriber is installed once globally; the `EnvFilter` and format layer are wrapped in a `reload::Layer` so `log::reload(globals)` swaps the filter and format on hot-reload (REQ-CONFIG-22).

### Step 3: Filesystem watcher

**Files**: `src/runner/watch.rs`

**Addresses**: REQ-RUNNER-7, REQ-RUNNER-3 (watcher on config file too), parent spec Constraint ("tolerate notification loss with periodic directory scans").

```rust
pub struct DirWatcher {
    handle: notify::RecommendedWatcher,
    rx: mpsc::Receiver<DirEvent>,
}

pub enum DirEvent {
    IntentCreated { dir_name: String, filename: String },
    ConfigChanged,
    PeriodicTick { dir_name: String },     // every 30s, triggers a directory scan
    WatcherError(notify::Error),
}
```

Implementation:
- Use `notify::recommended_watcher` (cross-platform). Map `EventKind::Create` and `EventKind::Modify(MetadataKind::Any)` on a watched intent dir to `IntentCreated` events. Filter out anything where `path.extension() != Some("md")` or `path.file_name()` starts with `.` (REQ-RUNNER-7).
- Watch the config file path with the same watcher; map any change to `ConfigChanged`.
- A `tokio::time::interval(Duration::from_secs(30))` produces `PeriodicTick` per watched dir, regardless of watcher events. Scan cadence is hard-coded for v1 (open question in plan 1 step 12 noted; revisit if operators need configurability).
- The `DirEvent` channel is consumed by `enqueue` (Step 4). Unbounded — the channel is internal and small in steady state; backpressure isn't useful here (we don't want to drop fs events).

REQ-RUNNER-9 (read-only intent dir): the watcher only observes; it does not write. Enforcement is by code review — no `fs::write`, `fs::create_dir`, or `OpenOptions::write` against the intent_dir paths.

REQ-RUNNER-24 (transient errors back off): `WatcherError` events are logged at error level. The runner does not exit; the next event or the next tick continues normally. If the OS notification subsystem fails entirely (notify returns terminal error), the watcher returns and the runner exits with error.

### Step 4: Discovery and arrival-ordered enqueue

**Files**: `src/runner/enqueue.rs`

**Addresses**: REQ-RUNNER-7 (arrival order), REQ-RUNNER-11 (skip terminal), REQ-RUNNER-12b (file-presence check; orphan pending sweep on scan), REQ-RUNNER-19 (per-dir queue).

Per dir, the `enqueue` task owns:

- A `VecDeque<u64>` of `intent_id`s waiting to be dispatched (FIFO).
- A `tokio::sync::Notify` to wake the worker.

Discovery flow:

- On `IntentCreated { dir_name, filename }`:
  1. Compute the intent file path: `<dir.intent_dir>/<filename>`.
  2. Read the file bytes (lazily — only the first time we see a hit). Compute SHA-256 (plan 3 step 2).
  3. Call `state.observe(dir_name, filename, &hash)` (plan 2 step 6) — this is idempotent and returns the canonical `intent_id`.
  4. Look up the current state row; if terminal (succeeded/failed/malformed), skip (REQ-RUNNER-11).
  5. Otherwise enqueue the `intent_id` and notify the worker.

- On `PeriodicTick { dir_name }`:
  1. List the directory (`std::fs::read_dir`) filtered to `.md` non-dotfiles.
  2. For each entry, perform the same flow as `IntentCreated` (the observe + lookup is idempotent).
  3. After the scan, run `state.sweep_pending_with_missing_files(...)` for THIS dir (REQ-RUNNER-12b): pass a closure that checks `<dir.intent_dir>/<filename>` exists. Missing-file pendings are transitioned to failed, and a failure response is materialized (Step 7's helper that plan 5 also uses for the startup pass).
  4. Anything still pending after sweep is enqueued (already covered by the per-entry path).

REQ-RUNNER-7 (arrival order): the enqueue is FIFO. Since the channel from the watcher is FIFO and the periodic scan iterates `read_dir` in OS order, the queue order is "events first as they arrive, scan-discovered intents in `read_dir` order". `read_dir` order is OS-dependent (ext4: insertion-order; macOS: hash order). The spec says "arrival order"; the canonical test case (success criterion: "two intent files dropped into the same dir back-to-back are processed in arrival order, one at a time") relies on watcher events, not scans, so the FIFO from the watcher is sufficient. Document the scan-order caveat in the module doc.

### Step 5: Per-dir workers

**Files**: `src/runner/worker.rs`

**Addresses**: REQ-RUNNER-6, REQ-RUNNER-19, REQ-RUNNER-20.

```rust
pub struct WorkerHandle {
    pub dir_name: String,
    pub task: JoinHandle<()>,
    pub cancel: CancellationToken,
    pub queue_signal: Arc<Notify>,
}
```

For each dir in `cfg.intent_dirs`, the runner constructs:
1. A backend instance via `registry.build(&dir.backend, &dir.backend_config)`.
   - On `Err(BackendError)` (factory failed) — REQ-RUNNER-6 + REQ-BACKEND-19: log error, mark this dir as failed-to-start, do NOT spawn a worker. Continue with next dir. Plan 4's diagnostic was at config-validate time; this is the runtime factory-construction failure.
2. A worker task via `tokio::spawn(worker_loop(...))`.

`worker_loop`:
- Owns the `Box<dyn Backend>` instance.
- Holds shared `Arc<StateManager>` and the dir's `Arc<ResponseWriter>`.
- Loops on the queue:
  - `queue_signal.notified().await` then drain all available IDs.
  - For each ID: invoke `dispatch::run_one(...)` (Step 6).
  - On cancellation token trip: stop processing the queue. If a dispatch is mid-flight, it observes the same token and shuts down per REQ-BACKEND-11.

REQ-RUNNER-19 (serial within dir): no concurrent dispatches inside `worker_loop`. The task processes one ID, awaits completion, then the next.

REQ-RUNNER-20 (concurrent across dirs, no global cap): every dir gets its own task; tokio's multi-thread runtime schedules them across cores. No semaphore is interposed.

### Step 6: Dispatch one intent

**Files**: `src/runner/dispatch.rs`

**Addresses**: REQ-RUNNER-8, REQ-RUNNER-12b (existence check before in_progress), REQ-RUNNER-15, REQ-RUNNER-22, REQ-RUNNER-5 (override application), REQ-RESPONSE-3 (collision check), REQ-RESPONSE-18 (sidecar create + state transition order), REQ-STATE-10b (operator-clear race), REQ-RESPONSE-19a (canonical response only after rename).

**Definitive ordering rule (resolves the operator-clear race):** the terminal state transition (`state.complete`) runs BEFORE the response file rename. Once the rename happens, the response is canonical (REQ-RESPONSE-19a). REQ-STATE-10b's "no final response file written" verdict applies only if the operator clear is observed before the rename. Therefore: detect `OperatorClear` at the `state.complete` call site, and short-circuit BEFORE invoking `ResponseWriter::finalize`.

`pub async fn run_one(ctx: &DispatchCtx, intent_id: u64) -> ()` performs the following steps. Steps must execute in this order; the prose annotations document why each ordering matters.

1. **Lookup natural key.** `let row = state.lookup_by_id(intent_id).await?;`. Absent → operator cleared between enqueue and dispatch; log info, return.
2. **Compute intent path.** `<dir.intent_dir>/<row.filename>`.
3. **File-presence check** (REQ-RUNNER-12b). `std::fs::metadata(intent_path)`. Absent → call `state.complete(intent_id, Failed, &BackendError{ code: internal, message: "intent file no longer present", ... })`; on `Applied`, write the no-sidecar failure response (Step 8 helper); on `OperatorClear`, return without writing. Done.
4. **Read bytes + hash.** `let bytes = fs::read(intent_path)?; let hash = sha256_hex(&bytes);`.
5. **Parse frontmatter** (REQ-RUNNER-8):
   - File must start with `---\n`; find the next `---\n` line.
   - Parse the block between with `serde_yaml::from_str` (empty block permitted; field-less mapping is valid YAML).
   - Body is everything after the second `---\n`.
   - On any failure: call `state.complete(intent_id, Malformed, ...)`; on `Applied`, call `ResponseWriter::finalize_malformed` (plan 3 step 9). Return.
6. **Apply per-intent overrides** (REQ-RUNNER-5):
   - `let entry = registry.lookup(&dir.backend)?;` (validated at config load; should not fail).
   - Convert frontmatter from `serde_yaml::Value` to `serde_json::Value` once at the dispatch boundary so plan 1's `apply_overrides` keeps a JSON-only dependency surface (per plan 1 review fix).
   - `let (resolved_config, ignored) = backend::apply_overrides(&dir.backend_config, &frontmatter_json, &entry.override_allowed);` (plan 1 step 10).
   - For each field in `ignored`, log `warn` with `intent_id`, `dir_name`, and the field name.
7. **Pre-existing collision check** (REQ-RESPONSE-3):
   - `response_writer.check_collision(&intent_stem)`. On `Err(PreExistingResponse(path))`: call `state.complete(intent_id, Failed, &BackendError{ code: internal, message: "response file already exists at <path>...", ... })`. **Do NOT write a new response file** (REQ-RESPONSE-3 exception). Return.
   - REQ-RESPONSE-3a (operator retry): the spec says retry is signaled by the state DB record being in cleared state at dispatch time. Operationally, that means: a cleared record produces a fresh `pending` row via `state.observe` (plan 2 step 4), and at dispatch time `check_collision` is called against any pre-existing response. The discriminator is the state row's content_hash vs. the current intent's hash: if they match, the prior run completed successfully on this exact intent body and the response file was preserved → still a collision (operator must explicitly delete the response file too). If they differ, the operator has edited the intent and wants a fresh run → `check_collision` does NOT short-circuit; the worker proceeds and the eventual finalize overwrites. Implementation: extend `check_collision` to take the current `content_hash` and the state row's prior `content_hash` (None on first dispatch, Some on retry); short-circuit only when both are present and equal.
8. **Begin dispatch** (REQ-RESPONSE-18 ordering — state transition first, sidecar create second). Call `state.begin_dispatch(intent_id).await`:
   - `Applied` → proceed.
   - `Stale` (someone else moved it) → log info, return.
   - `OperatorClear` (race) → log info, return. No sidecar exists yet.
9. **Create sidecar.** `SidecarWriter::create(&dir.response_dir, &intent_stem)`. On error: call `state.complete(intent_id, Failed, &BackendError{ code: internal, message: "sidecar creation failed: <err>", ... })`; do not write a response file via the standard finalize path (no sidecar exists); call the no-sidecar failure helper. Return.
10. **Build `ResolvedIntent`** (plan 1 step 6 — note the cross-plan amendment listed in Step 17 below): `{ intent_id, dir_name, body, frontmatter (as serde_json::Value), resolved_config, cancellation_deadline }` where `cancellation_deadline = Duration::from_secs(globals.snapshot().cancellation_deadline_secs as u64)`. The snapshot is taken HERE (live read) so a hot-reload that lowered the deadline takes effect on the next dispatch (REQ-CONFIG-22 "applies to subsequent runs only").
11. **Set up cancellation.** Clone the worker's `CancellationToken`. Per Step 12 (shutdown coordinator below), the same token is used for both shutdown and per-dispatch cancellation; the deadline gates only `interrupt()`, never the in-flight dispatch as a whole during clean shutdown (see Step 12 fix).
12. **Set up the sink.** Bounded mpsc channel (capacity 16). Worker holds the receiver; the backend gets the sender wrapped in `TurnSink`.
13. **Drive the backend with grace enforcement** (REQ-RUNNER-15, REQ-BACKEND-11). In a single tokio task, run the backend wrapped in `AssertUnwindSafe(...).catch_unwind()`. Concurrently, a sink-drain task reads from the receiver and calls `sidecar.append(...)` for each `StampedTurn`. The two tasks join when the backend returns AND the sink is closed (REQ-BACKEND-4a). The grace window from `run_with_grace` (plan 5 step 9) is applied here:
    - `let outcome = run_with_grace(cancel.clone(), intent.cancellation_deadline, backend_future).await;`
    - `RunWithGraceOutcome::Completed(Ok(Ok(summary)))` → success.
    - `Completed(Ok(Err(backend_error)))` → backend-reported failure.
    - `Completed(Err(panic))` → REQ-BACKEND-10: synthesize `BackendError{ code: internal, message: "backend panicked: <msg>", ... }`.
    - `HardAborted` → backend exceeded grace deadline after cancel token tripped; synthesize `BackendError{ code: cancelled, message: "exceeded cancellation grace; hard-aborted", ... }`.
14. **Close sidecar.** `sidecar.close()`. The receiver task already drained as the sink was dropped by the backend (or by the grace timeout).
15. **Build and redact frontmatter** (plan 3 step 5 + step 11).
    - Pick the constructor by outcome: `for_success` / `for_failure`.
    - Apply runner-side redaction using the `ResolvedConfigView` predicate from plan 4 step 9.
16. **Transition state to terminal — BEFORE finalize** (REQ-STATE-10b enforcement boundary). Call `state.complete(intent_id, terminal, error.as_ref()).await`:
    - `Applied` → proceed to step 17 (finalize).
    - `OperatorClear` → operator cleared mid-dispatch. Per REQ-STATE-10b: delete the sidecar (`SidecarWriter::delete(&sidecar_path)`), do NOT compose markdown, do NOT rename. Log info. Return.
    - `Stale` → impossible at this boundary (the worker holds the in_progress state until this call); if it happens, it's a bug; log error, delete sidecar, return.
17. **Finalize response** (plan 3 step 8). `response_writer.finalize(&intent_stem, &sidecar_path, fm)?`. The rename inside `finalize` is the moment the response becomes canonical (REQ-RESPONSE-19a). Failure here is unusual (e.g., disk full); on error, log error and return — the state row is already terminal, so the next startup's stale-terminal pass will surface the inconsistency. The sidecar remains for forensics; do not auto-delete it on finalize-failure.

REQ-RUNNER-22 (no automatic retry): the dispatch returns either way. Worker dequeues the next intent.

**Cross-plan amendment required:** plan 1's `ResolvedIntent` struct must add `pub cancellation_deadline: Duration`. Plan 6 (claude-sdk-backend) reads it. Plan 1's draft predates this resolution; flag in plan 1's Open Questions section pointing here.

### Step 7: Startup orchestration

**Files**: `src/runner/recovery.rs`, `src/runner/mod.rs`

**Addresses**: REQ-RUNNER-11a (in_progress orphans → failed), REQ-RUNNER-12b (orphan pending sweep at startup), REQ-RESPONSE-21a (ordering: load → open DB → recovery sweep → stale-terminal pass → start workers), REQ-RESPONSE-22a (stale-terminal warn-only).

`runner::serve` performs (in order):

1. Config already loaded by `main` (Step 1).
2. Open state DB: `StateManager::open(&cfg.globals.state_db_path)`. Migrations applied here per plan 2 step 8. Failure → exit non-zero (REQ-RUNNER-24: state DB unrecoverable).
3. Recovery sweep across all dirs (REQ-RUNNER-11a):
   - `let orphans = state.sweep_in_progress_to_failed("service did not complete this run", now).await?;`
   - For each orphan, look up the dir config (by `dir_name`) and call `response::recovery::recover_orphan(&dir.response_dir, &intent_stem, fm_template)?`. `fm_template` is built from the intents+state row (intent_id, dir_name, filename, intent_path, intent_content_hash, started_at as `created_at`, ended_at as `now`, status `failed`, turn_count placeholder). The recovery returns `MaterializedFromSidecar` / `FinalizeRaceResolved` / `NoEvidence`. On `NoEvidence`, write a no-sidecar failure response via `finalize_recovery_no_sidecar`.
   - This pass is parallel across dirs (REQ-RESPONSE-21a permits).
4. Orphan pending sweep across all dirs (REQ-RUNNER-12b at startup):
   - For each dir, `state.sweep_pending_with_missing_files(...)`. The closure resolves `<dir.intent_dir>/<row.filename>` and returns `metadata().is_err()`. The sweep transitions the missing rows to `failed`; for each transitioned row, write a failure response with message "intent file no longer present" via `finalize_recovery_no_sidecar`.
5. Stale-terminal pass (REQ-RESPONSE-22a):
   - For each dir, `state.terminal_in_dir(&dir_name).await?` (plan 2 step 5). For each `TerminalRow`, call `response::recovery::check_stale_terminal(&intent_path, &row.content_hash)`:
     - `InSync` → no-op.
     - `StaleEdit { current_hash }` → log `warn` with `dir_name`, `intent_id`, `filename`, stored hash, current hash.
     - `Absent` → no-op (silent skip per REQ-RESPONSE-22a).
   - This pass is parallel across dirs AND parallel-with-step-3-and-step-4 within a dir: step 3 touches `in_progress` rows, step 4 touches `pending` rows, step 5 touches terminal rows. The state predicates do not overlap (a row has exactly one state at a time), so concurrent transactions targeting different state predicates within a dir are non-conflicting at the SQLite WAL level. The implementer MAY launch all three passes for all dirs as one `tokio::join_all` set, bounded by a small semaphore (e.g., 8) to prevent thrashing the state DB mutex.
6. Workers MAY start only after steps 3, 4, 5 all complete. Build `WorkerHandle` per dir (Step 5). Start the watcher (Step 3). Start the enqueue tasks (Step 4).

### Step 8: Failure-response helper

**Files**: `src/runner/recovery.rs` (call site); the primitive lives in plan 3.

**Addresses**: REQ-RUNNER-18 (failure response also written), REQ-RESPONSE-21 (recovery without sidecar).

The plan-3 primitive is named `ResponseWriter::finalize_no_sidecar(intent_stem: &str, fm: ResponseFrontmatter) -> Result<(), ResponseError>` — see plan 3 step 9a for the contract. Behavior: composes a markdown body with empty turn log block + the failure Summary, writes via the same temp+rename atomic path as `finalize`, no sidecar to delete. Used by:

- Step 6 sub-step 3 (file disappeared between observe and dispatch).
- Step 6 sub-step 9 fallback (sidecar creation failed).
- Step 7 sub-step 3 (`RecoveryOutcome::NoEvidence`).
- Step 7 sub-step 4 (orphaned pending whose intent file went missing).

The plan-5 implementer constructs the appropriate `ResponseFrontmatter` (using plan 3 step 5's `for_failure` or `for_recovery` constructor) and calls the helper. If plan 3 ships without `finalize_no_sidecar`, this step is the cross-plan blocker — verify plan 3's step 9a before writing the call sites.

### Step 9: Cancellation and grace enforcement

**Files**: `src/runner/cancel.rs`

**Addresses**: REQ-BACKEND-11 (hard-abort), REQ-RUNNER-1 (clean shutdown drain).

```rust
pub async fn run_with_grace<F, T>(token: CancellationToken, deadline: Duration, fut: F) -> RunWithGraceOutcome<T>
where F: Future<Output = T>;

pub enum RunWithGraceOutcome<T> {
    Completed(T),
    HardAborted,    // grace expired after token tripped
}
```

Implementation: `tokio::select!` between `fut`, and `token.cancelled()` followed by `tokio::time::sleep(deadline)`. The first arm to complete wins. If the cancel arm wins, the future is dropped (Tokio drops the polled future at the next yield point); we report `HardAborted`.

Used by step 6 dispatch to enforce REQ-BACKEND-11.

### Step 10: Hot-reload application

**Files**: `src/runner/mod.rs`

**Addresses**: REQ-RUNNER-3, REQ-CONFIG-21, REQ-CONFIG-22, REQ-CONFIG-22a.

When `DirEvent::ConfigChanged` arrives:

1. `let outcome = config::reload(&cfg_path, &current_cfg, &registry);`
2. On `Err(e)`: log `error`, retain prior config, continue (REQ-RUNNER-3).
3. On `Ok(ReloadOutcome::Rejected(e))` (e.g., StateDbPathChanged): log `error`, retain prior, continue.
4. On `Ok(ReloadOutcome::Accepted(new_cfg))`:
   a. Build the diff: `config::reload::diff(&current_cfg, &new_cfg)`.
   b. Apply globals: `log::reload(&new_cfg.globals)`. The cancellation deadline picked up from `new_cfg.globals` is read live by `run_with_grace` callers, so subsequent dispatches see the new value (REQ-CONFIG-22).
   c. Stop removed dirs:
      - For each removed name, signal the worker's cancel token, await its task via `JoinHandle::await` (worker drains its current dispatch — REQ-CONFIG-21 "drain means current in-flight intent completes against the old backend"). Drop the backend instance.
   d. Rebuild modified dirs (REQ-CONFIG-21):
      - Same drain as remove (worker sees cancel, finishes current dispatch with old backend).
      - After old worker has joined, construct a new backend with the new config (REQ-CONFIG-22a: globals are already the new ones).
      - Spawn a new worker.
   e. Add new dirs: as in step 7's per-dir construction.
5. Replace `current_cfg` with `new_cfg`.

REQ-CONFIG-22a (atomicity): the diff is computed before any application; globals are set before any rebuild; new instances see new globals. No interleaving.

REQ-RUNNER-3 (modified per-dir settings apply to subsequent intents only): the drain step ensures the current intent finishes on the OLD backend with the OLD config, then the new instance handles the next intent.

### Step 11: Hot-reload error handling and back-off

**Files**: `src/runner/mod.rs`

**Addresses**: REQ-RUNNER-24 (transient errors back off and continue).

When `DirEvent::ConfigChanged` arrives during a write that's still in progress (the watcher fires multiple events for one operator save; common with editors that write+rename), parsing may fail on a partial file. The reload path treats this as a transient error: log at `error`, retain the prior config, continue. The next watcher event (the editor's final write) triggers a new reload attempt.

A debounce of 250 ms on `ConfigChanged` events smooths editor save-storms; a `tokio::time::sleep` after first `ConfigChanged` swallows further `ConfigChanged` events during that window. Implementation: a small task that takes the next event after the sleep concludes.

### Step 12: Shutdown coordinator

**Files**: `src/runner/shutdown.rs`

**Addresses**: REQ-RUNNER-1.

```rust
pub async fn install_signal_handlers() -> CancellationToken;
```

Spawns a task that listens for `SIGINT` and `SIGTERM` (via `tokio::signal::unix::signal`). On first signal, trips the returned `CancellationToken`. On a second signal during drain, escalate by exiting non-zero immediately (matches operator expectations: "I asked for shutdown twice, just go").

The runner's main loop:

```rust
let shutdown = install_signal_handlers().await;
loop {
    select! {
        _ = shutdown.cancelled() => break,
        ev = watcher.recv() => handle_event(ev).await,
    }
}
// Drain phase
for worker in workers {
    worker.cancel.cancel();
    worker.task.await?;     // worker exits when its queue is drained AND cancel is set
}
```

REQ-RUNNER-1 (finishes any in-flight intent before exit): the worker's loop checks the cancel token only between dispatches. The current dispatch is allowed to complete WITHOUT a runner-side timeout — `cancellation_deadline_secs` (REQ-CONFIG-22) governs ONLY backend-cancel grace inside an active `run`, never shutdown drain. An operator with a short `cancellation_deadline_secs` (e.g., 2s) will not see hard-aborted intents on clean shutdown; they see the in-flight intent complete naturally on the old backend, then the worker exits. A second SIGINT escalates per the two-strikes rule above (immediate non-zero exit) — that is the operator's escape hatch when an in-flight dispatch is hung.

This separation is critical: REQ-CONFIG-22 talks about "subsequent runs" for `cancellation_deadline_secs` because the field is about per-run cancellation grace, not service-level shutdown timeout. The spec defines no shutdown timeout; v1 doesn't synthesize one.

### Step 13: Structured logging vocabulary

**Files**: scattered across `src/runner/*.rs`

**Addresses**: REQ-RUNNER-25.

Standardize on the following `tracing` events (with field schemas):

| Event | Level | Fields |
|---|---|---|
| `runner.startup` | info | `schema_version`, `intent_dir_count`, `state_db_path` |
| `runner.config.loaded` | info | (Step 1's startup summary line) |
| `runner.config.reload.success` | info | `added`, `removed`, `modified` (counts) |
| `runner.config.reload.error` | error | `message` |
| `runner.dir.start` | info | `dir_name`, `backend` |
| `runner.dir.stop` | info | `dir_name`, `reason` |
| `runner.dir.failed_to_start` | error | `dir_name`, `error` |
| `runner.intent.enqueue` | debug | `dir_name`, `intent_id`, `filename` |
| `runner.intent.start` | info | `dir_name`, `intent_id`, `backend` |
| `runner.intent.complete` | info | `dir_name`, `intent_id`, `status`, `duration_ms`, `error_code` (when failed) |
| `runner.intent.malformed` | warn | `dir_name`, `intent_id`, `reason` |
| `runner.intent.collision` | warn | `dir_name`, `intent_id`, `path` |
| `runner.recovery.materialize` | info | `dir_name`, `intent_id`, `outcome`, `turn_count` |
| `runner.recovery.stale` | warn | `dir_name`, `intent_id`, `stored_hash`, `current_hash` |
| `runner.shutdown.start` | info | `reason` |
| `runner.shutdown.complete` | info | `drained_count` |

Field names use dot-notation; tracing's structured emission preserves them. `log_format = json` produces newline-delimited JSON suitable for collectors.

### Step 14: Cross-cutting integration tests

**Files**: `tests/integration/multi_dir.rs`, `tests/integration/crash_recovery.rs`, `tests/integration/hot_reload.rs`, `tests/integration/golden_path.rs`, helpers in `tests/integration/common/`

**Expertise**: testing rigor.

These tests are the spec's AI Validation deliverables. They use the FakeBackend (plan 1 step 9, behind `feature = "test-fixtures"`) plus a tempfile-based scratch state DB and response dir.

**`golden_path.rs`** (success criteria 1, 2):
- Build a config with one dir, FakeBackend selector, scripted output.
- Drop a well-formed intent file. Wait (with bounded timeout, e.g., 5s) for `<stem>.response.md`.
- Assert: frontmatter parses; `status: succeeded`; turn log has expected count; sidecar absent.

**`multi_dir.rs`** (success criterion 3, REQ-RUNNER-19, REQ-RUNNER-20):
- Build a config with two dirs. Each has a FakeBackend that takes 200 ms to produce its turn.
- Drop two intents in dir A back-to-back; drop one intent in dir B at the same time.
- Assert:
  - Dir A's two responses arrive in arrival order (assert on intent_id ordering matching observe order).
  - Dir B's response arrives concurrently with dir A's first response (assert wall-clock total ≈ 400 ms, not 600 ms).
  - All three responses present.

**`crash_recovery.rs`** (success criterion 5, REQ-RUNNER-11a, REQ-RESPONSE-21):
- Start a runner against tempfile DB and response dir, with a FakeBackend script that emits 3 turns then awaits a never-fired completion (backend hangs).
- Drop an intent. Wait until the sidecar has 3 turns (poll the file).
- Send SIGKILL to the runner process (or: drop the runtime mid-dispatch — the test crate constructs a fresh tokio runtime so it can `drop` it; this is a unit-style simulation of the crash without an external process).
- Restart the runner against the same DB and response dir.
- Assert: state row transitioned to `failed`; `<stem>.response.md` exists with `status: failed`, `error_code: internal`, message "service did not complete this run", turn log embeds the 3 turns; sidecar absent.

**`hot_reload.rs`** (success criterion 8, REQ-CONFIG-21):
- Start runner with config A (one dir). Drop and process an intent successfully.
- Edit the config file to add a second dir (write file via temp+rename to simulate editor). Wait for reload (debounce + reload completion).
- Drop an intent in the second dir; assert it processes.
- Edit the config file to remove the first dir; assert dir-stop event in logs and that the worker drained.

Common helpers:
- `tests/integration/common/runner_harness.rs`: `start_runner(cfg_path) -> RunnerHandle` that spawns the binary or — preferred — calls `runner::serve` in a child task with a fresh tokio runtime, returning a handle that exposes `shutdown()` + `wait_for_response(stem, timeout)`.
- `tests/integration/common/fixtures.rs`: TempDir-based config builder, intent file writer, response file reader.

Cleanup: every test uses `tempfile::TempDir`, which auto-deletes on drop. Per the user's testing-review rule, an explicit `Drop` impl on the harness ensures cleanup even when `panic!` aborts the test.

### Step 15: Validate Against Spec

**Expertise**: fresh-context sub-agent.

Launch `lore-development:plan-reviewer` with this plan and `.lore/work/specs/commission-runner-service.md`. The orchestration plan is the most cross-cutting; the reviewer should specifically verify:
- The Step 6 dispatch flow ordering (state.complete before finalize.rename, with the OperatorClear race).
- The Step 7 startup ordering matches REQ-RESPONSE-21a.
- The Step 10 hot-reload application matches REQ-CONFIG-21 + REQ-CONFIG-22a.

After implementation, dispatch:
- `pr-review-toolkit:silent-failure-hunter` against `src/runner/dispatch.rs` and `src/runner/recovery.rs` (multi-stage flows with many error branches).
- `pr-review-toolkit:type-design-analyzer` against `WorkerHandle`, `DirEvent`, `RunWithGraceOutcome` (the key state-transition types).
- `pr-review-toolkit:pr-test-analyzer` against the integration tests in Step 14 (these are the spec's success-criteria tests; if they're brittle, the spec is unverified).

## Delegation Guide

- Step 6 (dispatch ordering): correctness-critical. Use `lore-development:design-reviewer` if the ordering between state transitions and filesystem ops produces non-obvious cases beyond what's outlined here. Reviewer cross-references the response-format spec and state-db spec.
- Step 7 (startup orchestration): the parallel sweeps need to be controlled — `tokio::join_all` with bounded concurrency to avoid hammering the state DB lock. The plan defaults to "all dirs in parallel"; if profiling shows the state DB mutex becomes a bottleneck, tune.
- Step 10 (hot-reload): this is where `tokio::select!` correctness matters; a missed branch leaks events.
- Step 14 (integration tests): the `crash_recovery.rs` test simulates a crash by dropping a tokio runtime mid-flight. This is an approximation of SIGKILL; the spec's recovery semantics survive both. If reviewers want a fully external-process test, gate it behind a feature flag and run the binary as a child process.
- Step 15: `lore-development:plan-reviewer`, `pr-review-toolkit:silent-failure-hunter`, `pr-review-toolkit:type-design-analyzer`, `pr-review-toolkit:pr-test-analyzer`.

## Open Questions

- Periodic scan cadence: defaulted to 30 s. Operators with large dirs might want longer; with shallow latency budgets, shorter. v1 ships fixed; revisit when operability feedback arrives.
- `serve` subcommand vs no-subcommand-default: defaulted to explicit `commission-runner serve`. Symmetric with `state` and `db` subcommands. If operator UX prefers `commission-runner --config foo.toml` to "just run", we can wire `Serve` as `#[command(default)]` later.
- The `crash_recovery` integration test drops the tokio runtime mid-flight; this approximates a crash but doesn't test platform-specific signal-handling. Once the binary is built, an out-of-process variant of the test (spawn child, SIGKILL) becomes feasible. v1 keeps the in-process simulation; out-of-process is a follow-up.
- When the watcher's underlying notify backend reports a non-recoverable error (e.g., inotify watch limit exceeded mid-run), should the runner exit or attempt to fall back to scan-only? v1 exits with a clear error. Revisit if operators report this case.
