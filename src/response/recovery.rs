//! Crash recovery: rebuild a response file from a sidecar.
//!
//! Plan 5's startup recovery sweep iterates `in_progress` records returned
//! from `StateManager::sweep_in_progress_to_failed` and calls
//! [`recover_orphan`] once per intent. This module owns the file-system
//! primitives; the state-DB half lives in plan 5.
//!
//! # Crash idempotency
//!
//! Recovery itself is interruptible. The atomic temp-then-rename publishes
//! the response file before the sidecar is deleted; if recovery is
//! interrupted between the rename and the sidecar delete, the next startup
//! sees an existing canonical response with a matching hash plus a stale
//! sidecar. That state is precisely the "finalize race resolved" arm of
//! [`recover_orphan`] (sub-step 1), so re-running recovery converges.

use std::io::{ErrorKind, Read};
use std::path::Path;

use super::{
    compose_response_markdown, final_response_path, intent_content_hash, parse_frontmatter,
    sidecar_path_for, tmp_response_path, ResponseError, ResponseFrontmatter, TurnRecord,
};

/// REQ-RESPONSE-21 recovery `error_message`.
///
/// The exact spelling the runner must use when materializing a failure
/// response from a crashed-mid-run sidecar. Plan 5's recovery call site MUST
/// construct its `fm_template` with this message so downstream tooling can
/// rely on the spelling.
pub const RECOVERY_ERROR_MESSAGE: &str = "service did not complete this run";

/// Outcome of recovering one in-progress intent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecoveryOutcome {
    /// Sidecar JSONL was read and a failure response materialized.
    MaterializedFromSidecar {
        /// Number of [`TurnRecord`] entries observed in the sidecar (after
        /// dropping at most one torn trailing line).
        turn_count: u64,
    },
    /// REQ-RESPONSE-22: a final response with the same `content_hash`
    /// already exists; any orphan sidecar was deleted; the response file is
    /// canonical.
    FinalizeRaceResolved,
    /// No sidecar and no canonical response. Caller materializes a recovery
    /// response via [`super::ResponseWriter::finalize_no_sidecar`].
    NoEvidence,
}

/// Recover ONE intent record left in `in_progress` at startup.
///
/// Caller (plan 5) supplies a fully-built `fm_template` whose
/// `intent_content_hash` matches the intent file currently on disk and whose
/// status is recovery-shaped (built via
/// [`ResponseFrontmatter::for_recovery`]). This function decides what to do
/// with the on-disk artifacts and either writes a response or signals the
/// caller to write one.
///
/// Sub-steps run in this order; the ordering is load-bearing:
///
/// 0. Stranded `<stem>.response.md.tmp` is deleted (a prior finalize crashed
///    after opening but before renaming; the temp content is unreliable).
/// 1. Canonical-response check (REQ-RESPONSE-22): if a final response exists
///    whose hash matches `fm_template`, any orphan sidecar is deleted and
///    [`RecoveryOutcome::FinalizeRaceResolved`] is returned.
/// 2. Sidecar materialization (REQ-RESPONSE-21): a sidecar is read with
///    tolerance for a single torn trailing line and a failure response is
///    composed from `fm_template` plus the recovered turn count.
///
/// Absence of both a canonical response and a sidecar yields
/// [`RecoveryOutcome::NoEvidence`]; the caller materializes a response via
/// [`super::ResponseWriter::finalize_no_sidecar`].
///
/// # Errors
///
/// - [`ResponseError::Io`] for filesystem failures other than `NotFound`
///   on the optional cleanup paths (stranded `.tmp`, orphan sidecar after a
///   matching final response).
/// - [`ResponseError::SidecarCorrupt`] for a malformed *mid-file* sidecar
///   line. A torn final line is recovered silently (REQ-RESPONSE-16).
/// - [`ResponseError::Json`] / [`ResponseError::Yaml`] from composition.
pub fn recover_orphan(
    response_dir: &Path,
    intent_stem: &str,
    mut fm_template: ResponseFrontmatter,
) -> Result<RecoveryOutcome, ResponseError> {
    // Sub-step 0: stranded `.tmp` cleanup.
    //
    // A prior finalize crashed AFTER opening the temp file but BEFORE the
    // rename. The temp content is unreliable; recovery proceeds to
    // materialize from the sidecar (the authoritative source). Tolerate
    // NotFound (the common case: no prior crash); propagate every other
    // error so a permission glitch on the response dir surfaces loudly.
    let tmp_path = tmp_response_path(response_dir, intent_stem);
    if remove_file_tolerating_not_found(&tmp_path)? {
        tracing::debug!(
            tmp_path = %tmp_path.display(),
            "removed stranded response temp file from prior crashed finalize"
        );
    }

    // Sub-step 1: canonical-response check (REQ-RESPONSE-22).
    let final_path = final_response_path(response_dir, intent_stem);
    let sidecar_path = sidecar_path_for(response_dir, intent_stem);
    match parse_frontmatter(&final_path) {
        Ok(Some(existing_fm))
            if existing_fm.intent_content_hash == fm_template.intent_content_hash =>
        {
            // The on-disk response is canonical for this content hash.
            // Delete any orphan sidecar so the next startup sees a clean
            // state. Tolerate NotFound (the sidecar may have been deleted
            // by a prior recovery attempt that crashed AFTER the rename but
            // BEFORE the sidecar delete; this is the idempotent re-entry
            // case named in the module-level doc). Surface every other
            // error so a permission glitch does not silently leave an
            // orphan sidecar in place.
            remove_file_tolerating_not_found(&sidecar_path)?;
            return Ok(RecoveryOutcome::FinalizeRaceResolved);
        }
        // Three "fall through to sidecar materialization" cases collapsed
        // into one arm to satisfy `clippy::match_same_arms`:
        //   - `Ok(Some(_))` with a hash mismatch: an OLD response from a
        //     prior intent version. The caller publishes a fresh response.
        //   - `Ok(None)`: no response file at all.
        //   - `Err(FrontmatterParse | Yaml)`: corrupt prior response. The
        //     forward-progress posture mirrors
        //     `ResponseWriter::check_collision`: we treat the file as
        //     overwritable rather than blocking recovery on operator
        //     intervention. The next recovery write replaces it atomically.
        Ok(Some(_) | None) | Err(ResponseError::FrontmatterParse(_) | ResponseError::Yaml(_)) => {}
        Err(err) => return Err(err),
    }

    // Sub-step 2: sidecar materialization (REQ-RESPONSE-21).
    let mut buf = String::new();
    match std::fs::File::open(&sidecar_path) {
        Ok(mut f) => {
            f.read_to_string(&mut buf)?;
        }
        Err(err) if err.kind() == ErrorKind::NotFound => {
            return Ok(RecoveryOutcome::NoEvidence);
        }
        // coverage: deliberately uncovered — reaching this arm requires
        // `File::open` on the sidecar to fail with a non-NotFound error
        // (e.g. EACCES) after sub-steps 0 and 1 already saw the same path
        // tree as ordinary. Reproducing that asymmetric state without root
        // is platform-specific. The arm is structurally identical to the
        // tested `Err` arms in sub-steps 0 and 1.
        Err(err) => return Err(ResponseError::Io(err)),
    }

    let turns = parse_sidecar_tolerating_torn_tail(&buf)?;
    // Match Phase 4's saturating posture: u64::try_from(usize) only narrows
    // on a 128-bit usize, which does not occur on supported platforms.
    let turn_count = u64::try_from(turns.len()).unwrap_or(u64::MAX);
    fm_template.turn_count = turn_count;

    let body = compose_response_markdown(&fm_template, &turns)?;
    super::write_response_atomically(response_dir, intent_stem, &body)?;
    std::fs::remove_file(&sidecar_path)?;

    Ok(RecoveryOutcome::MaterializedFromSidecar { turn_count })
}

/// Remove a file, treating `NotFound` as success. Returns `Ok(true)` if the
/// file was actually removed, `Ok(false)` if it was already gone, or
/// [`ResponseError::Io`] for any other failure. Each caller decides
/// independently whether to log on the "actually removed" arm.
fn remove_file_tolerating_not_found(path: &Path) -> Result<bool, ResponseError> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(false),
        Err(err) => Err(ResponseError::Io(err)),
    }
}

/// Parse a sidecar buffer line-by-line, tolerating a single torn trailing
/// line (REQ-RESPONSE-16). Mid-file parse failures are hard errors.
///
/// The parser distinguishes three trailing-line shapes:
/// - Empty (file ended with `\n`): well-formed; nothing to drop.
/// - Non-empty and parses as a [`TurnRecord`]: a final un-newlined record;
///   accepted.
/// - Non-empty and fails to parse: a torn write at crash time; dropped
///   silently (logged at `tracing::debug!`).
fn parse_sidecar_tolerating_torn_tail(buf: &str) -> Result<Vec<TurnRecord>, ResponseError> {
    let segments: Vec<&str> = buf.split('\n').collect();
    // coverage: deliberately uncovered — `str::split('\n')` always yields at
    // least one segment (the empty string for an empty input). The guard is
    // a defensive tripwire if that contract ever changes.
    if segments.is_empty() {
        return Ok(Vec::new());
    }
    let last_idx = segments.len() - 1;

    let mut turns: Vec<TurnRecord> = Vec::with_capacity(last_idx);
    for (idx, line) in segments.iter().enumerate().take(last_idx) {
        if line.is_empty() {
            // Blank lines mid-file are not produced by the writer; treat
            // them like the trailing-empty case (skip rather than error)
            // so a tooling-introduced blank line cannot block recovery.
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

    let last = segments[last_idx];
    if !last.is_empty() {
        match serde_json::from_str::<TurnRecord>(last) {
            Ok(rec) => turns.push(rec),
            Err(_) => {
                // Torn final line at crash time. Drop silently (the spec
                // permits this) but emit a debug record so operators can
                // correlate when investigating.
                tracing::debug!(
                    line = last_idx + 1,
                    bytes = last.len(),
                    "dropped torn sidecar trailing line during recovery"
                );
            }
        }
    }
    Ok(turns)
}

/// Outcome of a stale-terminal check (REQ-RESPONSE-22a).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StaleCheckOutcome {
    /// File present, hash matches the stored hash.
    InSync,
    /// File present, hash differs from the stored hash. Caller logs `warn`.
    StaleEdit {
        /// Newly computed lowercase-hex SHA-256 of the on-disk intent file.
        current_hash: String,
    },
    /// File gone or unreadable. Caller skips silently.
    Absent,
}

/// REQ-RESPONSE-22a: read-only check of one terminal record's intent file.
/// Plan 5 invokes this once per terminal state row at startup, after the
/// recovery sweep but before workers start.
///
/// This primitive is read-only by spec: REQ-RESPONSE-22a forbids modifying
/// the state DB or response file from this pass. The outcome is reported
/// upward; the caller decides whether to log a warning, queue a re-run, or
/// ignore.
///
/// # Errors
///
/// I/O errors map by [`std::io::ErrorKind`]:
/// - `NotFound` and `PermissionDenied` map to [`StaleCheckOutcome::Absent`]
///   (the file is effectively unreadable from this pass; the caller skips
///   silently).
/// - All other errors propagate as [`ResponseError::Io`] so an unexpected
///   filesystem failure surfaces rather than being swallowed as "absent".
pub fn check_stale_terminal(
    intent_path: &Path,
    stored_hash: &str,
) -> Result<StaleCheckOutcome, ResponseError> {
    match std::fs::read(intent_path) {
        Ok(bytes) => {
            let current_hash = intent_content_hash(&bytes);
            if current_hash == stored_hash {
                Ok(StaleCheckOutcome::InSync)
            } else {
                Ok(StaleCheckOutcome::StaleEdit { current_hash })
            }
        }
        Err(err)
            if err.kind() == ErrorKind::NotFound || err.kind() == ErrorKind::PermissionDenied =>
        {
            Ok(StaleCheckOutcome::Absent)
        }
        Err(err) => Err(ResponseError::Io(err)),
    }
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;
    use chrono::Utc;
    use tempfile::TempDir;

    use super::{
        check_stale_terminal, recover_orphan, RecoveryOutcome, StaleCheckOutcome,
        RECOVERY_ERROR_MESSAGE,
    };
    use crate::backend::{BackendErrorCode, MessageRole};
    use crate::response::{
        compose_response_markdown, intent_content_hash, FrontmatterCommon, ResponseFrontmatter,
        ResponseStatus, TurnRecord,
    };

    const SAMPLE_HASH: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    fn sample_common(turn_count: u64, hash: &str) -> FrontmatterCommon {
        FrontmatterCommon {
            intent_id: 7,
            dir_name: "alpha".to_string(),
            filename: "intent-001.md".to_string(),
            intent_path: "/work/alpha/intent-001.md".to_string(),
            intent_content_hash: hash.to_string(),
            backend: "fake".to_string(),
            started_at: Utc.with_ymd_and_hms(2026, 5, 9, 12, 0, 0).unwrap(),
            ended_at: Utc.with_ymd_and_hms(2026, 5, 9, 12, 0, 1).unwrap(),
            turn_count,
        }
    }

    fn recovery_template(hash: &str) -> ResponseFrontmatter {
        ResponseFrontmatter::for_recovery(
            sample_common(0, hash),
            BackendErrorCode::Internal,
            RECOVERY_ERROR_MESSAGE.to_string(),
        )
    }

    fn sample_message(seq: u64, text: &str) -> TurnRecord {
        TurnRecord::Message {
            seq,
            ts: Utc.with_ymd_and_hms(2026, 5, 9, 12, 0, 0).unwrap(),
            role: MessageRole::Assistant,
            text: text.to_string(),
        }
    }

    /// Mirror of the helper in `mod.rs` tests so this module's tests can
    /// inspect a finalized response without reaching across modules.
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
        let turns: Vec<TurnRecord> = if jsonl.is_empty() {
            Vec::new()
        } else {
            jsonl
                .lines()
                .map(|line| serde_json::from_str(line).expect("parse turn"))
                .collect()
        };
        (fm, turns)
    }

    #[test]
    fn no_sidecar_and_no_response_returns_no_evidence() {
        let dir = TempDir::new().unwrap();
        let outcome = recover_orphan(dir.path(), "intent-001", recovery_template(SAMPLE_HASH))
            .expect("recovery should not error");
        assert_eq!(outcome, RecoveryOutcome::NoEvidence);
    }

    #[test]
    fn stranded_tmp_only_returns_no_evidence_and_removes_tmp() {
        let dir = TempDir::new().unwrap();
        let stem = "intent-002";
        let tmp_path = dir.path().join(format!("{stem}.response.md.tmp"));
        std::fs::write(&tmp_path, b"partial data from a crashed finalize").unwrap();

        let outcome = recover_orphan(dir.path(), stem, recovery_template(SAMPLE_HASH)).unwrap();
        assert_eq!(outcome, RecoveryOutcome::NoEvidence);
        assert!(!tmp_path.exists(), "stranded .tmp must be deleted");
    }

    #[test]
    fn canonical_response_with_matching_hash_resolves_finalize_race() {
        let dir = TempDir::new().unwrap();
        let stem = "intent-003";

        // Write a canonical response with the matching content hash.
        let canonical_fm = ResponseFrontmatter::for_success(
            sample_common(2, SAMPLE_HASH),
            42,
            None,
            Some("done".to_string()),
        );
        let canonical_body = compose_response_markdown(&canonical_fm, &[]).unwrap();
        let final_path = dir.path().join(format!("{stem}.response.md"));
        std::fs::write(&final_path, &canonical_body).unwrap();
        let canonical_bytes = canonical_body.as_bytes().to_vec();

        // And a stale orphan sidecar from before the crash.
        let sidecar_path = dir.path().join(format!("{stem}.response.partial.jsonl"));
        let line = serde_json::to_string(&sample_message(1, "stale")).unwrap();
        std::fs::write(&sidecar_path, format!("{line}\n")).unwrap();

        let outcome = recover_orphan(dir.path(), stem, recovery_template(SAMPLE_HASH)).unwrap();
        assert_eq!(outcome, RecoveryOutcome::FinalizeRaceResolved);
        assert!(!sidecar_path.exists(), "orphan sidecar must be deleted");
        // Response file content must be untouched.
        assert_eq!(std::fs::read(&final_path).unwrap(), canonical_bytes);
    }

    #[test]
    fn canonical_response_with_mismatched_hash_falls_through_to_sidecar() {
        let dir = TempDir::new().unwrap();
        let stem = "intent-004";

        // Write an OLD canonical response with a DIFFERENT hash.
        let other_hash = "deadbeef".to_string()
            + "deadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeef";
        let other_hash = &other_hash[..64];
        let stale_fm =
            ResponseFrontmatter::for_success(sample_common(1, other_hash), 10, None, None);
        let stale_body = compose_response_markdown(&stale_fm, &[]).unwrap();
        let final_path = dir.path().join(format!("{stem}.response.md"));
        std::fs::write(&final_path, stale_body).unwrap();

        // Sidecar with N=3 records.
        let sidecar_path = dir.path().join(format!("{stem}.response.partial.jsonl"));
        let mut sidecar_body = String::new();
        for seq in 1..=3 {
            sidecar_body.push_str(&serde_json::to_string(&sample_message(seq, "ok")).unwrap());
            sidecar_body.push('\n');
        }
        std::fs::write(&sidecar_path, sidecar_body).unwrap();

        let outcome = recover_orphan(dir.path(), stem, recovery_template(SAMPLE_HASH)).unwrap();
        assert_eq!(
            outcome,
            RecoveryOutcome::MaterializedFromSidecar { turn_count: 3 }
        );
        assert!(!sidecar_path.exists(), "sidecar must be deleted");
        let (fm_back, turns) = read_back(&final_path);
        assert_eq!(fm_back.status, ResponseStatus::Failed);
        assert_eq!(fm_back.intent_content_hash, SAMPLE_HASH);
        assert_eq!(fm_back.turn_count, 3);
        assert_eq!(turns.len(), 3);
    }

    #[test]
    fn sidecar_with_torn_trailing_line_drops_it_and_keeps_clean_records() {
        let dir = TempDir::new().unwrap();
        let stem = "intent-005";
        let sidecar_path = dir.path().join(format!("{stem}.response.partial.jsonl"));

        let mut body = String::new();
        for seq in 1..=3 {
            body.push_str(&serde_json::to_string(&sample_message(seq, "ok")).unwrap());
            body.push('\n');
        }
        // Append a partial JSON object with no terminating newline, simulating
        // a crash during a sidecar append.
        body.push_str("{\"kind\":\"message\",\"seq\":4,\"ts\":\"2026-05-09T12:00:00Z\",");
        std::fs::write(&sidecar_path, body).unwrap();

        let outcome = recover_orphan(dir.path(), stem, recovery_template(SAMPLE_HASH)).unwrap();
        assert_eq!(
            outcome,
            RecoveryOutcome::MaterializedFromSidecar { turn_count: 3 }
        );

        let final_path = dir.path().join(format!("{stem}.response.md"));
        let (fm_back, turns) = read_back(&final_path);
        assert_eq!(fm_back.turn_count, 3);
        assert_eq!(turns.len(), 3);
    }

    #[test]
    fn mid_file_corruption_is_a_hard_error() {
        let dir = TempDir::new().unwrap();
        let stem = "intent-006";
        let sidecar_path = dir.path().join(format!("{stem}.response.partial.jsonl"));

        // Line 1 valid, line 2 garbage, line 3 valid (with terminating
        // newline). Mid-file corruption is NOT a torn boundary.
        let line1 = serde_json::to_string(&sample_message(1, "ok")).unwrap();
        let line3 = serde_json::to_string(&sample_message(3, "ok")).unwrap();
        let body = format!("{line1}\nnot json\n{line3}\n");
        std::fs::write(&sidecar_path, body).unwrap();

        let err = recover_orphan(dir.path(), stem, recovery_template(SAMPLE_HASH))
            .expect_err("mid-file corruption must surface as SidecarCorrupt");
        match err {
            crate::response::ResponseError::SidecarCorrupt { line, .. } => {
                assert_eq!(line, 2, "1-based line number must point at the bad row");
            }
            other => panic!("expected SidecarCorrupt, got {other:?}"),
        }
    }

    #[test]
    fn corrupt_prior_response_falls_through_and_materializes_from_sidecar() {
        let dir = TempDir::new().unwrap();
        let stem = "intent-007";
        let final_path = dir.path().join(format!("{stem}.response.md"));

        // Corrupt frontmatter: opening fence but the YAML body is invalid.
        std::fs::write(&final_path, "---\nnot:valid: yaml: \n---\n").unwrap();

        let sidecar_path = dir.path().join(format!("{stem}.response.partial.jsonl"));
        let line = serde_json::to_string(&sample_message(1, "ok")).unwrap();
        std::fs::write(&sidecar_path, format!("{line}\n")).unwrap();

        let outcome = recover_orphan(dir.path(), stem, recovery_template(SAMPLE_HASH)).unwrap();
        assert_eq!(
            outcome,
            RecoveryOutcome::MaterializedFromSidecar { turn_count: 1 }
        );
        // The corrupt response must have been overwritten with a valid one.
        let (fm_back, turns) = read_back(&final_path);
        assert_eq!(fm_back.turn_count, 1);
        assert_eq!(turns.len(), 1);
    }

    #[test]
    fn sidecar_final_line_without_trailing_newline_parses_fully() {
        let dir = TempDir::new().unwrap();
        let stem = "intent-008";
        let sidecar_path = dir.path().join(format!("{stem}.response.partial.jsonl"));

        let line1 = serde_json::to_string(&sample_message(1, "ok")).unwrap();
        let line2 = serde_json::to_string(&sample_message(2, "ok")).unwrap();
        // No terminating newline on the second line; it must still be
        // accepted (we only drop the trailing segment when it FAILS to
        // parse).
        let body = format!("{line1}\n{line2}");
        std::fs::write(&sidecar_path, body).unwrap();

        let outcome = recover_orphan(dir.path(), stem, recovery_template(SAMPLE_HASH)).unwrap();
        assert_eq!(
            outcome,
            RecoveryOutcome::MaterializedFromSidecar { turn_count: 2 }
        );

        let final_path = dir.path().join(format!("{stem}.response.md"));
        let (_fm_back, turns) = read_back(&final_path);
        assert_eq!(turns.len(), 2);
    }

    #[test]
    fn canonical_response_with_matching_hash_and_no_sidecar_is_idempotent_re_entry() {
        // The "recovery interrupted between rename and sidecar delete" arm:
        // a prior recovery attempt published the canonical response and was
        // killed before deleting the sidecar... but here the sidecar is also
        // gone (a still-later attempt finished the job, or the operator
        // cleaned it up). The current call must converge silently.
        let dir = TempDir::new().unwrap();
        let stem = "intent-idem";

        let canonical_fm = ResponseFrontmatter::for_success(
            sample_common(0, SAMPLE_HASH),
            10,
            None,
            Some("done".to_string()),
        );
        let canonical_body = compose_response_markdown(&canonical_fm, &[]).unwrap();
        let final_path = dir.path().join(format!("{stem}.response.md"));
        std::fs::write(&final_path, &canonical_body).unwrap();

        let outcome = recover_orphan(dir.path(), stem, recovery_template(SAMPLE_HASH)).unwrap();
        assert_eq!(outcome, RecoveryOutcome::FinalizeRaceResolved);
    }

    #[test]
    fn stranded_tmp_that_is_a_directory_surfaces_io_error() {
        // A directory at the `.tmp` path means `remove_file` returns
        // something other than NotFound (IsADirectory or PermissionDenied
        // depending on platform). Recovery must surface the error rather
        // than swallow it.
        let dir = TempDir::new().unwrap();
        let stem = "intent-tmp-dir";
        let tmp_path = dir.path().join(format!("{stem}.response.md.tmp"));
        std::fs::create_dir(&tmp_path).unwrap();

        let err = recover_orphan(dir.path(), stem, recovery_template(SAMPLE_HASH))
            .expect_err("directory at .tmp path must surface as Io error");
        match err {
            crate::response::ResponseError::Io(_) => {}
            other => panic!("expected Io, got {other:?}"),
        }
    }

    #[test]
    fn orphan_sidecar_removal_failure_after_match_surfaces_io_error() {
        // Canonical response with matching hash plus a *directory* at the
        // sidecar path: the FinalizeRaceResolved arm tries to remove the
        // orphan sidecar and surfaces the non-NotFound failure.
        let dir = TempDir::new().unwrap();
        let stem = "intent-orphan-dir";

        let canonical_fm =
            ResponseFrontmatter::for_success(sample_common(0, SAMPLE_HASH), 10, None, None);
        let canonical_body = compose_response_markdown(&canonical_fm, &[]).unwrap();
        let final_path = dir.path().join(format!("{stem}.response.md"));
        std::fs::write(&final_path, canonical_body).unwrap();

        let sidecar_path = dir.path().join(format!("{stem}.response.partial.jsonl"));
        std::fs::create_dir(&sidecar_path).unwrap();

        let err = recover_orphan(dir.path(), stem, recovery_template(SAMPLE_HASH))
            .expect_err("directory at sidecar path must surface as Io error");
        match err {
            crate::response::ResponseError::Io(_) => {}
            other => panic!("expected Io, got {other:?}"),
        }
    }

    #[test]
    fn parse_frontmatter_io_error_on_final_response_surfaces() {
        // If `final_response` is a directory, `parse_frontmatter` reads it
        // and returns `Io` (not `FrontmatterParse`/`Yaml`). Recovery must
        // surface that rather than fall through to sidecar materialization.
        let dir = TempDir::new().unwrap();
        let stem = "intent-final-dir";
        let final_path = dir.path().join(format!("{stem}.response.md"));
        std::fs::create_dir(&final_path).unwrap();

        let err = recover_orphan(dir.path(), stem, recovery_template(SAMPLE_HASH))
            .expect_err("directory at final-response path must surface as Io error");
        match err {
            crate::response::ResponseError::Io(_) => {}
            other => panic!("expected Io, got {other:?}"),
        }
    }

    #[test]
    fn sidecar_open_io_error_other_than_not_found_surfaces() {
        // Putting a regular file where a directory component is expected
        // gives `NotADirectory` from `File::open`, not `NotFound`. Recovery
        // must surface this as `ResponseError::Io` rather than fall into
        // the NoEvidence arm.
        let dir = TempDir::new().unwrap();
        let stem = "intent-sidecar-path-blocked";
        // Block the response_dir component itself: pass a path that has a
        // regular file segment in place of the response_dir.
        let blocked_dir = dir.path().join("not-a-dir");
        std::fs::write(&blocked_dir, b"i am a file, not a directory").unwrap();

        // We need recover_orphan to get past sub-step 0 (stranded .tmp) and
        // sub-step 1 (canonical response): both will see NotADirectory too.
        // Sub-step 0 surfaces it first. That covers the same line shape as
        // line 96 / 144 (non-NotFound IO branch on stranded-tmp removal).
        let err = recover_orphan(&blocked_dir, stem, recovery_template(SAMPLE_HASH))
            .expect_err("blocked response_dir must surface as Io error");
        match err {
            crate::response::ResponseError::Io(_) => {}
            other => panic!("expected Io, got {other:?}"),
        }
    }

    #[test]
    fn check_stale_terminal_returns_absent_for_missing_file() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("not-here.md");
        let outcome = check_stale_terminal(&path, SAMPLE_HASH).unwrap();
        assert_eq!(outcome, StaleCheckOutcome::Absent);
    }

    #[test]
    fn check_stale_terminal_returns_in_sync_for_matching_hash() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("intent.md");
        std::fs::write(&path, b"abc").unwrap();
        let stored = intent_content_hash(b"abc");
        let outcome = check_stale_terminal(&path, &stored).unwrap();
        assert_eq!(outcome, StaleCheckOutcome::InSync);
    }

    #[test]
    fn check_stale_terminal_surfaces_io_error_other_than_not_found_or_permission_denied() {
        // A directory at the intent path gives `IsADirectory` from
        // `std::fs::read`. That is not Absent territory; surface it.
        let dir = TempDir::new().unwrap();
        let intent_path = dir.path().join("intent-as-dir");
        std::fs::create_dir(&intent_path).unwrap();

        let err = check_stale_terminal(&intent_path, SAMPLE_HASH)
            .expect_err("directory at intent path must surface as Io error");
        match err {
            crate::response::ResponseError::Io(_) => {}
            other => panic!("expected Io, got {other:?}"),
        }
    }

    #[test]
    fn check_stale_terminal_returns_stale_edit_for_diverged_hash() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("intent.md");
        std::fs::write(&path, b"new content").unwrap();
        let stored = intent_content_hash(b"old content");
        let actual = intent_content_hash(b"new content");
        let outcome = check_stale_terminal(&path, &stored).unwrap();
        assert_eq!(
            outcome,
            StaleCheckOutcome::StaleEdit {
                current_hash: actual
            }
        );
    }
}
