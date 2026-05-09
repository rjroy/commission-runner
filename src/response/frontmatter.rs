//! YAML frontmatter type for response files (REQ-RESPONSE-11, REQ-RESPONSE-12).
//!
//! [`ResponseFrontmatter`] is the serde-shaped header that opens every response
//! file. Its field set is the v1 contract; new variants or fields require
//! bumping [`FORMAT_VERSION`] (REQ-RESPONSE-23). For that reason the type is
//! deliberately *not* `non_exhaustive`: the fields **are** the contract, and
//! recovery code matches against them by name.
//!
//! Status-specific construction is the audit-blocker invariant we keep:
//! callers cannot independently set `status` and the optional fields
//! (`duration_ms`, `error_code`, `error_message`, `token_usage`,
//! `last_assistant_text`). Use [`ResponseFrontmatter::for_success`],
//! [`ResponseFrontmatter::for_failure`], [`ResponseFrontmatter::for_malformed`],
//! or [`ResponseFrontmatter::for_recovery`] so the on-disk shape always
//! matches what the spec promises for that status.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::backend::{BackendErrorCode, TokenUsage};

/// Current response file format version. Increment when the on-disk schema
/// gains a new field, status, or constraint that older readers cannot
/// faithfully interpret (REQ-RESPONSE-23).
pub const FORMAT_VERSION: u32 = 1;

/// Outcome classification stamped into the frontmatter.
///
/// The set is closed by design: a fourth status would be a v2 schema change
/// (REQ-RESPONSE-23). `non_exhaustive` is intentionally omitted so that
/// matches in recovery and rendering are total today and remain a compile
/// error if a variant is added without bumping [`FORMAT_VERSION`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ResponseStatus {
    /// The backend run completed without raising an error.
    Succeeded,
    /// The backend returned a structured failure (REQ-RESPONSE-12 fields populated).
    Failed,
    /// The on-disk artifacts could not be parsed into a coherent response.
    Malformed,
}

/// Common identification + timing fields shared by every status. Lifted into a
/// helper so the public `for_*` constructors take one struct rather than nine
/// positional arguments.
///
/// `pub` (rather than `pub(crate)`) because callers outside the response module
/// will be the ones building these (the runner in plan 5). Each field is
/// independently meaningful, so a struct beats a tuple.
#[derive(Debug, Clone)]
pub struct FrontmatterCommon {
    /// State-DB row id of the intent. Stable per submission (REQ-STATE-3).
    pub intent_id: u64,
    /// Directory name (basename) the intent came from. Used for human grep.
    pub dir_name: String,
    /// Intent file basename (e.g. `intent-001.md`).
    pub filename: String,
    /// Path-on-disk to the intent file, recorded as a string for
    /// platform-portable round-tripping through YAML.
    pub intent_path: String,
    /// SHA-256 hex digest of the intent bytes
    /// (see [`crate::response::intent_content_hash`]).
    pub intent_content_hash: String,
    /// Backend identifier the runner dispatched to (e.g. `fake`, `claude-sdk`).
    pub backend: String,
    /// Wall-clock at run start.
    pub started_at: DateTime<Utc>,
    /// Wall-clock at run end (or, for recovery, when recovery wrote the file).
    pub ended_at: DateTime<Utc>,
    /// Number of turns observed and recorded into the sidecar.
    pub turn_count: u64,
}

/// Header serialized as YAML between the two `---` fences of a response file.
///
/// The optional fields are status-specific; using the [`Self::for_success`],
/// [`Self::for_failure`], [`Self::for_malformed`], or [`Self::for_recovery`]
/// constructors is the only sanctioned way to build one, so an illegal
/// combination (e.g. `succeeded` + `error_code`) cannot reach disk.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ResponseFrontmatter {
    /// Schema version; equals [`FORMAT_VERSION`] for fresh writes.
    pub format_version: u32,
    /// State-DB row id (REQ-STATE-3).
    pub intent_id: u64,
    /// Directory basename for human grep.
    pub dir_name: String,
    /// Intent filename basename.
    pub filename: String,
    /// Path-on-disk to the intent file as a string (platform-portable in YAML).
    pub intent_path: String,
    /// SHA-256 hex digest of the intent bytes.
    pub intent_content_hash: String,
    /// Backend identifier.
    pub backend: String,
    /// Run start timestamp.
    pub started_at: DateTime<Utc>,
    /// Run end timestamp.
    pub ended_at: DateTime<Utc>,
    /// Outcome classification (REQ-RESPONSE-12).
    pub status: ResponseStatus,
    /// Number of turns recorded.
    pub turn_count: u64,
    /// Wall-clock duration in ms; absent for `malformed` and recovery
    /// (REQ-RESPONSE-21).
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub duration_ms: Option<u64>,
    /// Closed-set error code; populated only for `failed` and recovery.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub error_code: Option<BackendErrorCode>,
    /// Human-readable error message; populated for `failed`, `malformed`,
    /// and recovery.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub error_message: Option<String>,
    /// Backend-reported token usage; populated only for `succeeded` when the
    /// backend supplied it.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub token_usage: Option<TokenUsage>,
    /// Last assistant message text; populated only for `succeeded` when at
    /// least one assistant message was observed.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub last_assistant_text: Option<String>,
}

impl ResponseFrontmatter {
    /// Frontmatter for a successful run.
    ///
    /// Sets `status = Succeeded`, fixes `duration_ms = Some(duration_ms)`, and
    /// passes through the caller's `token_usage` / `last_assistant_text`.
    /// `error_code` and `error_message` stay `None`.
    #[must_use]
    pub fn for_success(
        common: FrontmatterCommon,
        duration_ms: u64,
        token_usage: Option<TokenUsage>,
        last_assistant_text: Option<String>,
    ) -> Self {
        Self::base(common, ResponseStatus::Succeeded)
            .with_duration(Some(duration_ms))
            .with_token_usage(token_usage)
            .with_last_assistant_text(last_assistant_text)
    }

    /// Frontmatter for a structured backend failure.
    ///
    /// Sets `status = Failed`, fixes `duration_ms = Some(duration_ms)`, and
    /// fixes `error_code` / `error_message` to the caller's values.
    /// `token_usage` and `last_assistant_text` stay `None`.
    #[must_use]
    pub fn for_failure(
        common: FrontmatterCommon,
        duration_ms: u64,
        error_code: BackendErrorCode,
        error_message: String,
    ) -> Self {
        Self::base(common, ResponseStatus::Failed)
            .with_duration(Some(duration_ms))
            .with_error(Some(error_code), Some(error_message))
    }

    /// Frontmatter for a malformed-on-disk recovery outcome that is *not* a
    /// structured backend failure (e.g. truncated sidecar with no usable code).
    ///
    /// Sets `status = Malformed`, fixes `error_message` to the caller's value;
    /// `duration_ms`, `error_code`, `token_usage`, and `last_assistant_text`
    /// stay `None` (REQ-RESPONSE-21 disallows duration on malformed).
    #[must_use]
    pub fn for_malformed(common: FrontmatterCommon, error_message: String) -> Self {
        Self::base(common, ResponseStatus::Malformed).with_error(None, Some(error_message))
    }

    /// Frontmatter for a recovery outcome that recovered a structured failure
    /// from sidecar/state evidence. `duration_ms` is intentionally omitted
    /// (REQ-RESPONSE-21: recovery cannot attest to a duration that the runner
    /// did not stamp).
    ///
    /// Sets `status = Failed`, fixes `error_code` / `error_message`. All other
    /// optionals stay `None`.
    #[must_use]
    pub fn for_recovery(
        common: FrontmatterCommon,
        error_code: BackendErrorCode,
        error_message: String,
    ) -> Self {
        Self::base(common, ResponseStatus::Failed).with_error(Some(error_code), Some(error_message))
    }

    fn base(common: FrontmatterCommon, status: ResponseStatus) -> Self {
        let FrontmatterCommon {
            intent_id,
            dir_name,
            filename,
            intent_path,
            intent_content_hash,
            backend,
            started_at,
            ended_at,
            turn_count,
        } = common;
        Self {
            format_version: FORMAT_VERSION,
            intent_id,
            dir_name,
            filename,
            intent_path,
            intent_content_hash,
            backend,
            started_at,
            ended_at,
            status,
            turn_count,
            duration_ms: None,
            error_code: None,
            error_message: None,
            token_usage: None,
            last_assistant_text: None,
        }
    }

    const fn with_duration(mut self, duration_ms: Option<u64>) -> Self {
        self.duration_ms = duration_ms;
        self
    }

    const fn with_token_usage(mut self, token_usage: Option<TokenUsage>) -> Self {
        self.token_usage = token_usage;
        self
    }

    fn with_last_assistant_text(mut self, last_assistant_text: Option<String>) -> Self {
        self.last_assistant_text = last_assistant_text;
        self
    }

    fn with_error(
        mut self,
        error_code: Option<BackendErrorCode>,
        error_message: Option<String>,
    ) -> Self {
        self.error_code = error_code;
        self.error_message = error_message;
        self
    }
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;

    fn sample_common() -> FrontmatterCommon {
        FrontmatterCommon {
            intent_id: 42,
            dir_name: "alpha".to_string(),
            filename: "intent-001.md".to_string(),
            intent_path: "/work/alpha/intent-001.md".to_string(),
            intent_content_hash: "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
                .to_string(),
            backend: "fake".to_string(),
            started_at: Utc.with_ymd_and_hms(2026, 5, 9, 12, 0, 0).unwrap(),
            ended_at: Utc.with_ymd_and_hms(2026, 5, 9, 12, 0, 1).unwrap(),
            turn_count: 3,
        }
    }

    #[test]
    fn for_success_sets_succeeded_and_only_success_optionals() {
        let fm = ResponseFrontmatter::for_success(
            sample_common(),
            123,
            Some(TokenUsage {
                input: 1,
                output: 2,
                total: 3,
            }),
            Some("hello".to_string()),
        );
        assert_eq!(fm.format_version, FORMAT_VERSION);
        assert_eq!(fm.status, ResponseStatus::Succeeded);
        assert_eq!(fm.duration_ms, Some(123));
        assert_eq!(
            fm.token_usage,
            Some(TokenUsage {
                input: 1,
                output: 2,
                total: 3
            })
        );
        assert_eq!(fm.last_assistant_text.as_deref(), Some("hello"));
        assert_eq!(fm.error_code, None);
        assert_eq!(fm.error_message, None);
    }

    #[test]
    fn for_failure_sets_failed_and_only_failure_optionals() {
        let fm = ResponseFrontmatter::for_failure(
            sample_common(),
            500,
            BackendErrorCode::Transport,
            "connection refused".to_string(),
        );
        assert_eq!(fm.status, ResponseStatus::Failed);
        assert_eq!(fm.duration_ms, Some(500));
        assert_eq!(fm.error_code, Some(BackendErrorCode::Transport));
        assert_eq!(fm.error_message.as_deref(), Some("connection refused"));
        assert_eq!(fm.token_usage, None);
        assert_eq!(fm.last_assistant_text, None);
    }

    #[test]
    fn for_malformed_sets_malformed_with_only_message() {
        let fm = ResponseFrontmatter::for_malformed(
            sample_common(),
            "truncated sidecar at line 4".to_string(),
        );
        assert_eq!(fm.status, ResponseStatus::Malformed);
        assert_eq!(fm.duration_ms, None);
        assert_eq!(fm.error_code, None);
        assert_eq!(
            fm.error_message.as_deref(),
            Some("truncated sidecar at line 4")
        );
        assert_eq!(fm.token_usage, None);
        assert_eq!(fm.last_assistant_text, None);
    }

    #[test]
    fn for_recovery_sets_failed_with_no_duration() {
        let fm = ResponseFrontmatter::for_recovery(
            sample_common(),
            BackendErrorCode::Internal,
            "recovered from sidecar".to_string(),
        );
        assert_eq!(fm.status, ResponseStatus::Failed);
        // REQ-RESPONSE-21: recovery never stamps a duration.
        assert_eq!(fm.duration_ms, None);
        assert_eq!(fm.error_code, Some(BackendErrorCode::Internal));
        assert_eq!(fm.error_message.as_deref(), Some("recovered from sidecar"));
        assert_eq!(fm.token_usage, None);
        assert_eq!(fm.last_assistant_text, None);
    }

    #[test]
    fn malformed_yaml_omits_duration_and_token_usage_keys() {
        let fm = ResponseFrontmatter::for_malformed(sample_common(), "boom".to_string());
        let yaml = serde_yaml_ng::to_string(&fm).expect("serialize");
        assert!(
            !yaml.contains("duration_ms"),
            "malformed must not emit duration_ms; got:\n{yaml}"
        );
        assert!(
            !yaml.contains("token_usage"),
            "malformed must not emit token_usage; got:\n{yaml}"
        );
        assert!(
            !yaml.contains("error_code"),
            "malformed must not emit error_code; got:\n{yaml}"
        );
        assert!(
            yaml.contains("status: malformed"),
            "expected lowercase status: malformed; got:\n{yaml}"
        );
    }

    #[test]
    fn success_yaml_includes_token_usage_with_zero_values_when_some() {
        let fm = ResponseFrontmatter::for_success(
            sample_common(),
            10,
            Some(TokenUsage {
                input: 0,
                output: 0,
                total: 0,
            }),
            None,
        );
        let yaml = serde_yaml_ng::to_string(&fm).expect("serialize");
        assert!(
            yaml.contains("token_usage:"),
            "expected token_usage key to be present even with zero values; got:\n{yaml}"
        );
    }

    #[test]
    fn success_yaml_omits_token_usage_when_none() {
        let fm = ResponseFrontmatter::for_success(sample_common(), 10, None, None);
        let yaml = serde_yaml_ng::to_string(&fm).expect("serialize");
        assert!(
            !yaml.contains("token_usage"),
            "expected token_usage key to be absent when None; got:\n{yaml}"
        );
        assert!(
            !yaml.contains("last_assistant_text"),
            "expected last_assistant_text key to be absent when None; got:\n{yaml}"
        );
    }
}
