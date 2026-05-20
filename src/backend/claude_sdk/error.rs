//! Error classification + secret redaction for the `claude-sdk` backend.
//!
//! Two responsibilities:
//!
//! 1. Classify subprocess error kinds into [`BackendError`] (REQ-CLAUDE-15).
//!    The subprocess approach replaces the SDK's typed error tree with a small
//!    enum of origin sites. Auth detection is best-effort: substring-match a
//!    small set of well-known auth signals against the error text.
//! 2. Redact the v1 secret-pattern set from any string before it leaves the
//!    backend (REQ-CLAUDE-16). The patterns are compiled into the binary; they
//!    are not operator-configurable in v1 (REQ-CLAUDE-16a).
//!
//! The `redact_secrets` pass runs in two stages so that `Bearer <token>`
//! preserves the literal `Bearer ` prefix while everything else is replaced
//! whole.

use std::sync::LazyLock;
use std::time::Instant;

use regex::Regex;

use super::runner::elapsed_ms;
use crate::backend::{BackendError, BackendErrorCode};

// ---------- error kinds ----------------------------------------------------

/// Classification of where the subprocess failure originated.
///
/// Each variant maps to a documented [`BackendErrorCode`] (REQ-CLAUDE-15).
/// Auth detection overrides any code when the message text matches an auth
/// signal.
///
/// # TODO
/// `Timeout` code (REQ-CLAUDE-15): the subprocess approach is the right place
/// to add a per-run timeout (wrap the event loop in `tokio::time::timeout`),
/// but that is a follow-on. The `Timeout` code is currently never produced.
#[derive(Copy, Clone)]
pub enum ClaudeErrorKind {
    /// `tokio::process::Command::spawn()` returned `Err` — the CLI was not
    /// found or could not be executed.
    SpawnFailed,
    /// Writing the prompt to the child's stdin failed.
    StdinWriteFailed,
    /// The stdout JSONL stream ended before a `result` event arrived.
    StdoutClosedEarly,
    /// A line from stdout could not be parsed as JSON.
    MalformedJson,
    /// The `result` event arrived with `is_error: true`.
    ResultError,
    /// The [`TurnSink`][crate::backend::TurnSink] channel was closed while
    /// emitting turns.
    SinkClosed,
}

// ---------- classification -------------------------------------------------

/// Auth-signal substrings (case-insensitive lower-case) that, when present in
/// an error message or stderr, escalate the classification to `Auth`.
const AUTH_SIGNALS: &[&str] = &["401", "unauthorized", "login", "api key", "authenticate"];

/// Classify a subprocess error into a [`BackendError`] (REQ-CLAUDE-15).
///
/// `kind` identifies the origin site; `message` is already-redacted (or will
/// be redacted here). `start` is the run-start instant; duration is computed
/// at the moment of classification.
///
/// Auth detection runs first: if `message` contains any [`AUTH_SIGNALS`]
/// substring, the code is overridden to [`BackendErrorCode::Auth`] regardless
/// of `kind`.
///
/// `retryable` is always `false`. Retry policy belongs to the runner
/// orchestration layer, not individual backends (REQ-BACKEND-9).
#[must_use]
pub fn classify(kind: ClaudeErrorKind, message: &str, start: Instant) -> BackendError {
    let code = if has_auth_signal(message) {
        BackendErrorCode::Auth
    } else {
        match kind {
            ClaudeErrorKind::StdinWriteFailed | ClaudeErrorKind::StdoutClosedEarly => {
                BackendErrorCode::Transport
            }
            ClaudeErrorKind::MalformedJson | ClaudeErrorKind::SinkClosed => {
                BackendErrorCode::Protocol
            }
            ClaudeErrorKind::SpawnFailed | ClaudeErrorKind::ResultError => {
                BackendErrorCode::Internal
            }
        }
    };

    BackendError::new(code, redact_secrets(message), elapsed_ms(start), false)
}

fn has_auth_signal(haystack: &str) -> bool {
    let lower = haystack.to_ascii_lowercase();
    AUTH_SIGNALS.iter().any(|sig| lower.contains(sig))
}

// ---------- secret redaction -----------------------------------------------

/// Pass 1 redaction: alternation of full-match patterns. Each pattern's whole
/// match is replaced with the literal `<redacted>` marker (REQ-CLAUDE-16).
///
/// - Anthropic-style API keys: `sk-ant-` + 20+ chars from `[A-Za-z0-9_-]`.
/// - AWS-style access key IDs: `AKIA` + exactly 16 chars from `[0-9A-Z]`.
static FULL_MATCH_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(sk-ant-[A-Za-z0-9_-]{20,})|(AKIA[0-9A-Z]{16})").expect("static regex compiles")
});

/// Pass 2 redaction: prefix-preserving Bearer token pattern. Only the token
/// portion is replaced; the literal `Bearer ` prefix survives. Bearer is
/// case-sensitive per HTTP convention.
static BEARER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?P<prefix>Bearer\s+)[A-Za-z0-9._-]{20,}").expect("static regex compiles")
});

/// Replace v1 secret-pattern matches with `<redacted>`.
///
/// Two passes run in sequence. Adding a new full-match pattern (REQ-CLAUDE-16a)
/// means extending [`FULL_MATCH_RE`]; adding a new prefix-preserving pattern
/// means a new `Lazy<Regex>` and a third pass. Either change is additive within
/// the response-format `format_version`.
#[must_use]
pub fn redact_secrets(input: &str) -> String {
    let after_pass1 = FULL_MATCH_RE.replace_all(input, "<redacted>");
    BEARER_RE
        .replace_all(&after_pass1, "${prefix}<redacted>")
        .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn instant() -> Instant {
        Instant::now()
    }

    // --- Classification: each kind maps to the documented code. ------------

    #[test]
    fn spawn_failed_classifies_as_internal() {
        let err = classify(ClaudeErrorKind::SpawnFailed, "no such file", instant());
        assert_eq!(err.code, BackendErrorCode::Internal);
        assert!(!err.retryable);
    }

    #[test]
    fn stdin_write_failed_classifies_as_transport() {
        let err = classify(ClaudeErrorKind::StdinWriteFailed, "broken pipe", instant());
        assert_eq!(err.code, BackendErrorCode::Transport);
        assert!(!err.retryable);
    }

    #[test]
    fn stdout_closed_early_classifies_as_transport() {
        let err = classify(ClaudeErrorKind::StdoutClosedEarly, "eof", instant());
        assert_eq!(err.code, BackendErrorCode::Transport);
    }

    #[test]
    fn malformed_json_classifies_as_protocol() {
        let err = classify(ClaudeErrorKind::MalformedJson, "{ broken", instant());
        assert_eq!(err.code, BackendErrorCode::Protocol);
    }

    #[test]
    fn result_error_classifies_as_internal() {
        let err = classify(ClaudeErrorKind::ResultError, "rate limit", instant());
        assert_eq!(err.code, BackendErrorCode::Internal);
    }

    #[test]
    fn sink_closed_classifies_as_protocol() {
        let err = classify(ClaudeErrorKind::SinkClosed, "sink closed", instant());
        assert_eq!(err.code, BackendErrorCode::Protocol);
    }

    // --- Auth signal overrides kind. ----------------------------------------

    #[test]
    fn auth_signal_in_spawn_failed_overrides_to_auth() {
        let err = classify(ClaudeErrorKind::SpawnFailed, "401 Unauthorized", instant());
        assert_eq!(err.code, BackendErrorCode::Auth);
    }

    #[test]
    fn auth_signal_in_result_error_overrides_to_auth() {
        let err = classify(ClaudeErrorKind::ResultError, "api key invalid", instant());
        assert_eq!(err.code, BackendErrorCode::Auth);
    }

    #[test]
    fn auth_signal_in_transport_overrides_to_auth() {
        let err = classify(
            ClaudeErrorKind::StdinWriteFailed,
            "login required",
            instant(),
        );
        assert_eq!(err.code, BackendErrorCode::Auth);
    }

    #[test]
    fn auth_signal_case_insensitive() {
        let err = classify(
            ClaudeErrorKind::MalformedJson,
            "HTTP 401 UNAUTHORIZED",
            instant(),
        );
        assert_eq!(err.code, BackendErrorCode::Auth);
    }

    // --- Redaction: each pattern, no-match passthrough, multi-match. -------

    #[test]
    fn redacts_anthropic_api_key() {
        let secret = "sk-ant-A1B2C3D4E5F6G7H8I9J0_k-l-m-n-o-p-q-r-s-t-u-v-w-x-y-z0aBcDeFgHiJkLmNoPqRsTuVwXyZ0123456789ABCDEF";
        let s = format!("token: {secret}");
        let redacted = redact_secrets(&s);
        assert!(!redacted.contains("sk-ant-"));
        assert!(!redacted.contains("A1B2C3D4E5F6G7H8I9J0"));
        assert!(redacted.contains("<redacted>"));
    }

    #[test]
    fn redacts_aws_access_key_canonical_example() {
        let s = "AKIAIOSFODNN7EXAMPLE and trailing";
        let redacted = redact_secrets(s);
        assert!(!redacted.contains("AKIAIOSFODNN7EXAMPLE"));
        assert_eq!(redacted, "<redacted> and trailing");
    }

    #[test]
    fn redacts_aws_access_key_arbitrary_value() {
        let s = "AKIAABCDEFGHIJKLMNOP and trailing";
        let redacted = redact_secrets(s);
        assert!(!redacted.contains("AKIAABCDEFGHIJKLMNOP"));
        assert!(redacted.contains("<redacted>"));
    }

    #[test]
    fn redacts_bearer_token_preserving_prefix() {
        let s = "Authorization: Bearer abcdefghijklmnopqrstuvwxyz0123";
        let redacted = redact_secrets(s);
        assert!(redacted.contains("Bearer <redacted>"));
        assert!(!redacted.contains("abcdefghijklmnopqrstuvwxyz0123"));
    }

    #[test]
    fn redacts_bearer_token_with_tab_separator() {
        let s = "Authorization: Bearer\tabcdefghijklmnopqrstuvwxyz0123";
        let redacted = redact_secrets(s);
        assert!(redacted.contains("Bearer\t<redacted>"));
        assert!(!redacted.contains("abcdefghijklmnopqrstuvwxyz0123"));
    }

    #[test]
    fn bearer_short_token_passes_through_unchanged() {
        let s = "Bearer short";
        let redacted = redact_secrets(s);
        assert_eq!(redacted, s);
    }

    #[test]
    fn passthrough_when_no_pattern_matches() {
        let s = "this string has no secrets at all";
        assert_eq!(redact_secrets(s), s);
    }

    #[test]
    fn redacts_multiple_patterns_in_one_string_full_match() {
        let input = "key1=sk-ant-AAAAAAAAAAAAAAAAAAAAAAAAAA and key2=AKIAIOSFODNN7EXAMPLE and Authorization: Bearer abcdefghijklmnopqrstuvwxyz";
        let expected = "key1=<redacted> and key2=<redacted> and Authorization: Bearer <redacted>";
        assert_eq!(redact_secrets(input), expected);
    }

    // --- classify() never leaks secrets via message field. -----------------

    #[test]
    fn classified_error_message_never_contains_secret_substring() {
        let secret = "sk-ant-AAAAAAAAAAAAAAAAAAAAAAA";
        let msg = format!("token: {secret}");
        let backend_err = classify(ClaudeErrorKind::StdinWriteFailed, &msg, instant());
        assert!(
            !backend_err.message.contains(secret),
            "secret leaked through classify(): {}",
            backend_err.message
        );
    }
}
