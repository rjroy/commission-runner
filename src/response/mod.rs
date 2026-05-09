//! Response file generation and recovery.
//!
//! Implements the response-format spec (`.lore/work/specs/response-format.md`).
//! Phase 1 lands the module skeleton, the [`ResponseError`] enum, and the
//! `intent_content_hash` primitive that downstream phases use to detect
//! pre-existing responses for matching content. Frontmatter, sidecar streaming,
//! final render, recovery, and redaction land in later phases; their submodules
//! exist as stubs so the public surface compiles end-to-end ahead of those
//! phases.

pub mod frontmatter;
pub mod recovery;
pub mod redact;
pub mod render;
pub mod sidecar;

pub use frontmatter::{FrontmatterCommon, ResponseFrontmatter, ResponseStatus, FORMAT_VERSION};
pub use recovery::{
    check_stale_terminal, recover_orphan, RecoveryOutcome, StaleCheckOutcome,
    RECOVERY_ERROR_MESSAGE,
};
pub use redact::{enforce_no_interpolated_values, REDACTION_MARKER};
pub use render::{compose_response_markdown, render_summary};
pub use sidecar::{SidecarWriter, TurnRecord};

use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};
use thiserror::Error;

/// Errors produced while writing, finalizing, or recovering a response file.
///
/// `#[non_exhaustive]` is preserved so later phases (sidecar streaming, final
/// render, redaction) can extend the enum without breaking matches at call
/// sites that already handle the documented variants. Named variants are
/// preferred over generic catch-alls for failure modes that callers may want
/// to react to specifically (e.g., [`Self::PreExistingResponse`]).
///
/// `Deserialize` is deliberately NOT derived: a `ResponseError` is authored by
/// the runner at the moment of failure and must never be reconstructed from
/// on-disk data. Round-tripping it through serde would let stale values
/// overwrite live ones, mirroring the reasoning recorded for `BackendError`.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum ResponseError {
    /// Generic I/O fallback for filesystem operations that don't merit a
    /// bespoke variant. New call sites should prefer named variants when the
    /// failure mode is meaningful to recovery.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// JSON (de)serialization failure surfaced from `serde_json`. Used by the
    /// sidecar writer (one JSON object per line) and by the final render path
    /// for embedded JSON payloads.
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    /// YAML (de)serialization failure surfaced from `serde_yaml_ng`. Used by
    /// the frontmatter writer and parser. `serde_yaml` was marked unmaintained
    /// in March 2024 and `serde_yml` was later flagged unsound + unmaintained
    /// by RUSTSEC-2025-0067/0068; `serde_yaml_ng` is the maintained fork.
    #[error("YAML error: {0}")]
    Yaml(#[from] serde_yaml_ng::Error),

    /// A specific sidecar line failed to parse during live finalize. The line
    /// number is 1-based to match operator expectations when grepping the
    /// file. The source carries the underlying serde error so the operator can
    /// distinguish a torn write from a structural mismatch.
    #[error("sidecar line {line} failed to parse: {source}")]
    SidecarCorrupt {
        /// 1-based line number within the sidecar file.
        line: usize,
        /// Underlying parse failure.
        #[source]
        source: serde_json::Error,
    },

    /// A response file already exists for an intent whose content hash matches
    /// the current submission. The runner refuses to overwrite; the operator
    /// must decide whether to delete the stale response or accept it as
    /// authoritative.
    #[error("response already exists for matching content hash: {path}")]
    PreExistingResponse {
        /// Path to the pre-existing response file.
        path: PathBuf,
    },

    /// Frontmatter present in a response file failed to parse into the
    /// expected schema. Distinct from [`Self::Yaml`]: this variant carries a
    /// human-readable message (typically "missing field X" or "field Y has
    /// wrong type") produced after a structural validation pass.
    #[error("frontmatter parse error: {0}")]
    FrontmatterParse(String),
}

/// Compute the SHA-256 content hash of an intent's raw bytes, formatted as
/// lowercase hexadecimal.
///
/// The encoding (lowercase hex, no prefix) is the on-disk contract: the value
/// is stored in the `state.content_hash` column and is compared byte-for-byte
/// when deciding whether a pre-existing response matches the current
/// submission. Changing the encoding is a breaking change.
#[must_use]
pub fn intent_content_hash(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    // Manual lowercase-hex format so the output is independent of any
    // formatter-specific behavior; `format!("{:x}", digest)` would also work
    // but takes a dependency on the `LowerHex` impl shipping with the
    // `GenericArray` from `digest`.
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write;
        // write! into String cannot fail per the std::fmt::Write impl.
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Read just the leading YAML frontmatter block from a response file and parse
/// it as a [`ResponseFrontmatter`].
///
/// Returns `Ok(None)` if the file does not exist (the caller distinguishes
/// "file is gone" from "file is malformed"). Returns
/// [`ResponseError::FrontmatterParse`] when the file is present but lacks the
/// required `---` delimiters; YAML body parse errors surface as
/// [`ResponseError::Yaml`] from the underlying serde call.
///
/// REQ-RESPONSE-22 requires a minimal frontmatter-only reader for recovery. We
/// read the whole file (response files are small) and slice between the two
/// `---` lines rather than line-streaming; the spec does not promise streaming
/// and the simpler implementation is easier to audit.
///
/// # Errors
///
/// - [`ResponseError::Io`] for any filesystem error other than `NotFound`.
/// - [`ResponseError::FrontmatterParse`] when the leading or closing `---`
///   delimiter is missing.
/// - [`ResponseError::Yaml`] when the YAML body fails to parse against the
///   [`ResponseFrontmatter`] schema.
pub fn parse_frontmatter(path: &Path) -> Result<Option<ResponseFrontmatter>, ResponseError> {
    let mut file = match File::open(path) {
        Ok(f) => f,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(ResponseError::Io(err)),
    };
    let mut buf = String::new();
    file.read_to_string(&mut buf)?;

    // Split into lines preserving content; the first non-empty token must be
    // the literal `---` delimiter (REQ-RESPONSE-4). We strip a trailing `\r`
    // per line to tolerate a CRLF-edited file without committing to it.
    let mut lines = buf.split('\n');
    let first = lines
        .next()
        .ok_or_else(|| ResponseError::FrontmatterParse("response file is empty".to_string()))?;
    if first.trim_end_matches('\r') != "---" {
        return Err(ResponseError::FrontmatterParse(
            "missing opening frontmatter delimiter".to_string(),
        ));
    }

    let mut yaml = String::new();
    let mut closed = false;
    for line in lines {
        if line.trim_end_matches('\r') == "---" {
            closed = true;
            break;
        }
        yaml.push_str(line);
        yaml.push('\n');
    }
    if !closed {
        return Err(ResponseError::FrontmatterParse(
            "missing closing frontmatter delimiter".to_string(),
        ));
    }

    let fm: ResponseFrontmatter = serde_yaml_ng::from_str(&yaml)?;
    Ok(Some(fm))
}

/// Final-stage writer that closes a sidecar into a canonical
/// `<stem>.response.md` plus performs the file-side first-processing collision
/// check (REQ-RESPONSE-3).
///
/// The writer is synchronous: rusqlite (plan 5) is sync, the filesystem
/// operations involved are sync, and threading them through async would force
/// the caller to either block-on or wrap the whole thing in
/// `spawn_blocking`. The runner orchestration phase (plan 5) is the right
/// place to decide whether each call site wraps in `spawn_blocking`.
///
/// `response_dir` is captured at construction so the call sites do not have
/// to re-thread it through every method. The directory is assumed to already
/// exist; creating it is the responsibility of higher layers (config /
/// runner setup).
pub struct ResponseWriter {
    response_dir: PathBuf,
}

impl ResponseWriter {
    /// Build a writer rooted at `response_dir`. The directory must already
    /// exist; this constructor does not create it.
    #[must_use]
    pub fn new(response_dir: &Path) -> Self {
        Self {
            response_dir: response_dir.to_path_buf(),
        }
    }

    /// Path to `<stem>.response.md` under this writer's response dir.
    fn final_path(&self, intent_stem: &str) -> PathBuf {
        final_response_path(&self.response_dir, intent_stem)
    }

    /// Run the live finalize lifecycle (REQ-RESPONSE-19) for an intent that
    /// has a sidecar on disk.
    ///
    /// Steps performed:
    /// 1. Read the sidecar at `sidecar_path` line-by-line and parse each line
    ///    as a [`TurnRecord`]. Any malformed line on this path is a hard error
    ///    ([`ResponseError::SidecarCorrupt`]); the recovery path (plan 5
    ///    Phase 5) is the place that tolerates a torn final line.
    /// 2. Defensively overwrite `fm.turn_count` with the observed count so a
    ///    caller-passed mismatch cannot reach disk.
    /// 3. Compose the response body in memory.
    /// 4. Write to `<stem>.response.md.tmp`, fsync (`sync_all` so the new
    ///    file's metadata is durable), and `rename` over `<stem>.response.md`
    ///    (atomic on Linux/macOS within one filesystem).
    /// 5. Delete the sidecar.
    ///
    /// The brief window between the rename in (4) and the sidecar delete in
    /// (5) is the permitted transient state described in REQ-RESPONSE-19a;
    /// recovery (plan 5) handles it.
    ///
    /// REQ-RESPONSE-3a: this call unconditionally overwrites a pre-existing
    /// `<stem>.response.md`. The collision gate is [`Self::check_collision`];
    /// `finalize` itself does not pre-check.
    ///
    /// # Errors
    ///
    /// - [`ResponseError::Io`] for filesystem errors.
    /// - [`ResponseError::SidecarCorrupt`] for a malformed sidecar line.
    /// - [`ResponseError::Json`] / [`ResponseError::Yaml`] from composition.
    pub fn finalize(
        &self,
        intent_stem: &str,
        sidecar_path: &Path,
        mut fm: ResponseFrontmatter,
    ) -> Result<(), ResponseError> {
        let turns = read_sidecar_turns(sidecar_path)?;
        // u64::try_from(usize) only narrows on a 128-bit usize, which does
        // not occur on supported platforms; fall back to the saturating
        // alternative so a hypothetical overflow surfaces as a wildly large
        // count rather than a panic. The on-disk schema documents
        // `turn_count` as the observed count, so this is the correct shape.
        fm.turn_count = u64::try_from(turns.len()).unwrap_or(u64::MAX);

        let body = compose_response_markdown(&fm, &turns)?;
        write_response_atomically(&self.response_dir, intent_stem, &body)?;
        std::fs::remove_file(sidecar_path)?;
        Ok(())
    }

    /// File-side first-processing collision check (REQ-RESPONSE-3).
    ///
    /// Plan 3 owns the file half of REQ-RESPONSE-3; the state-DB half (the
    /// "no terminal record on file" check) lives in plan 5 and is encoded
    /// here as `prior_content_hash`:
    ///
    /// - `None` means the state DB has no terminal record matching this
    ///   content hash (e.g. the operator cleared it, or it was never run).
    /// - `Some(hash)` means the state DB has a terminal record stamped with
    ///   that content hash.
    ///
    /// Decision matrix:
    ///
    /// | response file present? | file's hash vs current   | `prior_hash`             | result                       |
    /// |------------------------|--------------------------|--------------------------|------------------------------|
    /// | no                     | n/a                      | n/a                      | `Ok(())`                     |
    /// | yes                    | matches current          | `Some(current)`          | `Err(PreExistingResponse)`   |
    /// | yes                    | matches current          | `None` or `Some(other)`  | `Ok(())` (operator-cleared)  |
    /// | yes                    | does not match current   | any                      | `Ok(())` (REQ-RESPONSE-3a)   |
    ///
    /// A response file whose frontmatter cannot be parsed is treated as
    /// "needs replacement" and returns `Ok(())`: the caller will overwrite
    /// it on the next finalize. This is intentional: a corrupt prior
    /// response should not block forward progress, and the plan-5 recovery
    /// pass (REQ-RESPONSE-22) will have already inspected `in_progress`
    /// records before any worker dispatches.
    ///
    /// # Errors
    ///
    /// Returns [`ResponseError::PreExistingResponse`] when the gate fails.
    /// Filesystem errors other than `NotFound` propagate as
    /// [`ResponseError::Io`].
    pub fn check_collision(
        &self,
        intent_stem: &str,
        current_content_hash: &str,
        prior_content_hash: Option<&str>,
    ) -> Result<(), ResponseError> {
        let final_path = self.final_path(intent_stem);
        // Corrupt prior response (FrontmatterParse / Yaml) is folded into the
        // "no usable prior response" arm: the next finalize will overwrite.
        // See doc comment above.
        let fm = match parse_frontmatter(&final_path) {
            Ok(Some(fm)) => fm,
            Ok(None) | Err(ResponseError::FrontmatterParse(_) | ResponseError::Yaml(_)) => {
                return Ok(())
            }
            Err(err) => return Err(err),
        };

        if fm.intent_content_hash != current_content_hash {
            // Operator edited the intent; finalize will overwrite atomically.
            return Ok(());
        }

        if prior_content_hash == Some(current_content_hash) {
            return Err(ResponseError::PreExistingResponse { path: final_path });
        }

        // Hash matches but the DB has no matching terminal record: the
        // operator likely cleared the record intentionally. Allow finalize
        // to overwrite.
        Ok(())
    }

    /// Synthesize a malformed-outcome response (REQ-RESPONSE-20). No sidecar
    /// is read or deleted; the turn log block is empty.
    ///
    /// `fm.turn_count` is forced to 0 defensively: a caller that built `fm`
    /// via [`ResponseFrontmatter::for_malformed`] already passed 0, but the
    /// constructor takes the count from `FrontmatterCommon` which is shared
    /// with the success path, so a stray non-zero value is plausible.
    ///
    /// # Errors
    ///
    /// Same as [`Self::finalize`] minus the sidecar variants.
    pub fn finalize_malformed(
        &self,
        intent_stem: &str,
        fm: ResponseFrontmatter,
    ) -> Result<(), ResponseError> {
        self.finalize_empty_turn_log(intent_stem, fm)
    }

    /// Write a response with an empty turn log when there is no sidecar to
    /// drain (REQ-RUNNER-18 + REQ-RESPONSE-21 caller-driven path).
    ///
    /// Structurally identical to [`Self::finalize_malformed`]; the difference
    /// is the caller's intent. The caller has built `fm` via
    /// [`ResponseFrontmatter::for_failure`] (no-sidecar failure) or
    /// [`ResponseFrontmatter::for_recovery`] (recovered from state alone).
    /// Keeping the public surface separate documents the caller-intent
    /// distinction at the call site.
    ///
    /// # Errors
    ///
    /// Same as [`Self::finalize_malformed`].
    pub fn finalize_no_sidecar(
        &self,
        intent_stem: &str,
        fm: ResponseFrontmatter,
    ) -> Result<(), ResponseError> {
        self.finalize_empty_turn_log(intent_stem, fm)
    }

    /// Shared empty-turn-log finalize path. Writes the body atomically; does
    /// not touch any sidecar.
    fn finalize_empty_turn_log(
        &self,
        intent_stem: &str,
        mut fm: ResponseFrontmatter,
    ) -> Result<(), ResponseError> {
        fm.turn_count = 0;
        let body = compose_response_markdown(&fm, &[])?;
        write_response_atomically(&self.response_dir, intent_stem, &body)
    }
}

/// Path to `<stem>.response.md` under `response_dir`.
pub(crate) fn final_response_path(response_dir: &Path, intent_stem: &str) -> PathBuf {
    response_dir.join(format!("{intent_stem}.response.md"))
}

/// Path to `<stem>.response.md.tmp` under `response_dir`.
pub(crate) fn tmp_response_path(response_dir: &Path, intent_stem: &str) -> PathBuf {
    response_dir.join(format!("{intent_stem}.response.md.tmp"))
}

/// Path to `<stem>.response.partial.jsonl` under `response_dir`.
pub(crate) fn sidecar_path_for(response_dir: &Path, intent_stem: &str) -> PathBuf {
    response_dir.join(format!("{intent_stem}.response.partial.jsonl"))
}

/// Atomic write of `body` to `<stem>.response.md` via temp-then-rename.
///
/// `OpenOptions` is configured with `create(true).truncate(true)` so a stray
/// `<stem>.response.md.tmp` from a prior crashed finalize is overwritten
/// rather than appended to. `sync_all` (full fsync, not `sync_data`) is used
/// so the newly created file's metadata is durable before the rename
/// publishes it.
///
/// The directory containing the temp file is intentionally not fsynced: the
/// spec does not require it, and adding it changes the latency profile in
/// ways that should be a deliberate plan-5 decision rather than smuggled in
/// at this layer.
///
/// Lifted out of `impl ResponseWriter` (Phase 4) so the recovery path
/// (Phase 5) can share the same temp-write+rename logic without duplicating
/// it. Both call sites must agree on the durability shape; a single function
/// is the only way to keep them in sync.
pub(crate) fn write_response_atomically(
    response_dir: &Path,
    intent_stem: &str,
    body: &str,
) -> Result<(), ResponseError> {
    let tmp_path = tmp_response_path(response_dir, intent_stem);
    let final_path = final_response_path(response_dir, intent_stem);

    {
        let mut f = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&tmp_path)?;
        f.write_all(body.as_bytes())?;
        f.flush()?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp_path, &final_path)?;
    Ok(())
}

/// Read a sidecar JSONL file and parse each non-empty line as a
/// [`TurnRecord`].
///
/// Empty lines are skipped: the sidecar writer terminates each record with
/// `\n`, so `split('\n')` on a well-formed file produces an empty trailing
/// segment that is not an error. Any other malformed line surfaces as
/// [`ResponseError::SidecarCorrupt`] with a 1-based line number.
fn read_sidecar_turns(sidecar_path: &Path) -> Result<Vec<TurnRecord>, ResponseError> {
    let mut buf = String::new();
    File::open(sidecar_path)?.read_to_string(&mut buf)?;
    let mut turns: Vec<TurnRecord> = Vec::new();
    for (idx, line) in buf.split('\n').enumerate() {
        if line.is_empty() {
            continue;
        }
        let rec = serde_json::from_str::<TurnRecord>(line).map_err(|source| {
            ResponseError::SidecarCorrupt {
                line: idx + 1,
                source,
            }
        })?;
        turns.push(rec);
    }
    Ok(turns)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::thread;
    use std::time::Duration;

    use chrono::TimeZone;
    use chrono::Utc;
    use tempfile::TempDir;

    use super::{
        compose_response_markdown, intent_content_hash, parse_frontmatter, FrontmatterCommon,
        ResponseError, ResponseFrontmatter, ResponseStatus, ResponseWriter, SidecarWriter,
        TurnRecord, RECOVERY_ERROR_MESSAGE,
    };
    use crate::backend::{BackendErrorCode, MessageRole};

    // Known-vector test: the SHA-256 of "abc" is a fixture documented in FIPS
    // 180-4 and reproduced across every SHA-256 implementation. This locks the
    // encoding (lowercase hex, no prefix) so a change to either the algorithm
    // or the formatting fails the test.
    #[test]
    fn intent_content_hash_matches_known_vector_for_abc() {
        // Canonical SHA-256 of the bytes `abc` (FIPS 180-4 sample, also what
        // `sha256sum` emits). The plan brief listed a mistyped value; the
        // correct fixture is locked here.
        assert_eq!(
            intent_content_hash(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    fn sample_common(turn_count: u64) -> FrontmatterCommon {
        FrontmatterCommon {
            intent_id: 7,
            dir_name: "alpha".to_string(),
            filename: "intent-001.md".to_string(),
            intent_path: "/work/alpha/intent-001.md".to_string(),
            intent_content_hash: "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
                .to_string(),
            backend: "fake".to_string(),
            started_at: Utc.with_ymd_and_hms(2026, 5, 9, 12, 0, 0).unwrap(),
            ended_at: Utc.with_ymd_and_hms(2026, 5, 9, 12, 0, 1).unwrap(),
            turn_count,
        }
    }

    fn sample_message(seq: u64, text: &str) -> TurnRecord {
        TurnRecord::Message {
            seq,
            ts: Utc.with_ymd_and_hms(2026, 5, 9, 12, 0, 0).unwrap(),
            role: MessageRole::Assistant,
            text: text.to_string(),
        }
    }

    /// Read a finalized response file back into its frontmatter and the raw
    /// JSONL body of the turn log. Mirrors the structural assertions in
    /// `render::tests::compose_with_turns_round_trips_frontmatter_and_records`
    /// but localized so the writer tests can use it without reaching into the
    /// render module.
    fn read_back(path: &std::path::Path) -> (ResponseFrontmatter, Vec<TurnRecord>) {
        let text = std::fs::read_to_string(path).expect("read response");
        let after_open = text.strip_prefix("---\n").expect("opening fence");
        let close_idx = after_open.find("\n---\n").expect("closing fence");
        let yaml = &after_open[..=close_idx];
        let fm: ResponseFrontmatter = serde_yaml_ng::from_str(yaml).expect("parse yaml");

        let rest = &after_open[close_idx + "\n---\n".len()..];
        let fence_idx = rest.find("```jsonl\n").expect("turn log fence");
        let body = &rest[fence_idx + "```jsonl\n".len()..];
        let close_fence_idx = body.find("```\n").expect("closing fence");
        let jsonl = &body[..close_fence_idx];
        let turns: Vec<TurnRecord> = jsonl
            .lines()
            .map(|line| serde_json::from_str(line).expect("parse turn"))
            .collect();
        (fm, turns)
    }

    #[test]
    fn finalize_writes_response_drains_sidecar_and_locks_turn_count() {
        let dir = TempDir::new().unwrap();
        let stem = "intent-001";

        let mut sidecar = SidecarWriter::create(dir.path(), stem).unwrap();
        let r1 = sample_message(1, "first");
        let r2 = sample_message(2, "second");
        sidecar.append(&r1).unwrap();
        sidecar.append(&r2).unwrap();
        let sidecar_path = sidecar.path().to_path_buf();
        sidecar.close().unwrap();

        // Pass turn_count: 0 to confirm finalize defensively overwrites it.
        let fm = ResponseFrontmatter::for_success(
            sample_common(0),
            42,
            None,
            Some("second".to_string()),
        );

        let writer = ResponseWriter::new(dir.path());
        writer.finalize(stem, &sidecar_path, fm).unwrap();

        let final_path = dir.path().join("intent-001.response.md");
        assert!(final_path.exists(), "final response must exist");
        assert!(!sidecar_path.exists(), "sidecar must be gone");

        let (fm_back, turns) = read_back(&final_path);
        assert_eq!(fm_back.turn_count, 2);
        assert_eq!(turns, vec![r1, r2]);
    }

    #[test]
    fn finalize_overwrites_prior_response_per_req_response_3a() {
        let dir = TempDir::new().unwrap();
        let stem = "intent-002";
        let final_path = dir.path().join(format!("{stem}.response.md"));

        // Pre-write a stale response file with garbage content.
        std::fs::write(&final_path, b"stale content from a prior run\n").unwrap();

        let mut sidecar = SidecarWriter::create(dir.path(), stem).unwrap();
        sidecar.append(&sample_message(1, "fresh")).unwrap();
        let sidecar_path = sidecar.path().to_path_buf();
        sidecar.close().unwrap();

        let fm =
            ResponseFrontmatter::for_success(sample_common(1), 10, None, Some("fresh".to_string()));
        ResponseWriter::new(dir.path())
            .finalize(stem, &sidecar_path, fm)
            .unwrap();

        let body = std::fs::read_to_string(&final_path).unwrap();
        assert!(
            body.starts_with("---\n"),
            "stale content must be replaced; got: {body}"
        );
        assert!(
            body.contains("fresh"),
            "new body must include the fresh assistant text; got: {body}"
        );
    }

    #[test]
    fn finalize_rejects_malformed_sidecar_line_with_one_based_index() {
        let dir = TempDir::new().unwrap();
        let stem = "intent-003";
        let sidecar_path = dir.path().join(format!("{stem}.response.partial.jsonl"));

        // Line 1: valid. Line 2: not JSON. Trailing newline produces empty
        // tail which the parser skips.
        let valid = serde_json::to_string(&sample_message(1, "ok")).unwrap();
        let body = format!("{valid}\nnot json\n");
        std::fs::write(&sidecar_path, body).unwrap();

        let fm = ResponseFrontmatter::for_success(sample_common(0), 10, None, None);
        let err = ResponseWriter::new(dir.path())
            .finalize(stem, &sidecar_path, fm)
            .expect_err("malformed sidecar line must surface");
        match err {
            ResponseError::SidecarCorrupt { line, .. } => assert_eq!(line, 2),
            other => panic!("expected SidecarCorrupt, got {other:?}"),
        }
    }

    #[test]
    fn check_collision_returns_ok_when_response_file_absent() {
        let dir = TempDir::new().unwrap();
        let writer = ResponseWriter::new(dir.path());
        writer
            .check_collision("intent-100", "abc", Some("abc"))
            .expect("absent file is not a collision");
    }

    #[test]
    fn check_collision_errors_when_hash_matches_and_prior_matches() {
        let dir = TempDir::new().unwrap();
        let stem = "intent-101";
        let hash = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

        let fm =
            ResponseFrontmatter::for_success(sample_common(0), 10, None, Some("hello".to_string()));
        let body = compose_response_markdown(&fm, &[]).unwrap();
        let final_path = dir.path().join(format!("{stem}.response.md"));
        std::fs::write(&final_path, body).unwrap();

        let writer = ResponseWriter::new(dir.path());
        let err = writer
            .check_collision(stem, hash, Some(hash))
            .expect_err("matching hash + matching prior must trigger collision");
        match err {
            ResponseError::PreExistingResponse { path } => assert_eq!(path, final_path),
            other => panic!("expected PreExistingResponse, got {other:?}"),
        }
    }

    #[test]
    fn check_collision_returns_ok_when_hash_matches_but_prior_is_none() {
        let dir = TempDir::new().unwrap();
        let stem = "intent-102";
        let hash = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

        let fm = ResponseFrontmatter::for_success(sample_common(0), 10, None, None);
        let body = compose_response_markdown(&fm, &[]).unwrap();
        std::fs::write(dir.path().join(format!("{stem}.response.md")), body).unwrap();

        ResponseWriter::new(dir.path())
            .check_collision(stem, hash, None)
            .expect("operator-cleared case must allow overwrite");
    }

    #[test]
    fn check_collision_returns_ok_when_intent_hash_differs() {
        let dir = TempDir::new().unwrap();
        let stem = "intent-103";

        // Pre-write a response whose frontmatter records the sample-common
        // hash; the caller checks against a DIFFERENT current hash.
        let fm = ResponseFrontmatter::for_success(sample_common(0), 10, None, None);
        let body = compose_response_markdown(&fm, &[]).unwrap();
        std::fs::write(dir.path().join(format!("{stem}.response.md")), body).unwrap();

        ResponseWriter::new(dir.path())
            .check_collision(stem, "deadbeef", Some("deadbeef"))
            .expect("hash mismatch is REQ-RESPONSE-3a (operator edited the intent)");
    }

    #[test]
    fn finalize_malformed_emits_empty_turn_log_and_does_not_touch_sidecar() {
        let dir = TempDir::new().unwrap();
        let stem = "intent-200";
        let fm = ResponseFrontmatter::for_malformed(sample_common(0), "boom".to_string());
        ResponseWriter::new(dir.path())
            .finalize_malformed(stem, fm)
            .unwrap();

        let final_path = dir.path().join(format!("{stem}.response.md"));
        let body = std::fs::read_to_string(&final_path).unwrap();
        assert!(
            body.contains("```jsonl\n```\n"),
            "expected empty turn log block; got:\n{body}"
        );

        // No sidecar must exist as a side effect.
        let sidecar = dir.path().join(format!("{stem}.response.partial.jsonl"));
        assert!(
            !sidecar.exists(),
            "finalize_malformed must not create a sidecar"
        );

        let (fm_back, turns) = read_back(&final_path);
        assert_eq!(fm_back.status, ResponseStatus::Malformed);
        assert_eq!(fm_back.turn_count, 0);
        assert!(turns.is_empty());
    }

    #[test]
    fn finalize_no_sidecar_for_recovery_omits_duration_ms_key() {
        let dir = TempDir::new().unwrap();
        let stem = "intent-201";
        let fm = ResponseFrontmatter::for_recovery(
            sample_common(5),
            BackendErrorCode::Internal,
            RECOVERY_ERROR_MESSAGE.to_string(),
        );
        ResponseWriter::new(dir.path())
            .finalize_no_sidecar(stem, fm)
            .unwrap();

        let final_path = dir.path().join(format!("{stem}.response.md"));
        let body = std::fs::read_to_string(&final_path).unwrap();
        assert!(
            !body.contains("duration_ms"),
            "recovery output must not emit duration_ms; got:\n{body}"
        );
        assert!(
            body.contains("```jsonl\n```\n"),
            "recovery output must have empty turn log block; got:\n{body}"
        );

        let (fm_back, _turns) = read_back(&final_path);
        assert_eq!(fm_back.turn_count, 0);
        assert_eq!(fm_back.status, ResponseStatus::Failed);
        assert_eq!(fm_back.duration_ms, None);
    }

    #[test]
    fn finalize_atomic_publish_never_observes_partial_file() {
        // Concurrency tripwire: a poll thread races finalize. Each successful
        // open of the final response must yield a parseable file. The intent
        // is to catch a regression where someone replaces atomic rename with
        // an in-place truncate-then-write.
        let dir = TempDir::new().unwrap();
        let stem = "intent-300";
        let final_path = dir.path().join(format!("{stem}.response.md"));

        // Pre-populate with a stale-but-parseable file so the poll thread can
        // legitimately observe either the stale shape or the final shape.
        let stale_fm = ResponseFrontmatter::for_malformed(sample_common(0), "stale".to_string());
        let stale_body = compose_response_markdown(&stale_fm, &[]).unwrap();
        std::fs::write(&final_path, stale_body).unwrap();

        let mut sidecar = SidecarWriter::create(dir.path(), stem).unwrap();
        for seq in 1..=10 {
            sidecar
                .append(&sample_message(seq, &format!("turn {seq}")))
                .unwrap();
        }
        let sidecar_path = sidecar.path().to_path_buf();
        sidecar.close().unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let stop_for_thread = Arc::clone(&stop);
        let path_for_thread = final_path;
        let poll = thread::spawn(move || {
            let mut observations = 0u64;
            while !stop_for_thread.load(Ordering::Relaxed) {
                if let Ok(text) = std::fs::read_to_string(&path_for_thread) {
                    // Any successful read must be parseable end-to-end.
                    assert!(
                        text.starts_with("---\n"),
                        "observed partial file (no opening fence): {text}"
                    );
                    assert!(
                        text.contains("\n---\n"),
                        "observed partial file (no closing frontmatter fence): {text}"
                    );
                    assert!(
                        text.ends_with("```\n"),
                        "observed partial file (truncated tail): {text}"
                    );
                    observations += 1;
                }
                thread::sleep(Duration::from_micros(50));
            }
            observations
        });

        let fm =
            ResponseFrontmatter::for_success(sample_common(0), 10, None, Some("done".to_string()));
        ResponseWriter::new(dir.path())
            .finalize(stem, &sidecar_path, fm)
            .unwrap();

        // Give the poll thread a chance to inspect the post-finalize state.
        thread::sleep(Duration::from_millis(20));
        stop.store(true, Ordering::Relaxed);
        let _observations = poll.join().expect("poll thread");
    }

    #[test]
    fn parse_frontmatter_round_trips_a_known_response_file() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("intent-400.response.md");
        let fm =
            ResponseFrontmatter::for_success(sample_common(2), 500, None, Some("hi".to_string()));
        let body = compose_response_markdown(&fm, &[]).unwrap();
        std::fs::write(&path, body).unwrap();

        let parsed = parse_frontmatter(&path).unwrap().expect("present");
        assert_eq!(parsed, fm);
    }

    #[test]
    fn parse_frontmatter_returns_none_for_missing_file() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("not-here.response.md");
        let parsed = parse_frontmatter(&path).unwrap();
        assert!(parsed.is_none());
    }

    #[test]
    fn parse_frontmatter_errors_when_opening_delimiter_is_missing() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("bad-open.response.md");
        std::fs::write(&path, "## Summary\n\nno frontmatter here\n").unwrap();
        let err = parse_frontmatter(&path).expect_err("must reject missing opening delimiter");
        match err {
            ResponseError::FrontmatterParse(msg) => {
                assert!(msg.contains("opening"), "unexpected message: {msg}");
            }
            other => panic!("expected FrontmatterParse, got {other:?}"),
        }
    }

    #[test]
    fn parse_frontmatter_surfaces_io_error_when_path_is_directory() {
        // `File::open` on a directory succeeds on Linux but `read_to_string`
        // returns an IsADirectory error. The `?` propagates it as Io. This
        // covers the non-NotFound IO arm of `parse_frontmatter`.
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("not-a-file");
        std::fs::create_dir(&path).unwrap();
        let err = parse_frontmatter(&path).expect_err("directory must surface as Io error");
        match err {
            ResponseError::Io(_) => {}
            other => panic!("expected Io, got {other:?}"),
        }
    }

    #[test]
    fn parse_frontmatter_surfaces_io_error_when_parent_is_a_regular_file() {
        // A regular file at a path component where a directory is expected
        // means `File::open` itself fails (NotADirectory), exercising the
        // explicit `Err(err) => Err(Io(err))` arm rather than the `?` after
        // a successful open.
        let dir = TempDir::new().unwrap();
        let blocker = dir.path().join("not-a-dir");
        std::fs::write(&blocker, b"i am a file").unwrap();
        let path = blocker.join("inside.response.md");
        let err = parse_frontmatter(&path).expect_err("blocked parent must surface as Io error");
        match err {
            ResponseError::Io(_) => {}
            other => panic!("expected Io, got {other:?}"),
        }
    }

    #[test]
    fn check_collision_surfaces_io_error_when_response_path_is_directory() {
        // A directory at the response path triggers `parse_frontmatter`'s Io
        // arm, which `check_collision` propagates rather than swallowing
        // (only FrontmatterParse/Yaml are folded into the no-prior-response
        // case).
        let dir = TempDir::new().unwrap();
        let stem = "intent-coll-dir";
        let final_path = dir.path().join(format!("{stem}.response.md"));
        std::fs::create_dir(&final_path).unwrap();

        let writer = ResponseWriter::new(dir.path());
        let err = writer
            .check_collision(stem, "abc", Some("abc"))
            .expect_err("directory at response path must surface as Io error");
        match err {
            ResponseError::Io(_) => {}
            other => panic!("expected Io, got {other:?}"),
        }
    }

    #[test]
    fn parse_frontmatter_errors_when_closing_delimiter_is_missing() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("bad-close.response.md");
        std::fs::write(&path, "---\nintent_id: 1\n").unwrap();
        let err = parse_frontmatter(&path).expect_err("must reject missing closing delimiter");
        match err {
            ResponseError::FrontmatterParse(msg) => {
                assert!(msg.contains("closing"), "unexpected message: {msg}");
            }
            other => panic!("expected FrontmatterParse, got {other:?}"),
        }
    }
}
