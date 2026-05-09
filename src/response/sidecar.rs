//! Sidecar (one JSON object per line) writer.
//!
//! Implements REQ-RESPONSE-9 (turn JSONL on-disk shape) and REQ-RESPONSE-16
//! (durable per-line append) plus the explicit-overwrite posture from
//! REQ-RESPONSE-18. The reader/finalize path lands in a later phase.
//!
//! Why the on-disk record type is not [`crate::backend::StampedTurn`]: the
//! sidecar schema is a long-lived contract with operators and recovery code,
//! while `StampedTurn` is the in-memory shape the backend trait happens to
//! emit today. Coupling them would let an internal refactor of the backend
//! trait silently change the on-disk format. `TurnRecord` exists so the two
//! shapes can evolve independently.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::ResponseError;
use crate::backend::{MessageRole, StampedTurn, Turn};

/// One record in the sidecar JSONL stream.
///
/// The on-disk schema is frozen (REQ-RESPONSE-9) and intentionally decoupled
/// from [`StampedTurn`]. Each variant carries `seq` and `ts` directly rather
/// than nesting them under a wrapper so the on-disk record is flat: a reader
/// only has to look at the discriminator `kind` to know which fields to expect.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TurnRecord {
    /// A natural-language message from one of the [`MessageRole`] participants.
    Message {
        /// Monotonic per-run sequence number stamped by the runner.
        seq: u64,
        /// Backend-supplied wall-clock timestamp.
        ts: DateTime<Utc>,
        /// Who is speaking.
        role: MessageRole,
        /// The message body.
        text: String,
    },
    /// A request from the assistant to invoke a tool.
    ToolCall {
        /// Monotonic per-run sequence number stamped by the runner.
        seq: u64,
        /// Backend-supplied wall-clock timestamp.
        ts: DateTime<Utc>,
        /// Backend-issued identifier used to correlate with a later
        /// [`Self::ToolResult`].
        id: String,
        /// Tool name.
        name: String,
        /// Tool arguments as JSON.
        arguments: Value,
    },
    /// The result of a previously-issued [`Self::ToolCall`].
    ToolResult {
        /// Monotonic per-run sequence number stamped by the runner.
        seq: u64,
        /// Backend-supplied wall-clock timestamp.
        ts: DateTime<Utc>,
        /// The `id` from the originating tool call.
        call_id: String,
        /// Tool result payload as JSON.
        result: Value,
        /// True when the tool reported a failure.
        is_error: bool,
    },
}

impl From<StampedTurn> for TurnRecord {
    fn from(stamped: StampedTurn) -> Self {
        let StampedTurn { seq, ts, turn } = stamped;
        match turn {
            Turn::Message { role, text } => Self::Message {
                seq,
                ts,
                role,
                text,
            },
            Turn::ToolCall {
                id,
                name,
                arguments,
            } => Self::ToolCall {
                seq,
                ts,
                id,
                name,
                arguments,
            },
            Turn::ToolResult {
                call_id,
                result,
                is_error,
            } => Self::ToolResult {
                seq,
                ts,
                call_id,
                result,
                is_error,
            },
        }
    }
}

/// Append-only writer for the per-run sidecar JSONL file.
///
/// Each [`Self::append`] call writes one line and `fsync`s before returning so
/// the runner can safely dispatch the next turn knowing the previous one is
/// durable on disk (REQ-RESPONSE-16). Per-line durability is the
/// crash-recovery primitive: an interrupted run leaves a sidecar whose last
/// complete line is the last turn the runner believed had been observed.
pub struct SidecarWriter {
    file: File,
    path: PathBuf,
}

impl SidecarWriter {
    /// Create a fresh sidecar at
    /// `<response_dir>/<intent_stem>.response.partial.jsonl`.
    ///
    /// Pre-existing sidecars at that path are truncated. This is the explicit
    /// overwrite posture from REQ-RESPONSE-18: a stale `.partial.jsonl` from a
    /// prior crashed run is owned by the new run, not preserved. Recovery
    /// runs on the *finalized* response, not the partial sidecar.
    ///
    /// # Errors
    ///
    /// Returns [`ResponseError::Io`] if the file cannot be opened or
    /// truncated.
    pub fn create(response_dir: &Path, intent_stem: &str) -> Result<Self, ResponseError> {
        let path = response_dir.join(format!("{intent_stem}.response.partial.jsonl"));
        let file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&path)?;
        Ok(Self { file, path })
    }

    /// Path to this sidecar file.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Append one JSONL line. Calls `write_all` then `flush` then `sync_data`
    /// so the line is durable before the worker dispatches the next turn
    /// (REQ-RESPONSE-16).
    ///
    /// # Errors
    ///
    /// Returns [`ResponseError::Json`] if the record fails to serialize, or
    /// [`ResponseError::Io`] if the write or fsync fails.
    pub fn append(&mut self, record: &TurnRecord) -> Result<(), ResponseError> {
        let line = serde_json::to_string(record)?;
        // `serde_json::to_string` produces compact output with all control
        // characters in string fields escaped, so a literal newline cannot
        // appear in `line`. The debug-only assert is a tripwire for a future
        // change to that contract; we do not pay for it in release builds.
        // coverage: deliberately uncovered — the predicate is a tripwire for
        // a future change to `serde_json::to_string`'s contract; with the
        // current contract upheld, the macro's panic arm is unreachable.
        debug_assert!(
            !line.contains('\n'),
            "serde_json::to_string produced an embedded newline"
        );
        self.file.write_all(line.as_bytes())?;
        self.file.write_all(b"\n")?;
        self.file.flush()?;
        self.file.sync_data()?;
        Ok(())
    }

    /// Flush and drop the file handle.
    ///
    /// Each [`Self::append`] is independently fsynced, so a crash before
    /// `close` still leaves a usable on-disk file: every complete line is
    /// durable. `close` is a final defensive flush, not a structural commit.
    /// Errors from the underlying OS `close(2)` during the file handle's
    /// `Drop` are not observable; the durability guarantee comes from the
    /// explicit `sync_data` performed before this method returns.
    ///
    /// # Errors
    ///
    /// Returns [`ResponseError::Io`] if the final flush or fsync fails.
    pub fn close(mut self) -> Result<(), ResponseError> {
        self.file.flush()?;
        self.file.sync_data()?;
        Ok(())
    }

    /// Delete a sidecar by path. Returns `Ok(())` if the file was removed.
    ///
    /// "Already gone" is *not* tolerated here; the recovery code in a later
    /// phase decides when an absent sidecar is a recoverable state and when
    /// it's a structural error.
    ///
    /// # Errors
    ///
    /// Returns [`ResponseError::Io`] if the file cannot be removed (including
    /// the not-found case).
    pub fn delete(path: &Path) -> Result<(), ResponseError> {
        std::fs::remove_file(path)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::io::ErrorKind;

    use chrono::TimeZone;
    use serde_json::json;
    use tempfile::TempDir;

    use super::*;

    fn sample_message(seq: u64) -> TurnRecord {
        TurnRecord::Message {
            seq,
            ts: Utc.with_ymd_and_hms(2026, 5, 9, 12, 0, 0).unwrap(),
            role: MessageRole::Assistant,
            text: format!("hello {seq}"),
        }
    }

    fn sample_tool_call(seq: u64) -> TurnRecord {
        TurnRecord::ToolCall {
            seq,
            ts: Utc.with_ymd_and_hms(2026, 5, 9, 12, 0, 1).unwrap(),
            id: format!("call-{seq}"),
            name: "shell".to_string(),
            arguments: json!({ "cmd": "ls" }),
        }
    }

    #[test]
    fn turn_record_from_stamped_turn_round_trips_as_single_jsonl_line() {
        let stamped = StampedTurn {
            seq: 7,
            ts: Utc.with_ymd_and_hms(2026, 5, 9, 12, 0, 0).unwrap(),
            turn: Turn::Message {
                role: MessageRole::Assistant,
                text: "hello\nworld".to_string(),
            },
        };
        let record: TurnRecord = stamped.into();

        let line = serde_json::to_string(&record).expect("serialize");
        assert!(
            !line.contains('\n'),
            "serialized line must not contain literal newlines: {line}"
        );
        assert!(
            line.contains("\"kind\":\"message\""),
            "expected kind discriminator in: {line}"
        );

        let parsed: TurnRecord = serde_json::from_str(&line).expect("deserialize");
        assert_eq!(parsed, record);
    }

    #[test]
    fn create_then_close_produces_empty_file_at_expected_path() {
        let dir = TempDir::new().unwrap();
        let writer = SidecarWriter::create(dir.path(), "intent-001").unwrap();
        let expected = dir.path().join("intent-001.response.partial.jsonl");
        assert_eq!(writer.path(), expected);
        writer.close().unwrap();

        let bytes = std::fs::read(&expected).unwrap();
        assert!(bytes.is_empty(), "fresh sidecar should be empty");
    }

    #[test]
    fn append_writes_one_newline_terminated_line_per_record() {
        let dir = TempDir::new().unwrap();
        let mut writer = SidecarWriter::create(dir.path(), "intent-002").unwrap();
        let path = writer.path().to_path_buf();

        let r1 = sample_message(1);
        let r2 = sample_tool_call(2);
        writer.append(&r1).unwrap();
        writer.append(&r2).unwrap();
        writer.close().unwrap();

        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.ends_with('\n'),
            "sidecar must end with a trailing newline; got: {text:?}"
        );

        // Splitting on '\n' yields one extra empty trailing segment because
        // the file ends with '\n'. Two records => three segments, the last
        // empty.
        let segments: Vec<&str> = text.split('\n').collect();
        assert_eq!(
            segments.len(),
            3,
            "expected exactly two records and one trailing empty segment, got {segments:?}"
        );
        assert!(
            segments[2].is_empty(),
            "trailing segment must be empty (no extra blank line beyond the final newline)"
        );

        let parsed1: TurnRecord = serde_json::from_str(segments[0]).unwrap();
        let parsed2: TurnRecord = serde_json::from_str(segments[1]).unwrap();
        assert_eq!(parsed1, r1);
        assert_eq!(parsed2, r2);
    }

    #[test]
    fn delete_removes_file_and_second_call_returns_not_found() {
        let dir = TempDir::new().unwrap();
        let writer = SidecarWriter::create(dir.path(), "intent-003").unwrap();
        let path = writer.path().to_path_buf();
        writer.close().unwrap();
        assert!(path.exists());

        SidecarWriter::delete(&path).unwrap();
        assert!(!path.exists());

        let err = SidecarWriter::delete(&path).expect_err("second delete should fail");
        assert!(
            matches!(&err, ResponseError::Io(io_err) if io_err.kind() == ErrorKind::NotFound),
            "expected Io(NotFound), got {err:?}"
        );
    }

    #[test]
    fn turn_record_from_stamped_tool_call_preserves_id_name_and_arguments() {
        let stamped = StampedTurn {
            seq: 11,
            ts: Utc.with_ymd_and_hms(2026, 5, 9, 12, 0, 1).unwrap(),
            turn: Turn::ToolCall {
                id: "call-77".to_string(),
                name: "shell".to_string(),
                arguments: json!({ "cmd": "ls -l" }),
            },
        };
        let record: TurnRecord = stamped.into();
        match &record {
            TurnRecord::ToolCall {
                seq,
                id,
                name,
                arguments,
                ..
            } => {
                assert_eq!(*seq, 11);
                assert_eq!(id, "call-77");
                assert_eq!(name, "shell");
                assert_eq!(arguments, &json!({ "cmd": "ls -l" }));
            }
            other => panic!("expected ToolCall variant, got {other:?}"),
        }

        // Round-trip through JSONL must preserve the discriminator.
        let line = serde_json::to_string(&record).unwrap();
        assert!(line.contains("\"kind\":\"tool_call\""), "got: {line}");
        let parsed: TurnRecord = serde_json::from_str(&line).unwrap();
        assert_eq!(parsed, record);
    }

    #[test]
    fn turn_record_from_stamped_tool_result_preserves_call_id_and_is_error() {
        let stamped = StampedTurn {
            seq: 12,
            ts: Utc.with_ymd_and_hms(2026, 5, 9, 12, 0, 2).unwrap(),
            turn: Turn::ToolResult {
                call_id: "call-77".to_string(),
                result: json!({ "stdout": "file.txt\n" }),
                is_error: true,
            },
        };
        let record: TurnRecord = stamped.into();
        match &record {
            TurnRecord::ToolResult {
                seq,
                call_id,
                result,
                is_error,
                ..
            } => {
                assert_eq!(*seq, 12);
                assert_eq!(call_id, "call-77");
                assert_eq!(result, &json!({ "stdout": "file.txt\n" }));
                assert!(*is_error);
            }
            other => panic!("expected ToolResult variant, got {other:?}"),
        }

        let line = serde_json::to_string(&record).unwrap();
        assert!(line.contains("\"kind\":\"tool_result\""), "got: {line}");
        let parsed: TurnRecord = serde_json::from_str(&line).unwrap();
        assert_eq!(parsed, record);
    }

    #[test]
    fn create_truncates_pre_existing_sidecar() {
        let dir = TempDir::new().unwrap();
        let stem = "intent-004";
        let path = dir.path().join(format!("{stem}.response.partial.jsonl"));
        std::fs::write(&path, b"stale garbage from a prior run\n").unwrap();
        assert!(path.exists());

        let writer = SidecarWriter::create(dir.path(), stem).unwrap();
        assert_eq!(writer.path(), path);
        writer.close().unwrap();

        let bytes = std::fs::read(&path).unwrap();
        assert!(
            bytes.is_empty(),
            "create must truncate stale content; got {bytes:?}"
        );
    }
}
