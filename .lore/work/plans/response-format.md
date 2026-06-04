---
title: "Implementation plan: response file format"
date: 2026-05-08
status: approved
tags: [plan, response, sidecar, jsonl, frontmatter, atomic-write, recovery]
modules: [commission-runner]
related: [.lore/work/specs/response-format.md, .lore/work/plans/foundation-and-backend-trait.md, .lore/work/plans/state-db-choice.md, .lore/work/audits/response-format.md]
---

# Plan: Response File Format

This is plan 3 of 6. It implements the response-format spec: live sidecar JSONL during runs, atomic finalization to the canonical `<stem>.response.md`, malformed-intent synthesis, crash-recovery materialization, and the runner-emitted-content redaction surface. It depends on plan 1 (turn types, sink, `RunSummary`/`BackendError`) and plan 2 (state manager calls during recovery).

## Spec Reference

**Spec**: `.lore/work/specs/response-format.md`

Requirements addressed:

- REQ-RESPONSE-1 (sidecar `<stem>.response.partial.jsonl`, final `<stem>.response.md`) → Steps 4, 8
- REQ-RESPONSE-2 (sidecar deleted after finalize) → Step 8
- REQ-RESPONSE-3 (pre-existing collision: state→failed, file preserved, no new response) → Step 9
- REQ-RESPONSE-3a (operator-driven retry overwrites atomically) → Step 8 (finalize is unconditional rename; retry path differs only by lack of collision check)
- REQ-RESPONSE-4 (UTF-8 markdown + YAML frontmatter delimited by `---`) → Steps 5, 7
- REQ-RESPONSE-5 (body sections: `## Summary` then `## Turn Log` with `jsonl` fenced block) → Step 7
- REQ-RESPONSE-6 (required frontmatter fields) → Step 5
- REQ-RESPONSE-7 (conditional frontmatter fields with absent-vs-zero distinction) → Step 5
- REQ-RESPONSE-8 (no `${ENV}` interpolated values in frontmatter or Summary) → Step 11
- REQ-RESPONSE-9 (turn JSONL on-disk shapes) → Step 3
- REQ-RESPONSE-10 (`seq` from sink, `ts` from backend) → Step 3 (seq + ts already attached by plan 1's sink)
- REQ-RESPONSE-11 (UTF-8 JSON, single `\n` terminators, no embedded newlines, no empty lines) → Steps 3, 4
- REQ-RESPONSE-12 (SHA-256 lowercase hex over raw bytes) → Step 2
- REQ-RESPONSE-13 (Summary section: status line, duration, last assistant text or error_message) → Step 6
- REQ-RESPONSE-14 (Summary is courtesy; canonical = frontmatter + turn log) → Step 6 (documented; tests assert)
- REQ-RESPONSE-15 (sidecar shape: pure JSONL, no header) → Step 4
- REQ-RESPONSE-16 (flush + fsync after each turn; torn final line tolerated by recovery) → Steps 4, 10
- REQ-RESPONSE-17 (sidecar carries no metadata, correlation by stem) → Step 4
- REQ-RESPONSE-18 (run start: create sidecar, transition state to in_progress, then begin) → Step 4 (sidecar create); state transition is plan 5
- REQ-RESPONSE-19 (finalize: close sidecar, compose, temp+rename, delete sidecar) → Step 8
- REQ-RESPONSE-19a (transient sidecar+response coexistence is permitted, not error) → Step 8 (test asserts)
- REQ-RESPONSE-20 (malformed: skip steps 1-2, synthesize empty turn log, finalize) → Step 9
- REQ-RESPONSE-21 (crash mid-run recovery: read orphan sidecar, materialize failure response, delete sidecar; omit `duration_ms`) → Step 10
- REQ-RESPONSE-21a (recovery before workers; serial across (load, open DB, recovery sweep, stale pass, start workers)) → noted; ordering enforced by plan 5
- REQ-RESPONSE-22 (crash during finalize: existing response with matching hash + stale sidecar → delete sidecar, response is canonical) → Step 10
- REQ-RESPONSE-22a (stale terminal pass: warn-only on hash mismatch; skip absent files; never modify) → Step 12
- REQ-RESPONSE-23 (`format_version` evolution rules) → Steps 5, 7 (constant + serde tag)
- REQ-RESPONSE-24 (closed turn-kind set tied to `format_version: 1`) → Step 3 (matches plan 1 step 4)

Dependencies on other plans (this plan does NOT own these):

- Frontmatter `${ENV}` redaction at the source: plan 4 marks fields whose values came from interpolation. This plan accepts a "redacted view" of the resolved config and never sees the raw value.
- State-manager calls during recovery: this plan provides recovery primitives; plan 5 invokes them at startup in the right order (REQ-RESPONSE-21a).
- Backend-emitted turn redaction is the backend's responsibility (plan 6 for the Claude SDK backend); this plan does not redact within turn content per REQ-RESPONSE-8 scope.

## Codebase Context

After plans 1-2, `src/backend/` and `src/state/` exist. This plan introduces `src/response/`:

```
src/response/
├── mod.rs           # public ResponseWriter facade and recovery entry point
├── frontmatter.rs   # YAML frontmatter type + serde
├── sidecar.rs       # sidecar JSONL writer + reader (truncated-line tolerant)
├── render.rs        # composes the final markdown body (frontmatter + Summary + Turn Log)
├── recovery.rs      # crash-mid-run, finalize-mid-rename, stale-terminal pass
└── redact.rs        # asserts no interpolated values reach runner-emitted output
```

`src/error.rs` gets `Error::Response(ResponseError)`.

## Implementation Steps

### Step 1: Module skeleton and dependencies

**Files**: `Cargo.toml`, `src/response/mod.rs`

**Addresses**: setup.

Add `serde_yaml` (frontmatter), `sha2` (REQ-RESPONSE-12 hashing).

`mod.rs` declares `pub mod frontmatter; pub mod sidecar; pub mod render; pub mod recovery; pub mod redact;` and re-exports the public facades introduced below.

### Step 2: Hashing primitive

**Files**: `src/response/mod.rs` (or a tiny `hash.rs`)

**Addresses**: REQ-RESPONSE-12, REQ-STATE-7 (state DB stores the same hash).

`pub fn intent_content_hash(bytes: &[u8]) -> String` — SHA-256, lowercase hex. The hash covers raw file bytes (frontmatter + body), not just the body. A unit test fixture compares against a known SHA-256 value to lock the encoding.

### Step 3: Turn JSONL on-disk shape

**Files**: `src/response/sidecar.rs`

**Addresses**: REQ-RESPONSE-9, REQ-RESPONSE-10, REQ-RESPONSE-11, REQ-RESPONSE-24.

Define `pub struct TurnRecord` matching the on-disk JSONL shape. Use `#[serde(tag = "kind", rename_all = "snake_case")]` so the discriminator matches REQ-RESPONSE-9:

```rust
#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TurnRecord {
    Message { seq: u64, ts: DateTime<Utc>, role: MessageRole, text: String },
    ToolCall { seq: u64, ts: DateTime<Utc>, id: String, name: String, arguments: serde_json::Value },
    ToolResult { seq: u64, ts: DateTime<Utc>, call_id: String, result: serde_json::Value, is_error: bool },
}
```

`MessageRole` derives `Serialize`/`Deserialize` with `#[serde(rename_all = "lowercase")]` to produce `"assistant" | "user" | "system"` (matches REQ-RESPONSE-9).

Conversion: `impl From<StampedTurn> for TurnRecord` uses the seq + ts from the sink and the `Turn` payload from plan 1.

Serialization rule: `serde_json::to_string` on a `TurnRecord` produces a single line with no embedded `\n` (string-literal newlines are `\\n` in JSON). The writer (Step 4) appends `\n` itself.

### Step 4: Sidecar writer

**Files**: `src/response/sidecar.rs`

**Addresses**: REQ-RESPONSE-1 (live sidecar path), REQ-RESPONSE-15, REQ-RESPONSE-16, REQ-RESPONSE-17, REQ-RESPONSE-18 (sidecar create at run start).

```rust
pub struct SidecarWriter { file: File, path: PathBuf }

impl SidecarWriter {
    pub fn create(response_dir: &Path, intent_stem: &str) -> Result<Self, ResponseError>;
    pub fn append(&mut self, record: &TurnRecord) -> Result<(), ResponseError>;
    pub fn close(self) -> Result<(), ResponseError>;
    pub fn delete(path: &Path) -> Result<(), ResponseError>;
}
```

`create`:
- Resolves `<response_dir>/<intent_stem>.response.partial.jsonl`.
- Opens with `OpenOptions::new().create(true).truncate(true).write(true)`. This is the explicit overwrite-of-prior-aborted-sidecar called for in REQ-RESPONSE-18.
- Returns the writer.

`append`:
- Serializes the `TurnRecord` to a single-line JSON string with `serde_json::to_string`.
- Concatenates with `'\n'`.
- Calls `file.write_all(...)` followed by `file.flush()` and `file.sync_data()` (`sync_data` is `fdatasync` on Linux; equivalent on macOS/Windows). On Windows `FlushFileBuffers` is the closest equivalent — `sync_data()` already maps to it.
- Returns success only after sync. REQ-RESPONSE-16: "supported platforms fsync"; sync-data is the more efficient choice (skips metadata flushes) and is acceptable here because the file's metadata is set at create time.

`close` flushes and drops the handle. `delete` is a static helper `std::fs::remove_file`.

These I/O ops run in plan 5's worker tasks; this plan keeps the API synchronous (rusqlite is sync, fs is sync; we don't need async for tens-of-microseconds writes). Plan 5 may wrap in `spawn_blocking` if profiling shows worker tasks blocking the runtime.

### Step 5: Frontmatter type and serialization

**Files**: `src/response/frontmatter.rs`

**Addresses**: REQ-RESPONSE-4, REQ-RESPONSE-6, REQ-RESPONSE-7, REQ-RESPONSE-23.

```rust
#[derive(Serialize, Deserialize)]
pub struct ResponseFrontmatter {
    pub format_version: u32,                       // REQ-RESPONSE-23: current 1
    pub intent_id: u64,
    pub dir_name: String,
    pub filename: String,
    pub intent_path: String,
    pub intent_content_hash: String,
    pub backend: String,
    pub started_at: DateTime<Utc>,
    pub ended_at: DateTime<Utc>,
    pub status: ResponseStatus,                    // succeeded | failed | malformed
    pub turn_count: u64,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<BackendErrorCode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token_usage: Option<TokenUsage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_assistant_text: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ResponseStatus { Succeeded, Failed, Malformed }
```

`#[serde(skip_serializing_if = "Option::is_none")]` is what produces the absent-vs-present distinction critical to REQ-RESPONSE-7 (`token_usage` absent vs zero). A test fixture asserts that `token_usage: None` produces no `token_usage` key in the YAML output, whereas `Some(TokenUsage{0,0,0})` produces `token_usage: { input: 0, output: 0, total: 0 }`.

A constructor `ResponseFrontmatter::for_success(...)`, `::for_failure(...)`, `::for_malformed(...)`, `::for_recovery(...)` enforces the per-status field combinations from REQ-RESPONSE-7. Each constructor takes only the fields valid for its status; this prevents a code path from accidentally producing an inconsistent frontmatter (e.g., `malformed` with a `token_usage`).

The recovery constructor (`::for_recovery`) deliberately omits `duration_ms` per REQ-RESPONSE-21.

### Step 6: Summary renderer

**Files**: `src/response/render.rs`

**Addresses**: REQ-RESPONSE-13, REQ-RESPONSE-14.

`pub fn render_summary(fm: &ResponseFrontmatter) -> String` produces the markdown body of `## Summary`:

- Status line:
  - `succeeded`: "Status: succeeded"
  - `failed`: "Status: failed: <error_code>" using the lowercase code (`auth`, `transport`, etc.)
  - `malformed`: "Status: malformed"
- Duration line: only when `fm.duration_ms.is_some()`, formatted as `Duration: 1.234s` (millis with three-decimal seconds when > 1s, raw `123ms` otherwise).
- On `succeeded`:
  - If `fm.last_assistant_text.is_some()`: render as a markdown blockquote (lines prefixed `> `).
  - Otherwise: literal `No assistant message produced.`.
- On `failed` / `malformed`: render `fm.error_message` as plain paragraph.

A unit test asserts the renderer's output for each (status, presence-of-fields) tuple matches a checked-in fixture string. Stability matters — operators may grep this.

### Step 7: Final response composer

**Files**: `src/response/render.rs`

**Addresses**: REQ-RESPONSE-4, REQ-RESPONSE-5.

```rust
pub fn compose_response_markdown(
    fm: &ResponseFrontmatter,
    turns: &[TurnRecord],
) -> Result<String, ResponseError>;
```

Layout:

```
---
<serde_yaml::to_string(fm)>
---

## Summary

<render_summary(fm)>

## Turn Log

```jsonl
<line per TurnRecord, "" if empty>
```
```

The last fenced block uses three backticks; producing the raw markdown requires careful escaping in the format-string scaffolding (use a constant template + `format!`, not `format!` with backticks inline).

Empty turn log: when `turns.is_empty()`, the section header and fenced block are still present (REQ-RESPONSE-5: "the block is empty between the fences").

A round-trip test parses the output back: extract YAML between leading `---` lines, parse as `ResponseFrontmatter`; extract content between `\`\`\`jsonl` and `\`\`\``, parse line-by-line as `TurnRecord`; assert the parsed values equal the input. This locks REQ-RESPONSE-14 ("regenerable from frontmatter + turn log alone").

### Step 8: Atomic finalize

**Files**: `src/response/mod.rs` (the `ResponseWriter` facade)

**Addresses**: REQ-RESPONSE-1 (final path), REQ-RESPONSE-2 (sidecar deleted), REQ-RESPONSE-19, REQ-RESPONSE-19a, REQ-RESPONSE-3a (overwrite on retry).

```rust
pub struct ResponseWriter { response_dir: PathBuf }

impl ResponseWriter {
    pub fn new(response_dir: &Path) -> Self;

    /// Finalize from a live sidecar. Used by the worker on backend success or backend-reported failure.
    pub fn finalize(
        &self,
        intent_stem: &str,
        sidecar_path: &Path,
        fm: ResponseFrontmatter,
    ) -> Result<(), ResponseError>;
}
```

`finalize` performs REQ-RESPONSE-19 steps:
1. (Caller has already closed the sidecar via `SidecarWriter::close`.)
2. Read the sidecar contents into memory: `let mut buf = String::new(); File::open(sidecar_path)?.read_to_string(&mut buf)?;`. Parse line-by-line into `Vec<TurnRecord>`. A torn final line (the last segment between `\n` boundaries that fails JSON parse) is tolerated only on the recovery path (Step 10); on the live finalize path a malformed line is a `ResponseError::SidecarCorrupt`. Live finalize is reached only after a clean run, so a torn line indicates writer-side bug.
3. Adjust `fm.turn_count` to match `turns.len()` (defensive: caller may have set it).
4. Compose markdown with `compose_response_markdown` (Step 7).
5. Write to `<response_dir>/<intent_stem>.response.md.tmp` with `OpenOptions::new().create(true).truncate(true).write(true)`. After all bytes are written, explicitly: `file.flush()?; file.sync_all()?; drop(file);` — `sync_all` (full fsync including metadata) is required here, not `sync_data`, because the file was just created and its metadata (size, allocation) must be durable before rename.
6. `std::fs::rename(tmp, final_path)` — atomic within the same filesystem (REQ-RESPONSE-19 step 5; constraint: response dir on same mount as temp).
7. `std::fs::remove_file(sidecar_path)` — REQ-RESPONSE-19 step 6.

Steps 6 and 7 are not a single transaction; the brief window between them is the "permitted transient state" of REQ-RESPONSE-19a. Recovery (Step 10) detects this case.

REQ-RESPONSE-3a (operator retry overwrites): the rename in step 6 is unconditional; an existing file is replaced. The collision check (Step 9) is gated on the state-DB record's status, not on file presence.

### Step 9: Pre-existing collision detection (REQ-RESPONSE-3) and malformed synthesis (REQ-RESPONSE-20)

**Files**: `src/response/mod.rs`

**Addresses**: REQ-RESPONSE-3, REQ-RESPONSE-20.

```rust
impl ResponseWriter {
    /// Returns Ok(()) if no collision; returns Err(ResponseError::PreExistingResponse(path)) if
    /// `<stem>.response.md` exists AND the prior response was for the same content_hash. Plan 5
    /// supplies `prior_content_hash` from the state row (None on first dispatch, Some on retry);
    /// when both `prior_content_hash` and the existing response file's frontmatter `intent_content_hash`
    /// equal `current_content_hash`, this is a true collision per REQ-RESPONSE-3. When they differ,
    /// the operator has edited the intent and wants a fresh run (REQ-RESPONSE-3a) — return Ok(()).
    pub fn check_collision(
        &self,
        intent_stem: &str,
        current_content_hash: &str,
        prior_content_hash: Option<&str>,
    ) -> Result<(), ResponseError>;

    /// Produces a final response with status=malformed. No sidecar involved (REQ-RESPONSE-20).
    pub fn finalize_malformed(
        &self,
        intent_stem: &str,
        fm: ResponseFrontmatter,
    ) -> Result<(), ResponseError>;
}
```

`check_collision` reads the existing response's frontmatter (plan 3 step 10's minimal frontmatter parser) when the file is present. Plan 5's worker, on `PreExistingResponse`, transitions the state DB record to `failed` with `error_code: internal` and a message naming the colliding path. Per REQ-RESPONSE-3, no new response file is written for this verdict — the existing file is preserved.

`finalize_malformed` skips sidecar reads (no sidecar exists for malformed intents) and composes a response with empty turn log.

### Step 9a: No-sidecar failure helper

**Files**: `src/response/mod.rs`

**Addresses**: REQ-RUNNER-18 (failure response also written for `failed` outcomes), REQ-RESPONSE-21 (recovery materialization when no sidecar exists).

```rust
impl ResponseWriter {
    /// Composes a final response with empty turn log + failure Summary, written via the
    /// same temp+rename atomic path as finalize. No sidecar lookup; no sidecar delete.
    /// Used by:
    ///   - Plan 5 dispatch when the intent file vanished between observe and dispatch.
    ///   - Plan 5 dispatch when sidecar creation failed.
    ///   - Plan 5 startup recovery when `recover_orphan` returns `NoEvidence`.
    ///   - Plan 5 startup pending sweep when an intent file went missing.
    /// The caller constructs `fm` via `ResponseFrontmatter::for_failure` or `for_recovery`
    /// per the calling context.
    pub fn finalize_no_sidecar(
        &self,
        intent_stem: &str,
        fm: ResponseFrontmatter,
    ) -> Result<(), ResponseError>;
}
```

Implementation: identical to `finalize` (Step 8) except no sidecar read (no `Vec<TurnRecord>` to embed; pass an empty slice to `compose_response_markdown`) and no `remove_file` step. The temp+rename atomicity guarantee is unchanged.

A unit test asserts: invoking `finalize_no_sidecar` produces a response file with empty turn log block, the supplied frontmatter, and no `.partial.jsonl` left behind. This locks the contract that plans 5 and 3 both depend on.

### Step 10: Recovery materialization

**Files**: `src/response/recovery.rs`

**Addresses**: REQ-RESPONSE-21, REQ-RESPONSE-22.

```rust
/// Recovers ONE intent record left in `in_progress` from a prior crash.
/// Plan 5 calls this once per intent_id returned by StateManager::sweep_in_progress_to_failed.
pub fn recover_orphan(
    response_dir: &Path,
    intent_stem: &str,
    fm_template: ResponseFrontmatter,    // built by plan 5 from intents+state row
) -> Result<RecoveryOutcome, ResponseError>;

pub enum RecoveryOutcome {
    MaterializedFromSidecar { turn_count: u64 },
    FinalizeRaceResolved,                 // REQ-RESPONSE-22: response existed with matching hash
    NoEvidence,                            // sidecar absent and no response — the run never wrote
}
```

Logic:

0. **Stranded `.tmp` cleanup.** Before the canonical-file check, look for `<stem>.response.md.tmp`. If present, this means a prior finalize crashed AFTER opening the temp file but BEFORE the rename (Step 8 sub-step 5). The temp file's content is unreliable (may be truncated; may have been mid-write). Delete it unconditionally and continue. The recovery flow then proceeds to materialize from the sidecar, which carries the authoritative turn record. Document this as a permitted transient state: the canonical artifact is `<stem>.response.md`; everything else is advisory.
1. Look for `<stem>.response.md`:
   - If present, read just the leading frontmatter block (a tiny parser: read until the second `---` line, parse as YAML). Compare its `intent_content_hash` to `fm_template.intent_content_hash`.
     - Match: response is canonical. Delete any orphan `<stem>.response.partial.jsonl`. Return `FinalizeRaceResolved` (REQ-RESPONSE-22).
     - Mismatch: an old response from a different version of the intent. Treat as if no response exists (fall through to step 2).
2. Look for `<stem>.response.partial.jsonl`:
   - If absent: return `NoEvidence`. The state row is already transitioned to `failed`; plan 5 still needs a failure response file per REQ-RUNNER-18, so it invokes `ResponseWriter::finalize_no_sidecar` (defined in Step 9a) with `fm` built via `ResponseFrontmatter::for_recovery` (status failed, error_code internal, message "service did not complete this run", `duration_ms` absent, empty turn log). The recovery primitive returns `NoEvidence` to signal plan 5 to make this call; plan 5 owns the orchestration, plan 3 owns the writer.
   - If present: read the file. Parse JSONL line-by-line. A trailing line that fails to parse is dropped (the torn-write at crash time, REQ-RESPONSE-16). Build `fm` with status failed, error_code internal, message "service did not complete this run", `duration_ms` ABSENT (REQ-RESPONSE-21), `turn_count` = number of cleanly parsed records. Compose markdown, atomic temp+rename, delete sidecar. Return `MaterializedFromSidecar { turn_count }`.

REQ-RESPONSE-19a-style transient state during recovery itself: if the recovery process is itself interrupted between rename and sidecar delete, the next startup's recovery sees an existing response with a matching hash and a stale sidecar — same case as REQ-RESPONSE-22. Idempotent.

### Step 11: Runner-emitted-content redaction

**Files**: `src/response/redact.rs`

**Addresses**: REQ-RESPONSE-8, supports REQ-CONFIG-19.

Plan 4 produces a `ResolvedConfigView` that exposes a `is_value_redacted(field_path: &str) -> bool` query: a field whose value came from `${ENV}` interpolation returns `true`. This plan provides:

```rust
/// Asserts that no field of the supplied frontmatter carries an interpolated value.
/// Panics in debug builds; in release builds replaces the offending field with the redaction marker.
/// Plan 4 supplies the predicate.
pub fn enforce_no_interpolated_values<F>(fm: &mut ResponseFrontmatter, is_redacted: F)
where
    F: Fn(&str) -> bool;
```

The frontmatter type's fields are mostly identifiers (intent_id, dir_name, hashes, status); the only fields that can plausibly carry user-controlled strings are `error_message` and `last_assistant_text`. `error_message` originates from a `BackendError`, which originates from a backend; the Claude SDK backend (plan 6) does its own redaction (REQ-CLAUDE-16), so by REQ-RESPONSE-8's scope ("runner-emitted content only"), this enforcement targets the frontmatter and Summary builder, NOT turn content.

Summary section redaction (REQ-RESPONSE-8 covers Summary too) is satisfied transitively: the Summary renderer (Step 6) consumes ONLY frontmatter fields. If the frontmatter is post-redaction (the enforcer mutates it before the renderer runs), the Summary inherits the redacted values. The plan 5 worker MUST call `enforce_no_interpolated_values` on the frontmatter BEFORE invoking `compose_response_markdown` (Step 7), and the Step 13 round-trip test asserts that a redacted-frontmatter input produces a redacted Summary in the output.

Plan 5 plumbs the predicate from the resolved config into the worker's response-writer call site.

### Step 12: Stale terminal pass primitive

**Files**: `src/response/recovery.rs`

**Addresses**: REQ-RESPONSE-22a.

```rust
pub fn check_stale_terminal(
    intent_path: &Path,
    stored_hash: &str,
) -> Result<StaleCheckOutcome, ResponseError>;

pub enum StaleCheckOutcome {
    InSync,                        // file present, hash matches
    StaleEdit { current_hash: String },  // file present, hash differs — caller logs warn
    Absent,                        // file gone or unreadable — caller skips silently
}
```

This primitive is called by plan 5 once per terminal state-DB record at startup, after the recovery sweep (REQ-RESPONSE-22a, REQ-RESPONSE-21a step ordering). Plan 5 holds the per-dir mapping from `dir_name` to `dir_path` and calls into plan 2's `terminal_in_dir` to enumerate.

REQ-RESPONSE-22a explicitly forbids modifying the state DB or the response file from this pass; this plan's primitive is read-only and returns the outcome for plan 5's logger.

### Step 13: Tests

**Files**: per-module `#[cfg(test)]` and integration tests in `tests/response/`

**Expertise**: none specific.

Cover:
- Hash format: SHA-256 lowercase hex over a known byte sequence.
- Frontmatter:
  - All required fields produce expected YAML keys.
  - Optional fields with `None` produce no key (the absent-vs-present distinction).
  - `token_usage: Some(TokenUsage{0,0,0})` → key present with zero values.
  - `token_usage: None` → key absent.
- Sidecar:
  - `append` writes one line + `\n`; the file's byte content equals `<json><newline>`.
  - Two `append`s produce two lines, no merging.
  - `delete` removes the file.
- Composer:
  - Round-trip: build fm + turns → compose → re-parse → equal.
  - Empty turn log produces section header + empty fence block.
- Atomic finalize:
  - Sidecar contents end up in the final file's turn log block.
  - Sidecar is deleted post-rename.
  - Pre-existing response is overwritten (REQ-RESPONSE-3a).
  - Watcher polling at high frequency during finalize never observes a partial `.md` (test using a thread that polls + a cooperative finalize).
- Pre-existing collision:
  - `check_collision` returns the documented error when the file exists.
  - Plan 5's caller (mocked here) sees `ResponseError::PreExistingResponse` and triggers state-DB transition (mock asserts the transition was attempted).
- Malformed:
  - `finalize_malformed` produces a response with `status: malformed`, empty turn log, error_message set.
- Recovery:
  - Sidecar with N clean lines + 1 truncated line → `MaterializedFromSidecar { turn_count: N }`; truncated line discarded.
  - Existing response with matching hash + stale sidecar → `FinalizeRaceResolved`; sidecar deleted.
  - No sidecar, no response → `NoEvidence`; caller still produces a failure response.
  - Existing response with mismatched hash → fall through to sidecar/no-evidence case.
- Redaction:
  - With a fixed predicate that flags `error_message`, the enforcer overwrites the value with the redaction marker.
- Stale-terminal:
  - File absent → `Absent`.
  - File present + hash match → `InSync`.
  - File present + hash mismatch → `StaleEdit { current_hash }`.

90% coverage on `src/response/**`.

### Step 14: Validate Against Spec

**Expertise**: fresh-context sub-agent.

Launch `lore-development:plan-reviewer` with this plan and `.lore/work/specs/response-format.md`. After implementation, dispatch `pr-review-toolkit:silent-failure-hunter` against `src/response/recovery.rs` — the recovery paths have many "if X then Y else fall-through" branches that are easy to short-circuit silently.

## Delegation Guide

- Step 8 (atomic finalize): correctness-critical. The temp+rename+delete sequence has multiple crash interleavings that the recovery step (Step 10) must compensate for. Cross-reference the two steps during review.
- Step 10 (recovery): subtle. The frontmatter pre-parse needs to tolerate any malformed frontmatter (an in-flight crash could have written ZERO bytes to the response file before crashing on a different intent; that's not a "partial response" but a separate concern not in scope here — this plan only handles `<stem>.response.md` files that exist with at least the frontmatter delimiters).
- Step 14: `lore-development:plan-reviewer` (planning), `pr-review-toolkit:silent-failure-hunter` (post-implementation), `pr-review-toolkit:type-design-analyzer` against `ResponseFrontmatter` (the constructor pattern enforces invariants the type system can't; the analyzer surfaces whether that's acceptable or whether the type should split).

## Open Questions

- `serde_yaml`'s output style: emits `field: value` with no quoting unless required. RFC 3339 timestamps survive unquoted; integer fields survive unquoted; long string fields (e.g., a multi-paragraph `error_message`) emit as block scalars. Confirm the round-trip test exercises all shapes.
- `sync_data` vs `sync_all` in the sidecar writer: we picked `sync_data` for performance. If reviewers want metadata-fsync (file-create durability across kernel-level metadata replay), bump to `sync_all` once at sidecar create only, then `sync_data` per append.
- `rename` atomicity on Windows: `std::fs::rename` returns an error on Windows when the target exists. The standard workaround (`remove_file` then `rename`) is NOT atomic. **Decision for v1: accept non-atomic finalize on Windows.** The implementer uses `std::fs::rename` and lets it fail on Windows when a target exists; the worker on Windows then falls back to `remove_file` + `rename` with an explicit log warning that documents the non-atomic window. Linux and macOS — the supported platforms — are atomic. Documented in the module header and the README. Revisit if/when Windows becomes a supported platform target.
