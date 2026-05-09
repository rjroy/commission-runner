//! Redaction helpers for response payloads.
//!
//! Plan 4 marks runner-config values whose source was an interpolation (e.g.
//! `${ENV}` substitution); when such a value flows into a frontmatter field
//! that could surface to disk, that field must be replaced with a fixed
//! redaction marker so the original interpolated value never lands in a
//! response file. The Summary block (rendered by [`super::render_summary`])
//! reads only frontmatter values, so redacting here is sufficient: the
//! Summary inherits the redaction transitively.
//!
//! # v1 scope
//!
//! Only [`ResponseFrontmatter::error_message`] and
//! [`ResponseFrontmatter::last_assistant_text`] can plausibly carry
//! user-controlled strings in `format_version: 1`; every other frontmatter
//! field is a runner-controlled identifier, hash, enum code, or numeric
//! field. The predicate is therefore queried only for those two field paths.
//!
//! Expanding the predicate query set to additional fields (e.g. `dir_name`
//! if it ever became interpolation-derived) requires bumping
//! [`super::FORMAT_VERSION`] and/or revisiting the spec; do not silently
//! widen the surface here.

use super::ResponseFrontmatter;

/// Canonical redaction marker. Stamped in place of any frontmatter value the
/// predicate flags as redacted. The exact spelling is part of the on-disk
/// contract: operators grep for it.
pub const REDACTION_MARKER: &str = "[redacted]";

/// Replace any flagged frontmatter field with [`REDACTION_MARKER`].
///
/// The Summary inherits the redaction transitively because
/// [`super::render_summary`] consumes only frontmatter values.
///
/// Only [`ResponseFrontmatter::error_message`] and
/// [`ResponseFrontmatter::last_assistant_text`] can plausibly carry
/// user-controlled strings in `format_version: 1`; all other frontmatter
/// fields are runner-controlled identifiers, hashes, or enum codes. The
/// predicate is queried for each potentially-tainted field and the field is
/// overwritten when the predicate returns `true`.
///
/// `is_redacted` receives a static field path string (`"error_message"`,
/// `"last_assistant_text"`) and returns whether the value should be
/// replaced. A `None` value is left as `None` (there is nothing to redact);
/// `error_code` is intentionally never queried because it is a closed enum
/// and cannot leak interpolated values.
pub fn enforce_no_interpolated_values<F>(fm: &mut ResponseFrontmatter, is_redacted: F)
where
    F: Fn(&str) -> bool,
{
    if fm.error_message.is_some() && is_redacted("error_message") {
        fm.error_message = Some(REDACTION_MARKER.to_string());
    }
    if fm.last_assistant_text.is_some() && is_redacted("last_assistant_text") {
        fm.last_assistant_text = Some(REDACTION_MARKER.to_string());
    }
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;
    use chrono::Utc;

    use super::{enforce_no_interpolated_values, REDACTION_MARKER};
    use crate::backend::{BackendErrorCode, TokenUsage};
    use crate::response::{FrontmatterCommon, ResponseFrontmatter};

    fn sample_common() -> FrontmatterCommon {
        FrontmatterCommon {
            intent_id: 1,
            dir_name: "alpha".to_string(),
            filename: "intent-001.md".to_string(),
            intent_path: "/work/alpha/intent-001.md".to_string(),
            intent_content_hash: "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
                .to_string(),
            backend: "fake".to_string(),
            started_at: Utc.with_ymd_and_hms(2026, 5, 9, 12, 0, 0).unwrap(),
            ended_at: Utc.with_ymd_and_hms(2026, 5, 9, 12, 0, 1).unwrap(),
            turn_count: 0,
        }
    }

    #[test]
    fn redacts_error_message_when_flagged() {
        let mut fm = ResponseFrontmatter::for_failure(
            sample_common(),
            10,
            BackendErrorCode::Internal,
            "secret leaked".to_string(),
        );
        enforce_no_interpolated_values(&mut fm, |path| path == "error_message");
        assert_eq!(fm.error_message.as_deref(), Some(REDACTION_MARKER));
    }

    #[test]
    fn leaves_error_message_none_alone_when_flagged() {
        // Use the success constructor so error_message starts as None.
        let mut fm = ResponseFrontmatter::for_success(sample_common(), 10, None, None);
        enforce_no_interpolated_values(&mut fm, |path| path == "error_message");
        assert!(fm.error_message.is_none());
    }

    #[test]
    fn redacts_last_assistant_text_when_flagged() {
        let mut fm = ResponseFrontmatter::for_success(
            sample_common(),
            10,
            Some(TokenUsage {
                input: 1,
                output: 2,
                total: 3,
            }),
            Some("user-supplied text".to_string()),
        );
        enforce_no_interpolated_values(&mut fm, |path| path == "last_assistant_text");
        assert_eq!(fm.last_assistant_text.as_deref(), Some(REDACTION_MARKER));
        // Other tainted-eligible field untouched.
        assert!(fm.error_message.is_none());
    }

    #[test]
    fn leaves_last_assistant_text_none_alone_when_flagged() {
        let mut fm = ResponseFrontmatter::for_success(sample_common(), 10, None, None);
        enforce_no_interpolated_values(&mut fm, |path| path == "last_assistant_text");
        assert!(fm.last_assistant_text.is_none());
    }

    #[test]
    fn predicate_returning_false_leaves_fm_unchanged() {
        let mut fm = ResponseFrontmatter::for_failure(
            sample_common(),
            10,
            BackendErrorCode::Internal,
            "still here".to_string(),
        );
        let before = fm.clone();
        enforce_no_interpolated_values(&mut fm, |_| false);
        assert_eq!(fm, before);
    }

    #[test]
    fn redacts_both_fields_when_both_flagged() {
        let mut fm = ResponseFrontmatter::for_success(
            sample_common(),
            10,
            None,
            Some("assistant text".to_string()),
        );
        // Inject an error_message so we can verify it is redacted alongside
        // last_assistant_text. (Direct mutation is fine in tests; the
        // public surface still funnels production callers through the
        // status-specific constructors.)
        fm.error_message = Some("error text".to_string());

        enforce_no_interpolated_values(&mut fm, |_| true);
        assert_eq!(fm.error_message.as_deref(), Some(REDACTION_MARKER));
        assert_eq!(fm.last_assistant_text.as_deref(), Some(REDACTION_MARKER));
    }
}
